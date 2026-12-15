//! Adapter for Claude Code (`claude -p --output-format stream-json`).
//!
//! Verified against real recorded output (`tests/fixtures/claude/`): `init`,
//! streamed `text_delta`s, complete `assistant` messages, `tool_use` /
//! `tool_result`, `rate_limit_event`, and the final `result`.

use super::{close_on_exit, prompt_with_handoff};
use crate::{Adapter, Event, Handoff, Probe, Provider, Task};
use serde_json::Value;
use std::collections::HashSet;
use std::process::{Command, Stdio};

/// How much output of a tool that succeeded is kept: it is rarely read.
const OUTPUT_KEEP_OK: usize = 400;
/// And of one that failed: the reason is the only thing that matters.
const OUTPUT_KEEP_ERR: usize = 3_000;
/// Longest one-line summary of a tool call.
const DETAIL_MAX: usize = 240;
/// Longest Bash command kept whole.
const BASH_COMMAND_MAX: usize = 4_000;
/// Longest string value kept in the arguments of an MCP tool call.
const MCP_ARG_MAX: usize = 120;

/// Bash commands refused by rule. `--disallowedTools` wins over any permission
/// mode, so these stay blocked even with `bypassPermissions`.
const DENIED_BASH: [&str; 5] = ["git push", "git reset --hard", "rm -rf", "pkill", "killall"];

#[derive(Debug, Default)]
pub struct ClaudeAdapter {
    session: Option<String>,
    /// Ids of `Task`/`Agent` tool calls (sub-agents). They are not reported, so
    /// their results must not be either.
    subagents: HashSet<String>,
    turn_ended: bool,
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// Cut to `max` chars including the ellipsis, without splitting a character.
fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max - 1).collect();
    format!("{}…", cut.trim_end())
}

/// One-line summary of a tool call: the field that matters for that tool.
/// Field names are searched from a list, not per agent, so a schema tweak
/// usually keeps working.
fn tool_detail(name: &str, input: Option<&Value>) -> Option<String> {
    let input = input?;
    let fields: &[&str] = match name {
        "Bash" => &["command", "cmd", "script"],
        "Read" | "Write" | "Edit" | "NotebookEdit" => {
            &["file_path", "filePath", "target_file", "path"]
        }
        "Glob" | "Grep" => &["pattern", "query", "target_directory", "path"],
        "WebFetch" => &["url", "query"],
        "Task" => &["description", "prompt"],
        _ => &[
            "file_path",
            "filePath",
            "target_file",
            "path",
            "command",
            "query",
        ],
    };
    let raw = fields.iter().find_map(|f| str_field(input, f))?;
    let clean = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(clip(&clean, DETAIL_MAX))
}

/// The whole Bash command, line breaks included.
fn bash_command(input: &Value) -> Option<String> {
    let c = str_field(input, "command")?.trim();
    if c.is_empty() {
        return None;
    }
    Some(if c.chars().count() > BASH_COMMAND_MAX {
        c.chars().take(BASH_COMMAND_MAX).collect::<String>() + "…"
    } else {
        c.to_string()
    })
}

/// Arguments of an MCP tool call as compact JSON, long strings shortened.
fn mcp_args(input: &Value) -> Option<String> {
    let o = input.as_object()?;
    if o.is_empty() {
        return None;
    }
    let short: serde_json::Map<String, Value> = o
        .iter()
        .map(|(k, v)| {
            let v = match v {
                Value::String(s) if s.chars().count() > MCP_ARG_MAX => {
                    Value::String(s.chars().take(MCP_ARG_MAX).collect::<String>() + "…")
                }
                other => other.clone(),
            };
            (k.clone(), v)
        })
        .collect();
    Some(Value::Object(short).to_string())
}

/// Keep little of a successful tool output and much of a failed one (the end,
/// where the reason usually is). Empty output is `None`, not an empty string.
fn clip_output(text: &str, ok: bool) -> Option<String> {
    let clean = text.trim();
    if clean.is_empty() {
        return None;
    }
    let keep = if ok { OUTPUT_KEEP_OK } else { OUTPUT_KEEP_ERR };
    let len = clean.chars().count();
    if len <= keep {
        return Some(clean.to_string());
    }
    let tail: String = clean.chars().skip(len - keep).collect();
    Some(format!("…(truncated)\n{tail}"))
}

/// A `tool_result` body arrives either as a string or as a list of text blocks.
fn tool_result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| str_field(b, "text"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The cost of THIS turn. With `--resume` the CLI's `total_cost_usd` carries
/// the whole session; `model_usage_since_last_result` has only this result's
/// share, per model. `None` when the CLI does not report it.
fn turn_cost(result: &Value) -> Option<f64> {
    let m = result.get("model_usage_since_last_result")?.as_object()?;
    let costs: Vec<f64> = m
        .values()
        .filter_map(|x| x.get("costUSD").and_then(Value::as_f64))
        .collect();
    (!costs.is_empty()).then(|| costs.iter().sum())
}

/// The model that really served the turn: the costliest entry of `modelUsage`.
/// `init` only says which model was requested. `None` if the CLI omits it.
fn serving_model(result: &Value) -> Option<String> {
    let usage = result.get("modelUsage")?.as_object()?;
    let mut best: Option<(&String, f64)> = None;
    for (name, u) in usage {
        let cost = u.get("costUSD").and_then(Value::as_f64).unwrap_or(0.0);
        if best.is_none_or(|(_, c)| cost > c) {
            best = Some((name, cost));
        }
    }
    best.map(|(n, _)| n.clone())
}

impl ClaudeAdapter {
    fn on_assistant(&mut self, v: &Value, out: &mut Vec<Event>) {
        let Some(content) = v.pointer("/message/content").and_then(Value::as_array) else {
            return;
        };
        // A tool call outweighs the text next to it: it is what will happen.
        let tool = content
            .iter()
            .find(|b| str_field(b, "type") == Some("tool_use"));
        if let Some(block) = tool {
            let name = str_field(block, "name").unwrap_or("tool");
            let id = str_field(block, "id").unwrap_or_default().to_string();
            if name == "Task" || name == "Agent" {
                self.subagents.insert(id);
                return;
            }
            let input = block.get("input");
            let summary = tool_detail(name, input);
            let detail = if name.starts_with("mcp__") {
                input.and_then(mcp_args).or(summary)
            } else if name == "Bash" {
                input.and_then(bash_command).or(summary)
            } else {
                summary
            };
            out.push(Event::ToolStart {
                id,
                name: name.to_string(),
                detail,
            });
            return;
        }
        let text: String = content
            .iter()
            .filter(|b| str_field(b, "type") == Some("text"))
            .filter_map(|b| str_field(b, "text"))
            .collect();
        if !text.is_empty() {
            out.push(Event::Message(text));
        }
    }

    fn on_tool_result(&mut self, v: &Value, out: &mut Vec<Event>) {
        let Some(content) = v.pointer("/message/content").and_then(Value::as_array) else {
            return;
        };
        let Some(block) = content
            .iter()
            .find(|b| str_field(b, "type") == Some("tool_result"))
        else {
            return;
        };
        let id = str_field(block, "tool_use_id")
            .unwrap_or_default()
            .to_string();
        if self.subagents.remove(&id) {
            return;
        }
        let ok = !block
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        out.push(Event::ToolEnd {
            output: clip_output(&tool_result_text(block), ok),
            id,
            ok,
        });
    }

    fn on_stream_event(v: &Value, out: &mut Vec<Event>) {
        let Some(event) = v.get("event") else { return };
        if str_field(event, "type") != Some("content_block_delta") {
            return;
        }
        let Some(delta) = event.get("delta") else {
            return;
        };
        if str_field(delta, "type") == Some("text_delta") {
            if let Some(t) = str_field(delta, "text") {
                out.push(Event::TextDelta(t.to_string()));
            }
        }
    }

    /// `allowed*` statuses let work continue (a warning at most): nothing to
    /// report. Anything else stops the account.
    fn on_rate_limit(v: &Value, out: &mut Vec<Event>) {
        let Some(info) = v.get("rate_limit_info") else {
            return;
        };
        let status = str_field(info, "status").unwrap_or("allowed");
        if status.starts_with("allowed") {
            return;
        }
        let resets_at = info
            .get("resetsAt")
            .and_then(Value::as_u64)
            .map(|s| s * 1000);
        out.push(Event::QuotaExhausted { resets_at });
    }

    fn on_result(&mut self, v: &Value, out: &mut Vec<Event>) {
        // Which model really answered, then usage, then the end of the turn:
        // the cost is known before the turn is declared closed.
        if let (Some(session_id), Some(model)) = (self.session.clone(), serving_model(v)) {
            out.push(Event::Session {
                session_id,
                model: Some(model),
            });
        }
        let u = v.get("usage");
        let n = |k: &str| {
            u.and_then(|u| u.get(k))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        };
        // Cache *writes* are billed (at a premium), so they count as input.
        let input_tokens = n("input_tokens") + n("cache_creation_input_tokens");
        let output_tokens = n("output_tokens");
        let total_cost = v.get("total_cost_usd").and_then(Value::as_f64);
        let cost_usd = turn_cost(v).or(total_cost);
        if input_tokens > 0
            || output_tokens > 0
            || n("cache_read_input_tokens") > 0
            || cost_usd.is_some()
        {
            out.push(Event::Usage {
                input_tokens,
                output_tokens,
                cost_usd,
            });
        }
        let ok = !v.get("is_error").and_then(Value::as_bool).unwrap_or(false)
            && str_field(v, "subtype").unwrap_or("success") == "success";
        let error = if ok {
            None
        } else {
            str_field(v, "result")
                .or_else(|| str_field(v, "error"))
                .map(str::to_string)
        };
        self.turn_ended = true;
        out.push(Event::TurnEnd {
            ok,
            error,
            duration_ms: v.get("duration_ms").and_then(Value::as_u64),
            cost_usd,
        });
    }
}

impl Adapter for ClaudeAdapter {
    fn provider(&self) -> Provider {
        Provider::Claude
    }

    fn probe(&self) -> Probe {
        Probe {
            installed: crate::path::which(Provider::Claude.binary()).is_some(),
            version: None,
        }
    }

    fn command(&self, task: &Task, resume: Option<&Handoff>) -> Command {
        let mut c = Command::new(Provider::Claude.binary());
        c.args([
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--permission-mode",
            "bypassPermissions",
            "--disallowedTools",
        ]);
        c.args(DENIED_BASH.iter().map(|r| format!("Bash({r}:*)")));
        // `--disallowedTools` takes a list: `--` ends it before the prompt.
        c.arg("--").arg(prompt_with_handoff(task, resume));
        c.current_dir(&task.cwd).stdin(Stdio::null());
        c
    }

    fn parse(&mut self, line: &str) -> Vec<Event> {
        let line = line.trim();
        if !line.starts_with('{') {
            return Vec::new();
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        match str_field(&v, "type") {
            Some("system") => {
                if str_field(&v, "subtype") == Some("init") {
                    if let Some(id) = str_field(&v, "session_id") {
                        self.session = Some(id.to_string());
                        // `init` names the requested model, not the real one.
                        out.push(Event::Session {
                            session_id: id.to_string(),
                            model: None,
                        });
                    }
                }
            }
            Some("assistant") => self.on_assistant(&v, &mut out),
            Some("user") => self.on_tool_result(&v, &mut out),
            Some("stream_event") => Self::on_stream_event(&v, &mut out),
            Some("rate_limit_event") => Self::on_rate_limit(&v, &mut out),
            Some("result") => self.on_result(&v, &mut out),
            _ => {}
        }
        out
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

    fn lines(ls: &[&str]) -> Vec<Event> {
        parse_all(&mut ClaudeAdapter::default(), &ls.join("\n"))
    }

    fn args(c: &Command) -> Vec<String> {
        c.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn real_haiku_turn_gives_session_text_message_usage_and_end() {
        let ev = parse_all(
            &mut ClaudeAdapter::default(),
            &fixture("claude", "turno-ok.ndjson"),
        );
        assert!(
            matches!(&ev[0], Event::Session { session_id, .. } if session_id == "7e156136-1a03-4fe2-9b09-956258d96284"),
            "{ev:?}"
        );
        assert!(
            ev.iter().any(
                |e| matches!(e, Event::Session { model: Some(m), .. } if m == "claude-haiku-5-5")
            ),
            "the real model comes from the CLI: {ev:?}"
        );
        assert!(ev.contains(&Event::TextDelta("ok".into())));
        assert!(ev.contains(&Event::Message("ok".into())));
        // Cache writes count as input: 2 + 56691.
        assert!(
            ev.iter().any(|e| matches!(e, Event::Usage { input_tokens, output_tokens: 4, .. } if *input_tokens == 2 + 56691)),
            "{ev:?}"
        );
        let end = ev.last().unwrap();
        assert!(
            matches!(end, Event::TurnEnd { ok: true, cost_usd: Some(c), .. } if *c > 0.01),
            "{end:?}"
        );
        // Usage comes before the end of the turn.
        let usage = ev
            .iter()
            .position(|e| matches!(e, Event::Usage { .. }))
            .unwrap();
        assert!(usage < ev.len() - 1);
    }

    #[test]
    fn invalid_model_closes_with_the_real_error() {
        let ev = parse_all(
            &mut ClaudeAdapter::default(),
            &fixture("claude", "modelo-invalido.ndjson"),
        );
        assert!(
            matches!(ev.last().unwrap(), Event::TurnEnd { ok: false, error: Some(e), .. } if e.contains("no-existe-xyz")),
            "{ev:?}"
        );
    }

    #[test]
    fn with_resume_the_cost_is_the_turns_not_the_sessions() {
        // `--resume` makes the CLI carry `total_cost_usd` for the whole
        // session; the turn's own cost comes from
        // `model_usage_since_last_result`.
        let ev = parse_all(
            &mut ClaudeAdapter::default(),
            &fixture("claude", "resume-acumulado.ndjson"),
        );
        let usage_cost = ev.iter().find_map(|e| match e {
            Event::Usage { cost_usd, .. } => *cost_usd,
            _ => None,
        });
        assert!((usage_cost.unwrap() - 1.329235).abs() < 1e-6, "{ev:?}");
        assert!(
            matches!(ev.last().unwrap(), Event::TurnEnd { cost_usd: Some(x), .. } if (*x - 1.329235).abs() < 1e-6),
            "{ev:?}"
        );
        // First turn of a session: cumulative and per-turn coincide.
        let ev = parse_all(
            &mut ClaudeAdapter::default(),
            &fixture("claude", "primer-turno-opus.ndjson"),
        );
        assert!(
            matches!(ev.last().unwrap(), Event::TurnEnd { cost_usd: Some(x), .. } if (*x - 0.6599198).abs() < 1e-6),
            "{ev:?}"
        );
        // An older CLI without the field keeps `total_cost_usd`.
        let old = lines(&[
            r#"{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.5,"usage":{"output_tokens":7}}"#,
        ]);
        assert!(
            matches!(old.last().unwrap(), Event::TurnEnd { cost_usd: Some(x), .. } if (*x - 0.5).abs() < 1e-9)
        );
    }

    #[test]
    fn init_carries_the_session() {
        let ev = lines(&[
            r#"{"type":"system","subtype":"init","session_id":"abc-123","model":"claude-sonnet-5","cwd":"/tmp"}"#,
        ]);
        assert_eq!(
            ev,
            vec![Event::Session {
                session_id: "abc-123".into(),
                model: None
            }]
        );
    }

    #[test]
    fn a_tool_call_outweighs_the_text_beside_it() {
        let ev = lines(&[
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Let me run the tests."},{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"npm   test"}}]}}"#,
        ]);
        assert_eq!(
            ev,
            vec![Event::ToolStart {
                id: "toolu_1".into(),
                name: "Bash".into(),
                detail: Some("npm   test".into()),
            }]
        );
        let text = lines(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"All done."}]}}"#,
        ]);
        assert_eq!(text, vec![Event::Message("All done.".into())]);
    }

    #[test]
    fn bash_keeps_the_whole_command_and_mcp_its_arguments() {
        let ev = lines(&[
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"git show abc123 -- docs/x.md | tail -40\ngit status","description":"Read yesterday's close"}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"mcp__github__create_issue","input":{"repo":"acme/app","title":"paywall","body":"x"}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t3","name":"mcp__github__list_repos","input":{}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t4","name":"Read","input":{"file_path":"/r/board.json"}}]}}"#,
        ]);
        let detail = |i: usize| match &ev[i] {
            Event::ToolStart { detail, .. } => detail.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            detail(0),
            Some("git show abc123 -- docs/x.md | tail -40\ngit status".into())
        );
        let args: Value = serde_json::from_str(&detail(1).unwrap()).unwrap();
        assert_eq!(args["repo"], "acme/app");
        assert_eq!(args["title"], "paywall");
        assert_eq!(detail(2), None, "no arguments, no detail");
        assert_eq!(detail(3), Some("/r/board.json".into()));
    }

    #[test]
    fn each_tool_is_summarized_by_what_matters() {
        let d = |name: &str, input: Value| tool_detail(name, Some(&input));
        assert_eq!(
            d("Write", serde_json::json!({"file_path":"src/a.ts"})),
            Some("src/a.ts".into())
        );
        assert_eq!(
            d("Grep", serde_json::json!({"pattern":"TODO"})),
            Some("TODO".into())
        );
        // An unknown tool is never guessed at.
        assert_eq!(d("Whatever", serde_json::json!({"x":1})), None);
    }

    #[test]
    fn a_long_summary_is_cut_without_splitting_accents() {
        let long = "á".repeat(400);
        let out = tool_detail("Grep", Some(&serde_json::json!({ "pattern": long }))).unwrap();
        assert!(out.chars().count() <= DETAIL_MAX);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn tool_result_says_whether_it_worked_and_what_it_left() {
        let ok = lines(&[
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}}"#,
        ]);
        assert_eq!(
            ok,
            vec![Event::ToolEnd {
                id: "toolu_1".into(),
                ok: true,
                output: Some("ok".into())
            }]
        );
        let bad = lines(&[
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","is_error":true}]}}"#,
        ]);
        assert_eq!(
            bad,
            vec![Event::ToolEnd {
                id: "toolu_1".into(),
                ok: false,
                output: None
            }]
        );
    }

    #[test]
    fn the_reason_of_a_failed_tool_reaches_the_output() {
        let ev = lines(&[
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t9","is_error":true,"content":"This command requires approval"}]}}"#,
        ]);
        assert!(
            matches!(&ev[..], [Event::ToolEnd { ok: false, output: Some(o), .. }] if o.contains("requires approval")),
            "{ev:?}"
        );
    }

    #[test]
    fn tool_result_content_may_be_a_string_or_a_list_of_blocks() {
        let ev = lines(&[
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"three files"}]}]}}"#,
        ]);
        assert!(
            matches!(&ev[..], [Event::ToolEnd { output: Some(o), .. }] if o == "three files"),
            "{ev:?}"
        );
    }

    #[test]
    fn output_keeps_less_when_it_worked_and_more_when_it_failed() {
        let long = "x".repeat(5_000);
        let good = clip_output(&long, true).unwrap();
        let bad = clip_output(&long, false).unwrap();
        assert!(good.chars().count() < bad.chars().count());
        assert!(good.starts_with("…(truncated)"), "say that text is missing");
        assert!(
            bad.ends_with('x'),
            "the end is kept: that is where the reason is"
        );
        assert_eq!(clip_output("   ", true), None, "blank is not an output");
    }

    #[test]
    fn tool_calls_pair_up_by_id_in_a_multi_step_session() {
        let ev = lines(&[
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"a.rs"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"fn main(){}"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"Write","input":{"file_path":"b.rs"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","content":"written"}]}}"#,
        ]);
        let starts: Vec<_> = ev
            .iter()
            .filter_map(|e| match e {
                Event::ToolStart { id, name, .. } => Some((id.as_str(), name.as_str())),
                _ => None,
            })
            .collect();
        let ends: Vec<_> = ev
            .iter()
            .filter_map(|e| match e {
                Event::ToolEnd { id, ok, .. } => Some((id.as_str(), *ok)),
                _ => None,
            })
            .collect();
        assert_eq!(starts, vec![("t1", "Read"), ("t2", "Write")]);
        assert_eq!(ends, vec![("t1", true), ("t2", true)]);
    }

    #[test]
    fn thinking_is_dropped_and_partial_text_is_kept() {
        let ev = lines(&[
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me see"}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"He"}}}"#,
        ]);
        assert_eq!(ev, vec![Event::TextDelta("He".into())]);
    }

    #[test]
    fn garbage_and_unknown_types_are_ignored() {
        let mut a = ClaudeAdapter::default();
        for l in [
            "",
            "   ",
            "this is not json",
            "{broken",
            r#"{"type":"something_new","x":1}"#,
            r#"{"type":"system","subtype":"compact_boundary"}"#,
            r#"{"type":"assistant","message":{"content":[]}}"#,
            r#"{"no":"type"}"#,
            r#"{"type":"stream_event","event":{"type":"message_start"}}"#,
        ] {
            assert!(a.parse(l).is_empty(), "should not understand: {l}");
        }
    }

    #[test]
    fn sub_agent_calls_are_dropped_along_with_their_results() {
        let mut a = ClaudeAdapter::default();
        let start = a.parse(
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Task","input":{"description":"review","prompt":"x"}}]}}"#,
        );
        assert!(start.is_empty(), "{start:?}");
        let end = a.parse(
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"done"}]}}"#,
        );
        assert!(end.is_empty(), "{end:?}");
    }

    #[test]
    fn rejection_is_quota_but_a_warning_or_an_allowance_is_not() {
        let mut a = ClaudeAdapter::default();
        let lim = a.parse(
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1787029200}}"#,
        );
        assert_eq!(
            lim,
            vec![Event::QuotaExhausted {
                resets_at: Some(1_787_029_200_000)
            }]
        );
        // Real: an account with work done warns and *keeps going*.
        assert!(a
            .parse(r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":1787569200,"rateLimitType":"seven_day","utilization":0.83,"surpassedThreshold":0.75}}"#)
            .is_empty());
        assert!(a
            .parse(r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1787335200,"rateLimitType":"five_hour","isUsingOverage":false}}"#)
            .is_empty());
        assert!(crate::adapters::is_quota(
            "Claude AI usage limit reached|1787029200"
        ));
    }

    #[test]
    fn usage_counts_cache_writes_as_input_and_precedes_the_end() {
        let ev = lines(&[
            r#"{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.0301454,"usage":{"input_tokens":10,"cache_creation_input_tokens":14061,"cache_read_input_tokens":18134,"output_tokens":40,"output_tokens_details":{"thinking_tokens":33}}}"#,
        ]);
        assert_eq!(
            ev[0],
            Event::Usage {
                input_tokens: 10 + 14061,
                output_tokens: 40,
                cost_usd: Some(0.0301454)
            }
        );
        assert!(matches!(ev[1], Event::TurnEnd { ok: true, .. }));
    }

    #[test]
    fn a_result_without_numbers_emits_no_empty_usage() {
        let ev = lines(&[r#"{"type":"result","subtype":"success","is_error":false}"#]);
        assert!(
            !ev.iter().any(|e| matches!(e, Event::Usage { .. })),
            "{ev:?}"
        );
    }

    #[test]
    fn a_failed_result_carries_its_error_and_duration() {
        let ev = lines(&[
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"context ran out","duration_ms":4200}"#,
        ]);
        assert_eq!(
            ev,
            vec![Event::TurnEnd {
                ok: false,
                error: Some("context ran out".into()),
                duration_ms: Some(4200),
                cost_usd: None
            }]
        );
    }

    #[test]
    fn the_result_names_the_model_that_really_answered() {
        let mut a = ClaudeAdapter::default();
        a.parse(
            r#"{"type":"system","subtype":"init","session_id":"s1","model":"claude-haiku-5-5"}"#,
        );
        let ev = a.parse(
            r#"{"type":"result","subtype":"success","is_error":false,"modelUsage":{"claude-haiku-5-5":{"costUSD":0.001},"claude-sonnet-5-5":{"costUSD":0.12}}}"#,
        );
        assert_eq!(
            ev[0],
            Event::Session {
                session_id: "s1".into(),
                model: Some("claude-sonnet-5-5".into())
            }
        );
        assert!(matches!(ev.last(), Some(Event::TurnEnd { .. })));
        // Without `modelUsage` nothing is invented.
        let mut b = ClaudeAdapter::default();
        b.parse(r#"{"type":"system","subtype":"init","session_id":"s2"}"#);
        let none = b.parse(r#"{"type":"result","subtype":"success","is_error":false}"#);
        assert!(!none.iter().any(|e| matches!(e, Event::Session { .. })));
    }

    #[test]
    fn exit_closes_the_turn_only_if_the_cli_did_not() {
        let mut a = ClaudeAdapter::default();
        let ev = a.on_exit(Some(1), "Error: You've hit your usage limit");
        assert!(matches!(ev[0], Event::QuotaExhausted { .. }), "{ev:?}");
        assert!(matches!(ev[1], Event::TurnEnd { ok: false, .. }));
        assert!(a.on_exit(Some(1), "x").is_empty(), "only once");

        let mut done = ClaudeAdapter::default();
        for l in fixture("claude", "turno-ok.ndjson").lines() {
            done.parse(l);
        }
        assert!(done.on_exit(Some(0), "").is_empty(), "already closed");
    }

    #[test]
    fn probe_only_looks_on_path() {
        let p = ClaudeAdapter::default().probe();
        assert_eq!(p.version, None);
        assert_eq!(p.installed, crate::path::which("claude").is_some());
    }

    #[test]
    fn command_is_print_mode_with_streaming_json_and_the_prompt_last() {
        let task = Task::new("fix the bug", "/work/dir");
        let c = ClaudeAdapter::default().command(&task, None);
        assert_eq!(c.get_program(), "claude");
        assert_eq!(c.get_current_dir(), Some(Path::new("/work/dir")));
        let a = args(&c);
        assert_eq!(a[0], "-p");
        assert!(a
            .windows(2)
            .any(|w| w == ["--output-format", "stream-json"]));
        assert!(a.contains(&"--verbose".to_string()));
        assert!(a.contains(&"--include-partial-messages".to_string()));
        assert!(a.contains(&"Bash(git push:*)".to_string()));
        assert_eq!(&a[a.len() - 2..], ["--", "fix the bug"]);
        assert!(
            !a.contains(&"--resume".to_string()),
            "no session resume yet"
        );
    }

    #[test]
    fn command_appends_the_handoff_to_the_prompt() {
        let task = Task::new("fix the bug", ".");
        let h = Handoff {
            summary: "parser half done".into(),
            files_touched: vec!["src/p.rs".into()],
        };
        let a = args(&ClaudeAdapter::default().command(&task, Some(&h)));
        let prompt = a.last().unwrap();
        assert!(prompt.starts_with("fix the bug"), "{prompt}");
        assert!(prompt.contains("parser half done"), "{prompt}");
        assert!(prompt.contains("src/p.rs"), "{prompt}");
    }
}
