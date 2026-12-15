//! One adapter per agent CLI, plus the helpers they share.
//!
//! Each adapter is tested against *real* recorded output in
//! `tests/fixtures/<provider>/` (crate root), never against invented JSON.

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod opencode;

use crate::{Adapter, Event, Provider};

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
#[allow(dead_code)] // used by the adapter tests; remove once all four are ported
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
