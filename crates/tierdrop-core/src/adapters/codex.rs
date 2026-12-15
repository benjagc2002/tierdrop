//! Adapter for Codex (`codex exec --json`).
//!
//! Verified against real recorded output (`tests/fixtures/codex/`):
//! `thread.started`, `turn.started`, `item.completed{agent_message|error}`,
//! `turn.completed{usage}`, `error` and `turn.failed`. UNVERIFIED (no fixture
//! with tool use): the shapes of `command_execution`, `file_change`,
//! `mcp_tool_call` and `web_search` items, taken from the documented schema.

use super::{close_on_exit, is_quota, prompt_with_handoff, truncate};
use crate::{Adapter, Event, Handoff, Probe, Provider, Task};
use serde_json::Value;
use std::collections::HashSet;
use std::process::{Command, Stdio};

/// Longest tool output kept.
const OUTPUT_MAX: usize = 2_000;

#[derive(Debug, Default)]
pub struct CodexAdapter {
    /// Item ids whose `ToolStart` was already emitted.
    started: HashSet<String>,
    turn_ended: bool,
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// A Codex error `message` can be a JSON document serialized as text.
fn error_message(m: &str) -> String {
    serde_json::from_str::<Value>(m)
        .ok()
        .and_then(|v| {
            v.pointer("/error/message")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| m.to_string())
}

/// `(name, detail)` if the item is a tool call.
fn tool_of(item: &Value) -> Option<(String, Option<String>)> {
    match str_field(item, "type")? {
        "command_execution" => Some((
            "Bash".into(),
            str_field(item, "command").map(str::to_string),
        )),
        "file_change" => {
            let paths: Vec<&str> = item
                .get("changes")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|c| str_field(c, "path")).collect())
                .unwrap_or_default();
            Some((
                "Edit".into(),
                if paths.is_empty() {
                    None
                } else {
                    Some(paths.join(", "))
                },
            ))
        }
        "mcp_tool_call" => Some((
            format!(
                "{}.{}",
                str_field(item, "server").unwrap_or("mcp"),
                str_field(item, "tool").unwrap_or("?")
            ),
            None,
        )),
        "web_search" => Some((
            "WebSearch".into(),
            str_field(item, "query").map(str::to_string),
        )),
        _ => None,
    }
}

impl CodexAdapter {
    fn on_item(&mut self, phase: &str, item: &Value) -> Vec<Event> {
        let id = str_field(item, "id").unwrap_or("?").to_string();
        match str_field(item, "type") {
            Some("agent_message") if phase == "item.completed" => str_field(item, "text")
                .map(|t| vec![Event::Message(t.to_string())])
                .unwrap_or_default(),
            // Reasoning and error notes are not part of the normalized events.
            Some("reasoning") | Some("error") => Vec::new(),
            _ => {
                let Some((name, detail)) = tool_of(item) else {
                    return Vec::new();
                };
                let mut out = Vec::new();
                if self.started.insert(id.clone()) {
                    out.push(Event::ToolStart {
                        id: id.clone(),
                        name,
                        detail,
                    });
                }
                if phase == "item.completed" {
                    let ok = str_field(item, "status") == Some("completed")
                        && item.get("exit_code").and_then(Value::as_i64).unwrap_or(0) == 0;
                    let output =
                        str_field(item, "aggregated_output").map(|o| truncate(o, OUTPUT_MAX));
                    out.push(Event::ToolEnd { id, ok, output });
                }
                out
            }
        }
    }
}

impl Adapter for CodexAdapter {
    fn provider(&self) -> Provider {
        Provider::Codex
    }

    fn probe(&self) -> Probe {
        Probe {
            installed: crate::path::which(Provider::Codex.binary()).is_some(),
            version: None,
        }
    }

    fn command(&self, task: &Task, resume: Option<&Handoff>) -> Command {
        let mut c = Command::new(Provider::Codex.binary());
        c.args(["exec", "--json", "-s", "workspace-write", "-C"])
            .arg(&task.cwd);
        // `--` so a prompt starting with `-` is not read as a flag.
        c.arg("--").arg(prompt_with_handoff(task, resume));
        // Codex reads stdin when it is a pipe: never leave it open.
        c.current_dir(&task.cwd).stdin(Stdio::null());
        c
    }

    fn parse(&mut self, line: &str) -> Vec<Event> {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            return Vec::new();
        };
        match str_field(&v, "type") {
            Some("thread.started") => str_field(&v, "thread_id")
                .map(|t| {
                    vec![Event::Session {
                        session_id: t.to_string(),
                        model: None,
                    }]
                })
                .unwrap_or_default(),
            Some(phase @ ("item.started" | "item.updated" | "item.completed")) => {
                match v.get("item") {
                    Some(item) => self.on_item(phase, item),
                    None => Vec::new(),
                }
            }
            Some("turn.completed") => {
                let u = v.get("usage").cloned().unwrap_or(Value::Null);
                let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
                let cached = n("cached_input_tokens");
                self.turn_ended = true;
                vec![
                    Event::Usage {
                        // In Codex `input_tokens` includes the cached part.
                        input_tokens: n("input_tokens").saturating_sub(cached),
                        output_tokens: n("output_tokens"),
                        cost_usd: None,
                    },
                    Event::TurnEnd {
                        ok: true,
                        error: None,
                        duration_ms: None,
                        cost_usd: None,
                    },
                ]
            }
            Some("turn.failed") => {
                let msg = v
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(error_message)
                    .unwrap_or_else(|| "the turn failed".into());
                self.turn_ended = true;
                let mut out = Vec::new();
                if is_quota(&msg) {
                    out.push(Event::QuotaExhausted { resets_at: None });
                }
                out.push(Event::TurnEnd {
                    ok: false,
                    error: Some(msg),
                    duration_ms: None,
                    cost_usd: None,
                });
                out
            }
            // A bare `error`: the same text arrives later in `turn.failed`.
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
    use super::*;
    use crate::adapters::test_support::{fixture, parse_all};
    use std::path::Path;

    #[test]
    fn real_turn_gives_session_message_usage_and_end() {
        let ev = parse_all(
            &mut CodexAdapter::default(),
            &fixture("codex", "turno-ok.ndjson"),
        );
        assert!(
            matches!(&ev[0], Event::Session { session_id, .. } if session_id == "01a26d2e-90d9-7970-8af7-692fa943fcd6"),
            "{ev:?}"
        );
        assert!(ev.contains(&Event::Message("ok".into())));
        // `input_tokens` includes the cached part: 20472 - 7424.
        assert!(
            ev.iter().any(|e| matches!(e, Event::Usage { input_tokens, output_tokens: 17, cost_usd: None } if *input_tokens == 20472 - 7424)),
            "{ev:?}"
        );
        assert!(matches!(
            ev.last().unwrap(),
            Event::TurnEnd {
                ok: true,
                cost_usd: None,
                ..
            }
        ));
    }

    #[test]
    fn real_model_not_available_ends_with_an_error_and_is_not_quota() {
        let text = fixture("codex", "modelo-no-disponible.ndjson");
        let mut a = CodexAdapter::default();
        let ev = parse_all(&mut a, &text);
        assert!(
            matches!(ev.last().unwrap(), Event::TurnEnd { ok: false, error: Some(e), .. } if e.contains("model_not_found") || e.contains("not supported")),
            "{ev:?}"
        );
        assert_eq!(
            ev.iter()
                .filter(|e| matches!(e, Event::TurnEnd { .. }))
                .count(),
            1,
            "the bare error does not duplicate the end"
        );
        assert!(
            !ev.iter().any(|e| matches!(e, Event::QuotaExhausted { .. })),
            "not a quota failure"
        );
        // Already closed: on exit nothing is duplicated.
        let stderr = fixture("codex", "modelo-no-disponible.stderr");
        assert!(a.on_exit(Some(1), &stderr).is_empty());
    }

    #[test]
    fn quota_in_turn_failed_and_on_exit() {
        let mut a = CodexAdapter::default();
        let ev = a.parse(
            r#"{"type":"turn.failed","error":{"message":"You've hit your usage limit. Try again at 4:12 PM."}}"#,
        );
        assert!(
            matches!(ev[0], Event::QuotaExhausted { resets_at: None }),
            "{ev:?}"
        );
        assert!(matches!(ev[1], Event::TurnEnd { ok: false, .. }));
        let mut b = CodexAdapter::default();
        let ev = b.on_exit(Some(1), "ERROR: usage limit reached");
        assert!(
            matches!(ev[0], Event::QuotaExhausted { .. })
                && matches!(ev[1], Event::TurnEnd { ok: false, .. }),
            "{ev:?}"
        );
    }

    #[test]
    fn a_nested_json_error_message_is_unwrapped() {
        assert_eq!(
            error_message(r#"{"error":{"message":"boom"}}"#),
            "boom".to_string()
        );
        assert_eq!(error_message("plain"), "plain".to_string());
    }

    /// UNVERIFIED against a real CLI: the tool item shapes come from the
    /// documented `codex exec --json` schema, not from a fixture. This test
    /// only pins what the adapter assumes.
    #[test]
    fn tool_items_follow_the_documented_schema_unverified() {
        let mut a = CodexAdapter::default();
        let i = a.parse(
            r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"ls","status":"in_progress"}}"#,
        );
        assert!(
            matches!(&i[..], [Event::ToolStart { id, name, detail: Some(d) }] if id == "item_1" && name == "Bash" && d == "ls"),
            "{i:?}"
        );
        let f = a.parse(
            r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"ls","aggregated_output":"a\n","exit_code":0,"status":"completed"}}"#,
        );
        assert!(
            matches!(&f[..], [Event::ToolEnd { id, ok: true, output: Some(o) }] if id == "item_1" && o == "a\n"),
            "{f:?}"
        );
        let x = a.parse(
            r#"{"type":"item.completed","item":{"id":"item_2","type":"command_execution","command":"false","aggregated_output":"","exit_code":1,"status":"failed"}}"#,
        );
        assert!(
            matches!(
                &x[..],
                [Event::ToolStart { .. }, Event::ToolEnd { ok: false, .. }]
            ),
            "completed with no prior start emits both: {x:?}"
        );
    }

    #[test]
    fn reasoning_and_error_items_are_dropped() {
        let ev = parse_all(
            &mut CodexAdapter::default(),
            r#"{"type":"item.completed","item":{"id":"r","type":"reasoning","text":"hmm"}}
{"type":"item.completed","item":{"id":"e","type":"error","message":"Model metadata not found"}}"#,
        );
        assert!(ev.is_empty(), "{ev:?}");
    }

    #[test]
    fn garbage_and_unknown_types_are_ignored() {
        let mut a = CodexAdapter::default();
        assert!(a.parse("Reading additional input from stdin...").is_empty());
        assert!(a.parse(r#"{"type":"something.new"}"#).is_empty());
        assert!(a
            .parse(r#"{"type":"item.completed","item":{"id":"x","type":"new_kind"}}"#)
            .is_empty());
    }

    #[test]
    fn probe_only_looks_on_path() {
        let p = CodexAdapter::default().probe();
        assert_eq!(p.version, None);
        assert_eq!(p.installed, crate::path::which("codex").is_some());
    }

    #[test]
    fn command_is_exec_json_in_a_workspace_sandbox_with_the_prompt_last() {
        let task = Task::new("fix the bug", "/work/dir");
        let c = CodexAdapter::default().command(&task, None);
        assert_eq!(c.get_program(), "codex");
        assert_eq!(c.get_current_dir(), Some(Path::new("/work/dir")));
        let a: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(&a[..2], ["exec", "--json"]);
        assert!(a.windows(2).any(|w| w == ["-s", "workspace-write"]));
        assert!(a.windows(2).any(|w| w == ["-C", "/work/dir"]));
        assert_eq!(&a[a.len() - 2..], ["--", "fix the bug"]);
        let h = Handoff {
            summary: "half done".into(),
            files_touched: vec![],
        };
        let a = CodexAdapter::default().command(&task, Some(&h));
        let prompt = a.get_args().last().unwrap().to_string_lossy().into_owned();
        assert!(prompt.starts_with("fix the bug") && prompt.contains("half done"));
    }
}
