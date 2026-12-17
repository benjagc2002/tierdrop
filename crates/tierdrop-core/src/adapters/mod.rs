//! One adapter per agent CLI, plus the helpers they share.
//!
//! Each adapter is tested against *real* recorded output in
//! `tests/fixtures/<provider>/` (crate root), never against invented JSON.

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod opencode;

use crate::{Adapter, Event, Handoff, Provider, Task};

/// The adapter for `p`, or `None` if tierdrop cannot drive it yet.
pub fn for_provider(p: Provider) -> Option<Box<dyn Adapter>> {
    match p {
        Provider::Claude => Some(Box::new(claude::ClaudeAdapter::default())),
        Provider::Codex => Some(Box::new(codex::CodexAdapter::default())),
        Provider::Opencode => Some(Box::new(opencode::OpencodeAdapter::default())),
        Provider::Antigravity => Some(Box::new(antigravity::AntigravityAdapter::default())),
        Provider::Gemini => None,
    }
}

/// Does this text (stderr or an error message) mean "out of quota"?
/// Phrases are specific on purpose: a bare "limit" also appears in "context limit".
pub fn is_quota(text: &str) -> bool {
    const PHRASES: &[&str] = &[
        "usage limit",
        "rate limit",
        "rate_limit",
        "quota",
        "resource_exhausted",
        "limit reached",
        "hit your weekly limit",
        "hit your limit",
        "too many requests",
        "insufficient_quota",
        "overloaded_quota",
        "free usage limit",
    ];
    let t = text.to_lowercase();
    PHRASES.iter().any(|p| t.contains(p))
}

/// Remove terminal escape sequences (colors, cursor moves, OSC titles). Some CLIs color
/// their stderr even when it is a pipe, and the codes would end up in errors and reports.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            // CSI: ESC [ params... final byte in @..~
            Some('[') => {
                chars.next();
                for n in chars.by_ref() {
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            }
            // OSC: ESC ] ... terminated by BEL or ESC \
            Some(']') => {
                chars.next();
                while let Some(n) = chars.next() {
                    if n == '\u{7}' {
                        break;
                    }
                    if n == '\u{1b}' {
                        chars.next();
                        break;
                    }
                }
            }
            // Two-byte escape: drop the next char too.
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

/// Current Unix time in milliseconds (0 if the clock is before the epoch).
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The prompt to send: the task's prompt, plus the handoff summary when the
/// task resumes work another provider started. There is no CLI-level session
/// resume across providers, so the context travels inside the prompt.
pub(crate) fn prompt_with_handoff(task: &Task, resume: Option<&Handoff>) -> String {
    let Some(h) = resume else {
        return task.prompt.clone();
    };
    let mut p = format!(
        "{}\n\n---\nContext from a previous agent that was interrupted before finishing this task:\n{}",
        task.prompt,
        h.summary.trim()
    );
    if !h.files_touched.is_empty() {
        let files: Vec<String> = h
            .files_touched
            .iter()
            .map(|f| f.display().to_string())
            .collect();
        p.push_str(&format!("\nFiles touched so far: {}", files.join(", ")));
    }
    p.push_str("\nContinue from where it stopped; do not redo finished work.");
    p
}

/// What closes the turn when the process died without the CLI saying so.
/// If the turn already ended (`turn_ended`), nothing is duplicated.
pub fn close_on_exit(turn_ended: bool, code: Option<i32>, stderr: &str) -> Vec<Event> {
    if turn_ended {
        return Vec::new();
    }
    let mut out = Vec::new();
    let quota = is_quota(stderr);
    if quota {
        out.push(Event::QuotaExhausted { resets_at: None });
    }
    let ok = code == Some(0) && !quota;
    let tail = last_useful_lines(stderr);
    let error = if ok {
        None
    } else if !tail.is_empty() {
        Some(tail)
    } else {
        Some(match code {
            Some(c) => format!("process exited with code {c}"),
            None => "process exited without a code (signal)".to_string(),
        })
    };
    out.push(Event::TurnEnd {
        ok,
        error,
        duration_ms: None,
        cost_usd: None,
    });
    out
}

/// The last three non-noise stderr lines, joined and truncated.
pub fn last_useful_lines(stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("Reading additional input"))
        .collect();
    let start = lines.len().saturating_sub(3);
    truncate(&lines[start..].join(" | "), 400)
}

/// Truncate to `max` chars (not bytes), appending an ellipsis.
pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max).collect();
    t.push('…');
    t
}

#[cfg(test)]
pub(crate) mod test_support {
    use crate::Adapter;

    pub fn fixture(provider: &str, name: &str) -> String {
        let path = format!(
            "{}/tests/fixtures/{provider}/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    pub fn parse_all(a: &mut dyn Adapter, text: &str) -> Vec<crate::Event> {
        text.lines().flat_map(|l| a.parse(l)).collect()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn strip_ansi_removes_colors_and_osc_but_keeps_text() {
        assert_eq!(
            strip_ansi("\u{1b}[91m\u{1b}[1mError: \u{1b}[0mdatabase is locked"),
            "Error: database is locked"
        );
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}plain"), "plain");
        assert_eq!(strip_ansi("no escapes"), "no escapes");
        assert_eq!(strip_ansi("trailing \u{1b}"), "trailing ");
    }

    use super::*;

    #[test]
    fn quota_vs_other_failures() {
        assert!(is_quota("You've hit your usage limit. Try again at 4pm"));
        assert!(is_quota("429 Too Many Requests"));
        assert!(is_quota("RESOURCE_EXHAUSTED: Quota exceeded"));
        assert!(is_quota("AI_APICallError: Free usage limit reached"));
        assert!(!is_quota("context length exceeded"));
        assert!(!is_quota("model not found"));
    }

    #[test]
    fn close_on_exit_neither_duplicates_nor_loses_quota() {
        let c = close_on_exit(false, Some(1), "Error: You've hit your usage limit");
        assert!(matches!(c[0], Event::QuotaExhausted { .. }));
        assert!(matches!(c[1], Event::TurnEnd { ok: false, .. }));
        assert!(close_on_exit(true, Some(1), "x").is_empty());
        assert!(matches!(
            close_on_exit(false, Some(0), "")[..],
            [Event::TurnEnd { ok: true, .. }]
        ));
        let signal = close_on_exit(false, None, "");
        assert!(
            matches!(&signal[0], Event::TurnEnd { ok: false, error: Some(e), .. } if e.contains("signal"))
        );
    }

    #[test]
    fn quota_detection_on_real_stderr_fixtures() {
        // A real non-quota failure (model not available) must not read as quota.
        assert!(!is_quota(&test_support::fixture(
            "codex",
            "modelo-no-disponible.stderr"
        )));
        // The real OpenCode log line for the main agent (`small=false`) is quota.
        let real = test_support::fixture("opencode", "limite-gratis.stderr");
        let line = real.lines().find(|l| l.contains("small=false")).unwrap();
        assert!(is_quota(line), "{line}");
        // Antigravity's real stderr on an exhausted account.
        assert!(is_quota(&test_support::fixture(
            "antigravity",
            "limite-cuota.stderr"
        )));
    }

    #[test]
    fn handoff_is_appended_to_the_prompt() {
        let task = Task::new("fix the bug", ".");
        assert_eq!(prompt_with_handoff(&task, None), "fix the bug");
        let h = Handoff {
            summary: "  edited parser  ".into(),
            files_touched: vec!["src/a.rs".into(), "src/b.rs".into()],
        };
        let p = prompt_with_handoff(&task, Some(&h));
        assert!(p.starts_with("fix the bug\n\n---\n"), "{p}");
        assert!(p.contains("\nedited parser\n"), "{p}");
        assert!(
            p.contains("Files touched so far: src/a.rs, src/b.rs"),
            "{p}"
        );
        let bare = Handoff {
            summary: "x".into(),
            files_touched: vec![],
        };
        assert!(!prompt_with_handoff(&task, Some(&bare)).contains("Files touched"));
    }

    #[test]
    fn truncate_counts_chars() {
        assert_eq!(truncate("ñandú", 3), "ñan…");
        assert_eq!(truncate("ok", 3), "ok");
    }

    #[test]
    fn every_driven_provider_has_matching_adapter() {
        for p in Provider::ALL {
            if let Some(a) = for_provider(p) {
                assert_eq!(a.provider(), p);
            }
        }
    }
}
