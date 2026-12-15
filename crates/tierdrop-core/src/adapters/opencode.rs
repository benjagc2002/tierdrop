//! Adapter for OpenCode (`opencode run --format json`).
//!
//! Verified against real recorded output (`tests/fixtures/opencode/`):
//! `step_start`, `text`, `step_finish{tokens,cost,reason}` and `error`.
//! UNVERIFIED (no fixture with tool use): `tool_use` with `part.state`.
//!
//! Quota (OpenCode 1.18.25): with the free tier exhausted, `run` writes
//! `AI_APICallError: Free usage limit reached…` ONLY to its log and then stays
//! alive and silent (it retries). That is why the command passes
//! `--print-logs --log-level ERROR` and the runner hands every stderr line to
//! [`Adapter::parse_stderr`] while the process runs.

use super::{close_on_exit, is_quota, now_ms, prompt_with_handoff, truncate};
use crate::{Adapter, Event, Handoff, Probe, Provider, Task};
use serde_json::Value;
use std::process::{Command, Stdio};

/// OpenCode does not say when the free tier comes back. The estimate is short
/// on purpose: if it is still exhausted, the next attempt notices within a
/// second and moves on.
pub const QUOTA_WAIT_MS: u64 = 2 * 60 * 60 * 1000;

/// Longest tool output kept.
const OUTPUT_MAX: usize = 2_000;
/// Longest error message kept from a log line.
const LOG_ERROR_MAX: usize = 400;

#[derive(Debug, Default)]
pub struct OpencodeAdapter {
    session_seen: bool,
    turn_ended: bool,
    /// The last step finished with `stop` and no other started: if the process
    /// exits with 0 now, that was the end of the turn.
    stop_seen: bool,
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn quota() -> Event {
    Event::QuotaExhausted {
        resets_at: Some(now_ms() + QUOTA_WAIT_MS),
    }
}

/// The message of a `level=ERROR` line of the main agent in `--print-logs`
/// output. `small=true` marks a helper agent (the one that titles the
/// session): its error (e.g. "Your balance is empty") does not stop the turn.
pub(crate) fn error_from_log(line: &str) -> Option<String> {
    if !line.contains("level=ERROR") || line.contains("small=true") {
        return None;
    }
    let msg = match line.split_once("error.error=") {
        Some((_, rest)) => rest.trim().trim_matches('"'),
        None => line.trim(),
    };
    let msg = msg.strip_prefix("AI_APICallError: ").unwrap_or(msg);
    Some(truncate(msg, LOG_ERROR_MAX))
}

/// The stderr without the log lines of helper agents (see [`error_from_log`]).
fn without_helpers(stderr: &str) -> String {
    stderr
        .lines()
        .filter(|l| !(l.starts_with("timestamp=") && l.contains("small=true")))
        .collect::<Vec<_>>()
        .join("\n")
}

impl Adapter for OpencodeAdapter {
    fn provider(&self) -> Provider {
        Provider::Opencode
    }

    fn probe(&self) -> Probe {
        Probe {
            installed: crate::path::which(Provider::Opencode.binary()).is_some(),
            version: None,
        }
    }

    fn command(&self, task: &Task, resume: Option<&Handoff>) -> Command {
        let mut c = Command::new(Provider::Opencode.binary());
        c.args(["run", "--print-logs", "--log-level", "ERROR"]);
        c.args(["--format", "json", "--dir"]).arg(&task.cwd);
        c.arg("--").arg(prompt_with_handoff(task, resume));
        // OpenCode trusts `$PWD` over the real cwd: with a stale one it opens
        // a second instance in the wrong folder and never finishes.
        if let Ok(dir) = std::path::absolute(&task.cwd) {
            c.env("PWD", dir);
        }
        // OpenCode hangs with an open stdin.
        c.current_dir(&task.cwd).stdin(Stdio::null());
        c
    }

    fn parse(&mut self, line: &str) -> Vec<Event> {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if !self.session_seen {
            if let Some(id) = str_field(&v, "sessionID") {
                self.session_seen = true;
                out.push(Event::Session {
                    session_id: id.to_string(),
                    model: None,
                });
            }
        }
        let part = v.get("part").cloned().unwrap_or(Value::Null);
        match str_field(&v, "type") {
            // `synthetic`: text OpenCode sends itself ("Continue if you have
            // next steps…" after compacting). The agent did not say it.
            Some("text") if part.get("synthetic").and_then(Value::as_bool) == Some(true) => {}
            Some("text") => {
                if let Some(t) = str_field(&part, "text") {
                    out.push(Event::Message(t.to_string()));
                }
            }
            Some("step_start") => self.stop_seen = false,
            Some("tool_use") => {
                let state = part.get("state").cloned().unwrap_or(Value::Null);
                let id = str_field(&part, "callID")
                    .or_else(|| str_field(&part, "id"))
                    .unwrap_or("?")
                    .to_string();
                let name = str_field(&part, "tool").unwrap_or("tool").to_string();
                let detail = state
                    .get("input")
                    .and_then(|i| {
                        [
                            "command",
                            "filePath",
                            "path",
                            "pattern",
                            "url",
                            "description",
                        ]
                        .iter()
                        .find_map(|k| str_field(i, k))
                    })
                    .map(str::to_string);
                let ok = str_field(&state, "status") != Some("error");
                let output = str_field(&state, if ok { "output" } else { "error" })
                    .map(|x| truncate(x, OUTPUT_MAX));
                out.push(Event::ToolStart {
                    id: id.clone(),
                    name,
                    detail,
                });
                out.push(Event::ToolEnd { id, ok, output });
            }
            Some("step_finish") => {
                let tokens = part.get("tokens").cloned().unwrap_or(Value::Null);
                let n = |p: &str| tokens.pointer(p).and_then(Value::as_u64).unwrap_or(0);
                out.push(Event::Usage {
                    input_tokens: n("/input"),
                    output_tokens: n("/output"),
                    cost_usd: None,
                });
                match str_field(&part, "reason") {
                    Some("tool-calls") | None => {}
                    // `stop` does NOT close the turn: when compacting context,
                    // OpenCode ends a step with `stop` (the summary) and keeps
                    // working in the same process. The turn closes when the
                    // process exits (`on_exit`).
                    Some("stop") => self.stop_seen = true,
                    Some(other) => {
                        self.turn_ended = true;
                        out.push(Event::TurnEnd {
                            ok: false,
                            error: Some(format!("the step ended with \"{other}\"")),
                            duration_ms: None,
                            cost_usd: None,
                        });
                    }
                }
            }
            Some("error") => {
                let e = v.get("error").cloned().unwrap_or(Value::Null);
                let msg = e
                    .pointer("/data/message")
                    .and_then(Value::as_str)
                    .or_else(|| str_field(&e, "name"))
                    .unwrap_or("OpenCode error")
                    .to_string();
                self.turn_ended = true;
                if is_quota(&msg) {
                    out.push(quota());
                }
                out.push(Event::TurnEnd {
                    ok: false,
                    error: Some(msg),
                    duration_ms: None,
                    cost_usd: None,
                });
            }
            _ => {}
        }
        out
    }

    fn parse_stderr(&mut self, line: &str) -> Vec<Event> {
        if self.turn_ended {
            return Vec::new();
        }
        match error_from_log(line) {
            Some(msg) if is_quota(&msg) => {
                self.turn_ended = true;
                vec![
                    quota(),
                    Event::TurnEnd {
                        ok: false,
                        error: Some(msg),
                        duration_ms: None,
                        cost_usd: None,
                    },
                ]
            }
            _ => Vec::new(),
        }
    }

    fn on_exit(&mut self, code: Option<i32>, stderr: &str) -> Vec<Event> {
        // A process that said `stop` and exited 0 closed fine, whatever its
        // stderr says (MCP warnings mention "rate limit" without being one).
        if !self.turn_ended && self.stop_seen && code == Some(0) {
            self.turn_ended = true;
            return vec![Event::TurnEnd {
                ok: true,
                error: None,
                duration_ms: None,
                cost_usd: None,
            }];
        }
        let events = close_on_exit(self.turn_ended, code, &without_helpers(stderr));
        if !events.is_empty() {
            self.turn_ended = true;
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::test_support::{fixture, parse_all};
    use std::path::Path;

    fn step_finish(reason: &str) -> String {
        format!(
            r#"{{"type":"step_finish","sessionID":"s","part":{{"type":"step-finish","reason":"{reason}","tokens":{{"input":1,"output":1,"reasoning":0,"cache":{{"write":0,"read":0}}}},"cost":0}}}}"#
        )
    }

    #[test]
    fn real_turn_gives_session_message_and_usage_but_no_end() {
        let text = fixture("opencode", "turno-ok.ndjson");
        let mut a = OpencodeAdapter::default();
        let ev = parse_all(&mut a, &text);
        assert!(
            matches!(&ev[0], Event::Session { session_id, .. } if session_id == "ses_d92d1ab32ffezN7afntIAxBEW1"),
            "{ev:?}"
        );
        assert_eq!(
            ev.iter()
                .filter(|e| matches!(e, Event::Session { .. }))
                .count(),
            1,
            "once"
        );
        assert!(ev.contains(&Event::Message("ok".into())));
        assert!(
            ev.iter().any(|e| matches!(
                e,
                Event::Usage {
                    input_tokens: 18069,
                    output_tokens: 3,
                    cost_usd: None
                }
            )),
            "{ev:?}"
        );
        // The final `stop` does not close by itself: the exit does.
        assert!(
            !ev.iter().any(|e| matches!(e, Event::TurnEnd { .. })),
            "{ev:?}"
        );
        assert!(matches!(
            &a.on_exit(Some(0), "")[..],
            [Event::TurnEnd { ok: true, .. }]
        ));
    }

    /// When compacting, OpenCode ends a step with `stop` (the summary), sends
    /// itself a synthetic "Continue…" and keeps going in the same process.
    /// Closing the turn there would report it finished while the agent works.
    #[test]
    fn a_stop_mid_process_does_not_close_the_turn_but_the_exit_does() {
        let mut a = OpencodeAdapter::default();
        let mut ev =
            a.parse(r#"{"type":"step_start","sessionID":"s","part":{"type":"step-start"}}"#);
        ev.extend(a.parse(
            r###"{"type":"text","sessionID":"s","part":{"type":"text","text":"## Objective\n- summary"}}"###,
        ));
        ev.extend(a.parse(&step_finish("stop")));
        ev.extend(a.parse(
            r#"{"type":"text","sessionID":"s","part":{"type":"text","metadata":{"compaction_continue":true},"synthetic":true,"text":"Continue if you have next steps, or stop and ask for clarification if you are unsure how to proceed."}}"#,
        ));
        ev.extend(a.parse(r#"{"type":"step_start","sessionID":"s","part":{"type":"step-start"}}"#));
        ev.extend(a.parse(&step_finish("tool-calls")));
        assert!(
            !ev.iter().any(|e| matches!(e, Event::TurnEnd { .. })),
            "the compaction stop closed the turn: {ev:?}"
        );
        assert!(
            !ev.iter()
                .any(|e| matches!(e, Event::Message(t) if t.starts_with("Continue if"))),
            "synthetic text is not the agent's: {ev:?}"
        );
        // It died after working on (no final `stop`): not a clean close.
        assert!(matches!(
            &a.on_exit(None, "")[..],
            [Event::TurnEnd { ok: false, .. }]
        ));

        let mut b = OpencodeAdapter::default();
        b.parse(&step_finish("stop"));
        assert!(
            matches!(
                &b.on_exit(Some(0), "WARN mcp: rate limit header ignored")[..],
                [Event::TurnEnd { ok: true, .. }]
            ),
            "stop + exit 0 = clean close"
        );
        assert!(b.on_exit(Some(0), "").is_empty(), "only once");
    }

    #[test]
    fn real_error_closes_the_turn_once() {
        let text = fixture("opencode", "modelo-invalido.ndjson");
        let mut a = OpencodeAdapter::default();
        let ev = parse_all(&mut a, &text);
        assert!(
            matches!(ev.last().unwrap(), Event::TurnEnd { ok: false, error: Some(e), .. } if e.contains("Unexpected server error")),
            "{ev:?}"
        );
        assert!(a.on_exit(Some(1), "").is_empty());
    }

    #[test]
    fn a_step_with_tool_calls_does_not_close_but_a_quota_error_does() {
        let mut a = OpencodeAdapter::default();
        let ev = a.parse(&step_finish("tool-calls"));
        assert!(
            matches!(&ev[..], [Event::Session { .. }, Event::Usage { .. }]),
            "{ev:?}"
        );
        let ev = a.parse(
            r#"{"type":"error","sessionID":"s","error":{"name":"APIError","data":{"message":"Rate limit exceeded: free tier quota"}}}"#,
        );
        assert!(
            matches!(ev[0], Event::QuotaExhausted { resets_at: Some(_) })
                && matches!(ev[1], Event::TurnEnd { ok: false, .. }),
            "{ev:?}"
        );
    }

    /// UNVERIFIED against a real CLI (turn without tools): the `tool_use` shape
    /// comes from the `opencode run --format json` schema.
    #[test]
    fn tool_use_follows_the_documented_schema_unverified() {
        let mut a = OpencodeAdapter::default();
        let ev = a.parse(
            r#"{"type":"tool_use","sessionID":"s","part":{"type":"tool","callID":"c1","tool":"bash","state":{"status":"completed","input":{"command":"ls"},"output":"a\n"}}}"#,
        );
        assert!(
            matches!(&ev[..], [Event::Session { .. }, Event::ToolStart { id, name, detail: Some(d) }, Event::ToolEnd { ok: true, output: Some(_), .. }] if id == "c1" && name == "bash" && d == "ls"),
            "{ev:?}"
        );
    }

    /// The REAL stderr of `opencode run --print-logs --log-level ERROR` with the
    /// free tier exhausted. First the helper that titles the session (empty
    /// balance: does not count), then the agent with "Free usage limit
    /// reached". The turn closes on THAT line, with the process still alive,
    /// and only once.
    #[test]
    fn the_real_free_quota_log_closes_the_turn_at_once() {
        let err = fixture("opencode", "limite-gratis.stderr");
        let mut lines = err.lines();
        let mut a = OpencodeAdapter::default();
        let title = lines.next().unwrap();
        assert!(title.contains("small=true") && title.contains("balance is empty"));
        assert!(
            a.parse_stderr(title).is_empty(),
            "the helper without balance does not close the turn"
        );
        let before = now_ms();
        let ev = a.parse_stderr(lines.next().unwrap());
        assert!(
            matches!(&ev[..], [Event::QuotaExhausted { resets_at: Some(r) }, Event::TurnEnd { ok: false, error: Some(e), .. }]
                if *r > before && e.starts_with("Free usage limit reached")),
            "{ev:?}"
        );
        assert!(a.parse_stderr(&err).is_empty(), "only once");
        assert!(
            a.on_exit(None, &err).is_empty(),
            "killing it afterwards invents no other close"
        );
    }

    #[test]
    fn a_log_error_that_is_not_quota_does_not_close_the_turn() {
        let mut a = OpencodeAdapter::default();
        assert!(a
            .parse_stderr(r#"timestamp=x level=ERROR run=r message="stream error" small=false error.error="AI_APICallError: socket hang up""#)
            .is_empty());
        assert!(
            a.parse_stderr("loose text that is not a log: Free usage limit")
                .is_empty(),
            "only level=ERROR lines"
        );
        assert_eq!(
            error_from_log(r#"timestamp=x level=ERROR small=false error.error="AI_APICallError: Free usage limit reached. x""#)
                .as_deref(),
            Some("Free usage limit reached. x")
        );
        assert_eq!(
            error_from_log(
                r#"timestamp=x level=ERROR small=true error.error="Your balance is empty""#
            ),
            None
        );
    }

    /// With `--print-logs` the stderr carries the helper's complaints: if the
    /// process dies for another reason, the title agent's "rate limit" is not
    /// the main agent's quota.
    #[test]
    fn on_exit_ignores_the_helper_agents_logs() {
        let mut a = OpencodeAdapter::default();
        let r = a.on_exit(
            Some(1),
            "timestamp=x level=ERROR small=true error.error=\"429 Too Many Requests\"\nError: something else",
        );
        assert!(
            !r.iter().any(|e| matches!(e, Event::QuotaExhausted { .. })),
            "{r:?}"
        );
        assert!(
            matches!(&r[..], [Event::TurnEnd { ok: false, error: Some(e), .. }] if e.contains("something else")),
            "{r:?}"
        );
    }

    #[test]
    fn garbage_and_unknown_types_are_ignored() {
        let mut a = OpencodeAdapter::default();
        assert!(a.parse("not json").is_empty());
        assert!(a
            .parse(r#"{"type":"new_type","sessionID":"s"}"#)
            .iter()
            .all(|e| matches!(e, Event::Session { .. })));
    }

    #[test]
    fn probe_only_looks_on_path() {
        let p = OpencodeAdapter::default().probe();
        assert_eq!(p.version, None);
        assert_eq!(p.installed, crate::path::which("opencode").is_some());
    }

    #[test]
    fn command_is_run_json_with_logs_the_dir_and_the_prompt_last() {
        let task = Task::new("fix the bug", "/work/dir");
        let c = OpencodeAdapter::default().command(&task, None);
        assert_eq!(c.get_program(), "opencode");
        assert_eq!(c.get_current_dir(), Some(Path::new("/work/dir")));
        let a: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(a[0], "run");
        assert!(a.windows(2).any(|w| w == ["--log-level", "ERROR"]));
        assert!(a.contains(&"--print-logs".to_string()));
        assert!(a.windows(2).any(|w| w == ["--format", "json"]));
        assert!(a.windows(2).any(|w| w == ["--dir", "/work/dir"]));
        assert_eq!(&a[a.len() - 2..], ["--", "fix the bug"]);
        let pwd = c.get_envs().find(|(k, _)| *k == "PWD").and_then(|(_, v)| v);
        assert_eq!(pwd, Some(std::ffi::OsStr::new("/work/dir")));
        let h = Handoff {
            summary: "half done".into(),
            files_touched: vec![],
        };
        let c = OpencodeAdapter::default().command(&task, Some(&h));
        let prompt = c.get_args().last().unwrap().to_string_lossy().into_owned();
        assert!(prompt.starts_with("fix the bug") && prompt.contains("half done"));
    }
}
