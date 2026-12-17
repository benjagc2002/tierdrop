//! Adapter for Google Antigravity's CLI (`agy --output-format stream-json`).
//!
//! NOT Claude's schema. Verified against real recorded output
//! (`tests/fixtures/antigravity/`): `init`, `step_update{user_input|
//! agent_response}` and `result`. UNVERIFIED (no fixture with tool use): any
//! other step type is treated as a tool call, named after its `step_type`.

use super::{close_on_exit, is_quota, now_ms, prompt_with_handoff, truncate};
use crate::{Adapter, Event, Handoff, Probe, Provider, Task};
use serde_json::Value;
use std::collections::HashMap;
use std::process::Command;

/// Longest error message kept in the end-of-turn event.
const ERROR_MAX: usize = 400;

#[derive(Debug, Default)]
pub struct AntigravityAdapter {
    /// Text of an `agent_response` step, accumulated until it is DONE.
    text: HashMap<u64, String>,
    /// Tool steps already announced.
    tools: HashMap<u64, String>,
    turn_ended: bool,
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// A short, human hint of what a tool step touches: the first string parameter,
/// reduced to its last path component when it looks like a path.
fn tool_detail(info: &Value) -> Option<String> {
    let params = info.get("parameters")?.as_object()?;
    let first = params.values().find_map(Value::as_str)?.trim();
    if first.is_empty() {
        return None;
    }
    let short = if first.contains('/') && !first.contains(' ') {
        first.rsplit('/').find(|p| !p.is_empty()).unwrap_or(first)
    } else {
        first
    };
    Some(super::truncate(short, 80))
}

/// Steps that are not the user, the agent's words, thinking or an error are tools.
fn is_tool(step_type: &str) -> bool {
    let t = step_type.to_lowercase();
    !(t == "user_input"
        || t == "agent_response"
        || t.contains("response")
        || t.contains("think")
        || t.contains("input")
        || t.contains("error")
        || t.contains("message"))
}

/// "… Resets in 12h33m49s." → the delay in milliseconds.
fn reset_delay_ms(text: &str) -> Option<u64> {
    const MARK: &str = "Resets in ";
    let rest = &text[text.find(MARK)? + MARK.len()..];
    let (mut total, mut num, mut has_num, mut seen) = (0u64, 0u64, false, false);
    for c in rest.chars() {
        let unit = match c {
            '0'..='9' => {
                num = num.saturating_mul(10).saturating_add(c as u64 - '0' as u64);
                has_num = true;
                continue;
            }
            'd' => 86_400,
            'h' => 3_600,
            'm' => 60,
            's' => 1,
            _ => break,
        };
        if !has_num {
            break;
        }
        total += num * unit;
        (num, has_num, seen) = (0, false, true);
    }
    seen.then_some(total * 1000)
}

impl AntigravityAdapter {
    fn on_step(&mut self, v: &Value) -> Vec<Event> {
        let u = v.get("step_update").cloned().unwrap_or(Value::Null);
        let idx = u.get("step_index").and_then(Value::as_u64).unwrap_or(0);
        let step_type = str_field(&u, "step_type").unwrap_or("");
        let state = str_field(&u, "state").unwrap_or("");
        let mut out = Vec::new();
        if step_type == "agent_response" {
            if let Some(delta) = str_field(&u, "text_delta") {
                self.text.entry(idx).or_default().push_str(delta);
                if state == "ACTIVE" && !delta.is_empty() {
                    out.push(Event::TextDelta(delta.to_string()));
                }
            }
            if state == "DONE" {
                let text = self.text.remove(&idx).unwrap_or_default();
                let text = text.trim_end().to_string();
                if !text.is_empty() {
                    out.push(Event::Message(text));
                }
            }
        } else if is_tool(step_type) {
            let id = format!(
                "{}:{idx}",
                str_field(&u, "conversation_id").unwrap_or("agy")
            );
            let info = u.get("tool_info");
            let name = str_field(&u, "tool_name")
                .or_else(|| info.and_then(|i| str_field(i, "name")))
                .unwrap_or(step_type)
                .to_string();
            let detail = info.and_then(tool_detail);
            match state {
                "ACTIVE" if !self.tools.contains_key(&idx) => {
                    self.tools.insert(idx, id.clone());
                    out.push(Event::ToolStart {
                        id,
                        name: name.clone(),
                        detail: detail.clone(),
                    });
                }
                "DONE" | "ERROR" | "FAILED" | "CANCELED" => {
                    if self.tools.remove(&idx).is_none() {
                        out.push(Event::ToolStart {
                            id: id.clone(),
                            name: name.clone(),
                            detail: detail.clone(),
                        });
                    }
                    out.push(Event::ToolEnd {
                        id,
                        ok: state == "DONE",
                        output: None,
                    });
                }
                _ => {}
            }
        }
        out
    }

    fn on_result(&mut self, v: &Value) -> Vec<Event> {
        let r = v.get("result").cloned().unwrap_or(Value::Null);
        let n = |k: &str| {
            r.pointer(&format!("/usage/{k}"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        };
        let (input_tokens, output_tokens) = (n("input_tokens"), n("output_tokens"));
        let mut out = Vec::new();
        if input_tokens > 0 || output_tokens > 0 || n("cache_read_tokens") > 0 {
            out.push(Event::Usage {
                input_tokens,
                output_tokens,
                cost_usd: None,
            });
        }
        let ok = str_field(&r, "status") == Some("SUCCESS");
        // On failure the text is in `error` (`response` stays empty).
        let text = str_field(&r, "error")
            .filter(|e| !e.is_empty())
            .or_else(|| str_field(&r, "response"))
            .unwrap_or("")
            .to_string();
        if !ok && is_quota(&text) {
            out.push(Event::QuotaExhausted {
                resets_at: reset_delay_ms(&text).map(|d| now_ms() + d),
            });
        }
        self.turn_ended = true;
        let shown = if text.is_empty() {
            str_field(&r, "status").unwrap_or("error")
        } else {
            &text
        };
        out.push(Event::TurnEnd {
            ok,
            error: if ok {
                None
            } else {
                Some(truncate(shown, ERROR_MAX))
            },
            duration_ms: r
                .get("duration_seconds")
                .and_then(Value::as_f64)
                .map(|d| (d * 1000.0).round() as u64),
            cost_usd: None,
        });
        out
    }
}

impl Adapter for AntigravityAdapter {
    fn provider(&self) -> Provider {
        Provider::Antigravity
    }

    fn probe(&self) -> Probe {
        Probe {
            installed: crate::path::which(Provider::Antigravity.binary()).is_some(),
            version: None,
        }
    }

    fn command(&self, task: &Task, resume: Option<&Handoff>) -> Command {
        let mut c = Command::new(Provider::Antigravity.binary());
        // The prompt must be attached to the flag (`--print=<prompt>`): with
        // `-p <prompt> --output-format …` agy takes the next flag as the prompt
        // and exits with code 2.
        let mut print = std::ffi::OsString::from("--print=");
        print.push(prompt_with_handoff(task, resume));
        c.arg(print);
        c.args(["--output-format", "stream-json", "--mode", "accept-edits"]);
        c.current_dir(&task.cwd);
        c
    }

    fn parse(&mut self, line: &str) -> Vec<Event> {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            return Vec::new();
        };
        match str_field(&v, "event") {
            Some("init") => str_field(&v, "conversation_id")
                .map(|c| {
                    vec![Event::Session {
                        session_id: c.to_string(),
                        model: v
                            .pointer("/init/model")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    }]
                })
                .unwrap_or_default(),
            Some("step_update") => self.on_step(&v),
            Some("result") => self.on_result(&v),
            _ => Vec::new(),
        }
    }

    fn on_exit(&mut self, code: Option<i32>, stderr: &str) -> Vec<Event> {
        let events = close_on_exit(self.turn_ended, code, stderr);
        if !events.is_empty() {
            self.turn_ended = true;
        }
        events
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn real_tool_step_uses_tool_name_and_file_detail() {
        let ev = parse_all(
            &mut AntigravityAdapter::default(),
            &fixture("antigravity", "tool-read-file.ndjson"),
        );
        let starts: Vec<_> = ev
            .iter()
            .filter_map(|e| match e {
                Event::ToolStart { name, detail, .. } => Some((name.clone(), detail.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            starts,
            vec![("read_file".to_string(), Some("a.txt".to_string()))]
        );
        assert!(ev
            .iter()
            .any(|e| matches!(e, Event::ToolEnd { ok: true, .. })));
        assert!(matches!(ev.last(), Some(Event::TurnEnd { ok: true, .. })));
    }

    use super::*;
    use crate::adapters::test_support::{fixture, parse_all};
    use std::path::Path;

    #[test]
    fn real_turn_gives_session_with_model_text_usage_once_and_duration() {
        let ev = parse_all(
            &mut AntigravityAdapter::default(),
            &fixture("antigravity", "turno-ok.ndjson"),
        );
        assert!(
            matches!(&ev[0], Event::Session { session_id, model: Some(m) } if session_id == "b50e7e20-de39-4cfe-9650-773e4e7226cd" && m == "gemini-4-neon-low"),
            "{ev:?}"
        );
        assert!(ev.contains(&Event::TextDelta("ok".into())));
        assert!(ev.contains(&Event::Message("ok".into())));
        let usages: Vec<_> = ev
            .iter()
            .filter(|e| matches!(e, Event::Usage { .. }))
            .collect();
        assert_eq!(usages.len(), 1, "the turn total counts once: {ev:?}");
        assert!(
            matches!(
                usages[0],
                Event::Usage {
                    input_tokens: 16293,
                    output_tokens: 21,
                    cost_usd: None
                }
            ),
            "{ev:?}"
        );
        assert!(
            matches!(ev.last().unwrap(), Event::TurnEnd { ok: true, duration_ms: Some(d), .. } if *d == 2815),
            "{ev:?}"
        );
    }

    #[test]
    fn real_quota_limit_carries_its_reset_time() {
        let before = now_ms();
        let ev = parse_all(
            &mut AntigravityAdapter::default(),
            &fixture("antigravity", "limite-cuota.ndjson"),
        );
        assert!(
            !ev.iter().any(|e| matches!(e, Event::ToolStart { .. })),
            "error_message is not a tool: {ev:?}"
        );
        match &ev[..] {
            [Event::Session { .. }, Event::QuotaExhausted { resets_at: Some(r) }, Event::TurnEnd {
                ok: false,
                error: Some(e),
                ..
            }] => {
                assert!(e.contains("Individual quota reached"));
                let expected = before + (12 * 3600 + 33 * 60 + 49) * 1000;
                assert!(r.abs_diff(expected) < 60_000, "{r} vs {expected}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_reset_delay_is_read_from_the_message() {
        assert_eq!(
            reset_delay_ms("quota reached. Resets in 12h33m49s."),
            Some((12 * 3600 + 33 * 60 + 49) * 1000)
        );
        assert_eq!(
            reset_delay_ms("Resets in 1d2h"),
            Some((86_400 + 7_200) * 1000)
        );
        assert_eq!(reset_delay_ms("no hint here"), None);
        assert_eq!(reset_delay_ms("Resets in soon"), None);
    }

    #[test]
    fn failed_result_with_quota_and_exit_with_a_plain_error() {
        let mut a = AntigravityAdapter::default();
        let ev = a.parse(
            r#"{"event":"result","result":{"conversation_id":"c","status":"ERROR","response":"RESOURCE_EXHAUSTED: weekly limit reached","duration_seconds":1.0,"num_turns":1,"usage":{"input_tokens":0,"output_tokens":0}}}"#,
        );
        assert!(matches!(ev[0], Event::QuotaExhausted { .. }), "{ev:?}");
        assert!(matches!(
            ev.last().unwrap(),
            Event::TurnEnd {
                ok: false,
                error: Some(_),
                ..
            }
        ));
        let mut b = AntigravityAdapter::default();
        let ev = b.on_exit(Some(2), "boom");
        assert!(
            matches!(&ev[..], [Event::TurnEnd { ok: false, error: Some(e), .. }] if e == "boom")
        );
    }

    /// UNVERIFIED against a real CLI (turn without tools): any step that is not
    /// `user_input` or `agent_response` is treated as a tool.
    #[test]
    fn tool_steps_follow_the_step_update_shape_unverified() {
        let mut a = AntigravityAdapter::default();
        let start = a.parse(
            r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"ACTIVE","step_type":"run_command"}}"#,
        );
        assert!(
            matches!(&start[..], [Event::ToolStart { name, .. }] if name == "run_command"),
            "{start:?}"
        );
        let end = a.parse(
            r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"DONE","step_type":"run_command"}}"#,
        );
        assert!(
            matches!(&end[..], [Event::ToolEnd { ok: true, .. }]),
            "{end:?}"
        );
        let failed = a.parse(
            r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":3,"state":"FAILED","step_type":"run_command"}}"#,
        );
        assert!(
            matches!(
                &failed[..],
                [Event::ToolStart { .. }, Event::ToolEnd { ok: false, .. }]
            ),
            "{failed:?}"
        );
    }

    #[test]
    fn garbage_and_unknown_events_are_ignored() {
        let mut a = AntigravityAdapter::default();
        assert!(a.parse("hello").is_empty());
        assert!(a.parse(r#"{"event":"new"}"#).is_empty());
    }

    #[test]
    fn probe_only_looks_on_path() {
        let p = AntigravityAdapter::default().probe();
        assert_eq!(p.version, None);
        assert_eq!(p.installed, crate::path::which("agy").is_some());
    }

    #[test]
    fn command_attaches_the_prompt_to_print_and_streams_json() {
        let task = Task::new("fix the bug", "/work/dir");
        let c = AntigravityAdapter::default().command(&task, None);
        assert_eq!(c.get_program(), "agy");
        assert_eq!(c.get_current_dir(), Some(Path::new("/work/dir")));
        let a: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(a[0], "--print=fix the bug", "{a:?}");
        assert!(a
            .windows(2)
            .any(|w| w == ["--output-format", "stream-json"]));
        assert!(a.windows(2).any(|w| w == ["--mode", "accept-edits"]));
        assert!(!a.contains(&"-p".to_string()));
        let h = Handoff {
            summary: "half done".into(),
            files_touched: vec![],
        };
        let c = AntigravityAdapter::default().command(&task, Some(&h));
        let first = c.get_args().next().unwrap().to_string_lossy().into_owned();
        assert!(first.starts_with("--print=fix the bug") && first.contains("half done"));
    }
}
