//! Broken-CLI detection based on repeated fast failures with matching error signatures.

use crate::watchdog::Verdict;
use crate::Provider;
use std::collections::HashMap;

/// Tracks consecutive fast failures per provider to detect broken CLIs.
#[derive(Debug, Clone)]
pub struct Health {
    fast_fail_ms: u64,
    threshold: u32,
    streaks: HashMap<Provider, (String, u32)>,
}

impl Default for Health {
    fn default() -> Self {
        Self::new(15_000, 2)
    }
}

impl Health {
    pub fn new(fast_fail_ms: u64, threshold: u32) -> Self {
        Self {
            fast_fail_ms,
            threshold,
            streaks: HashMap::new(),
        }
    }

    pub fn fast_fail_ms(&self) -> u64 {
        self.fast_fail_ms
    }

    /// `Failed` with `duration_ms < fast_fail_ms` counts toward broken when its signature equals
    /// the previous one for that provider (signature = first non-empty line of the error,
    /// lowercased, ASCII digits removed; `None` error -> `"<no error>"`). A different signature
    /// restarts the count at 1. `Done` or a slow failure resets the provider. `Quota`/`Hung`: no-op.
    /// Returns `true` exactly when this call makes the count reach `threshold`.
    pub fn record(&mut self, p: Provider, v: &Verdict) -> bool {
        match v {
            Verdict::Quota { .. } | Verdict::Hung => false,
            Verdict::Done => {
                self.streaks.remove(&p);
                false
            }
            Verdict::Failed { error, duration_ms } => {
                if *duration_ms >= self.fast_fail_ms {
                    self.streaks.remove(&p);
                    return false;
                }
                let sig = normalize_signature(error.as_deref());
                let count = match self.streaks.get(&p) {
                    Some((prev_sig, prev_count)) if *prev_sig == sig => {
                        prev_count.saturating_add(1)
                    }
                    _ => 1,
                };
                self.streaks.insert(p, (sig, count));
                count == self.threshold
            }
        }
    }
}

fn normalize_signature(error: Option<&str>) -> String {
    let first_line =
        error.and_then(|text| text.lines().map(str::trim).find(|line| !line.is_empty()));
    match first_line {
        Some(line) => line
            .to_lowercase()
            .chars()
            .filter(|c| !c.is_ascii_digit())
            .collect(),
        None => "<no error>".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fast_fail(msg: Option<&str>) -> Verdict {
        Verdict::Failed {
            error: msg.map(str::to_string),
            duration_ms: 100,
        }
    }

    #[test]
    fn default_uses_15s_and_threshold_2() {
        let mut h = Health::default();
        assert_eq!(h.fast_fail_ms(), 15_000);
        assert!(!h.record(Provider::Claude, &fast_fail(Some("bad flag"))));
        assert!(h.record(Provider::Claude, &fast_fail(Some("bad flag"))));
        // Third identical call exceeds threshold; only the call reaching threshold returns true.
        assert!(!h.record(Provider::Claude, &fast_fail(Some("bad flag"))));
    }

    #[test]
    fn signature_normalizes_first_non_empty_line_case_and_digits() {
        let mut h = Health::default();
        assert!(!h.record(
            Provider::Codex,
            &fast_fail(Some("\n  \nError 123: Unexpected flag '--x'\nline 2"))
        ));
        assert!(h.record(
            Provider::Codex,
            &fast_fail(Some("ERROR 999: unexpected flag '--x'\ndifferent tail"))
        ));
    }

    #[test]
    fn none_and_blank_errors_share_no_error_signature() {
        let mut h = Health::default();
        assert!(!h.record(Provider::Opencode, &fast_fail(None)));
        assert!(h.record(Provider::Opencode, &fast_fail(Some("  \n\t "))));
    }

    #[test]
    fn different_signature_restarts_count() {
        let mut h = Health::default();
        assert!(!h.record(Provider::Claude, &fast_fail(Some("err a"))));
        assert!(!h.record(Provider::Claude, &fast_fail(Some("err b"))));
        assert!(h.record(Provider::Claude, &fast_fail(Some("err b"))));
    }

    #[test]
    fn done_and_slow_failure_reset_streak() {
        let mut h = Health::new(1_000, 2);

        assert!(!h.record(Provider::Claude, &fast_fail(Some("err"))));
        assert!(!h.record(Provider::Claude, &Verdict::Done));
        assert!(!h.record(Provider::Claude, &fast_fail(Some("err"))));
        assert!(h.record(Provider::Claude, &fast_fail(Some("err"))));

        // Slow failure (at exact boundary fast_fail_ms) resets streak.
        assert!(!h.record(
            Provider::Codex,
            &Verdict::Failed {
                error: Some("err".into()),
                duration_ms: 999,
            }
        ));
        assert!(!h.record(
            Provider::Codex,
            &Verdict::Failed {
                error: Some("err".into()),
                duration_ms: 1_000,
            }
        ));
        assert!(!h.record(
            Provider::Codex,
            &Verdict::Failed {
                error: Some("err".into()),
                duration_ms: 500,
            }
        ));
    }

    #[test]
    fn quota_and_hung_are_no_ops() {
        let mut h = Health::default();
        assert!(!h.record(Provider::Antigravity, &fast_fail(Some("err"))));
        assert!(!h.record(Provider::Antigravity, &Verdict::Quota { resets_at: None }));
        assert!(!h.record(Provider::Antigravity, &Verdict::Hung));
        // Streak was preserved across Quota and Hung.
        assert!(h.record(Provider::Antigravity, &fast_fail(Some("err"))));
    }

    #[test]
    fn providers_are_tracked_independently() {
        let mut h = Health::default();
        assert!(!h.record(Provider::Claude, &fast_fail(Some("err"))));
        assert!(!h.record(Provider::Codex, &fast_fail(Some("err"))));
        assert!(h.record(Provider::Claude, &fast_fail(Some("err"))));
        assert!(h.record(Provider::Codex, &fast_fail(Some("err"))));
    }
}
