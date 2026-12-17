//! Silence watchdog and event-to-verdict translation for a single attempt.

use crate::adapters::is_quota;
use crate::Event;

/// Configuration for detecting a hung agent process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchdogConfig {
    pub hang_after_ms: u64,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            hang_after_ms: 600_000,
        }
    }
}

/// Terminal outcome of one provider attempt.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Done,
    Failed {
        error: Option<String>,
        duration_ms: u64,
    },
    Quota {
        resets_at: Option<u64>,
    },
    Hung,
}

/// Pure state machine tracking attempt start time and silence duration.
#[derive(Debug, Clone)]
pub struct Watchdog {
    cfg: WatchdogConfig,
    started_ms: u64,
    last_event_ms: u64,
}

impl Watchdog {
    pub fn new(cfg: WatchdogConfig, now_ms: u64) -> Self {
        Self {
            cfg,
            started_ms: now_ms,
            last_event_ms: now_ms,
        }
    }

    /// Any event resets the silence timer. Returns a terminal verdict when the event is one:
    /// `QuotaExhausted{r}` -> `Quota{r}`; `TurnEnd{ok:true}` -> `Done`;
    /// `TurnEnd{ok:false, error}` -> `Quota{None}` if `error.is_some_and(is_quota)` else
    /// `Failed{error, duration_ms: event duration_ms or now - started}`;
    /// `Hang` -> `Hung`; everything else -> `None`.
    pub fn observe(&mut self, ev: &Event, now_ms: u64) -> Option<Verdict> {
        self.last_event_ms = now_ms;
        match ev {
            Event::QuotaExhausted { resets_at } => Some(Verdict::Quota {
                resets_at: *resets_at,
            }),
            Event::TurnEnd { ok: true, .. } => Some(Verdict::Done),
            Event::TurnEnd {
                ok: false,
                error,
                duration_ms,
                ..
            } => {
                if error.as_deref().is_some_and(is_quota) {
                    Some(Verdict::Quota { resets_at: None })
                } else {
                    Some(Verdict::Failed {
                        error: error.clone(),
                        duration_ms: duration_ms
                            .unwrap_or_else(|| now_ms.saturating_sub(self.started_ms)),
                    })
                }
            }
            Event::Hang => Some(Verdict::Hung),
            Event::Session { .. }
            | Event::TextDelta(_)
            | Event::Message(_)
            | Event::ToolStart { .. }
            | Event::ToolEnd { .. }
            | Event::Usage { .. } => None,
        }
    }

    /// `Some(Hung)` once `now - last_event >= hang_after_ms`.
    pub fn tick(&self, now_ms: u64) -> Option<Verdict> {
        if now_ms.saturating_sub(self.last_event_ms) >= self.cfg.hang_after_ms {
            Some(Verdict::Hung)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_hang_timeout_is_ten_minutes() {
        assert_eq!(WatchdogConfig::default().hang_after_ms, 600_000);
    }

    #[test]
    fn observes_terminal_events() {
        let cfg = WatchdogConfig {
            hang_after_ms: 5_000,
        };
        let mut w = Watchdog::new(cfg, 1_000);

        assert_eq!(
            w.observe(
                &Event::QuotaExhausted {
                    resets_at: Some(9_000)
                },
                1_500
            ),
            Some(Verdict::Quota {
                resets_at: Some(9_000)
            })
        );
        assert_eq!(
            w.observe(
                &Event::TurnEnd {
                    ok: true,
                    error: None,
                    duration_ms: Some(400),
                    cost_usd: None,
                },
                2_000
            ),
            Some(Verdict::Done)
        );
        assert_eq!(w.observe(&Event::Hang, 2_100), Some(Verdict::Hung));
    }

    #[test]
    fn failed_turn_end_detects_quota_and_computes_duration() {
        let mut w = Watchdog::new(WatchdogConfig::default(), 1_000);

        // Quota text inside a failed TurnEnd maps to Quota { resets_at: None }.
        let quota_end = Event::TurnEnd {
            ok: false,
            error: Some("429 Too Many Requests".into()),
            duration_ms: Some(250),
            cost_usd: None,
        };
        assert_eq!(
            w.observe(&quota_end, 1_300),
            Some(Verdict::Quota { resets_at: None })
        );

        // Explicit duration_ms on the event is preferred over now - started.
        let with_duration = Event::TurnEnd {
            ok: false,
            error: Some("syntax error".into()),
            duration_ms: Some(42),
            cost_usd: None,
        };
        assert_eq!(
            w.observe(&with_duration, 5_000),
            Some(Verdict::Failed {
                error: Some("syntax error".into()),
                duration_ms: 42,
            })
        );

        // Missing duration_ms falls back to now - started.
        let without_duration = Event::TurnEnd {
            ok: false,
            error: None,
            duration_ms: None,
            cost_usd: None,
        };
        assert_eq!(
            w.observe(&without_duration, 3_500),
            Some(Verdict::Failed {
                error: None,
                duration_ms: 2_500,
            })
        );
    }

    #[test]
    fn non_terminal_events_reset_silence_timer() {
        let mut w = Watchdog::new(
            WatchdogConfig {
                hang_after_ms: 1_000,
            },
            10_000,
        );

        assert_eq!(w.tick(10_999), None);
        assert_eq!(w.tick(11_000), Some(Verdict::Hung));

        // Observing a non-terminal event resets the silence timer.
        assert_eq!(w.observe(&Event::TextDelta("hi".into()), 10_800), None);
        assert_eq!(w.tick(11_799), None);
        assert_eq!(w.tick(11_800), Some(Verdict::Hung));

        // Other non-terminal events also return None and reset the timer.
        assert_eq!(
            w.observe(
                &Event::Session {
                    session_id: "s".into(),
                    model: None
                },
                12_000
            ),
            None
        );
        assert_eq!(w.observe(&Event::Message("ok".into()), 12_100), None);
        assert_eq!(
            w.observe(
                &Event::ToolStart {
                    id: "1".into(),
                    name: "sh".into(),
                    detail: None
                },
                12_200
            ),
            None
        );
        assert_eq!(
            w.observe(
                &Event::ToolEnd {
                    id: "1".into(),
                    ok: true,
                    output: None
                },
                12_300
            ),
            None
        );
        assert_eq!(
            w.observe(
                &Event::Usage {
                    input_tokens: 1,
                    output_tokens: 2,
                    cost_usd: None
                },
                12_400
            ),
            None
        );
        assert_eq!(w.tick(13_399), None);
        assert_eq!(w.tick(13_400), Some(Verdict::Hung));
    }
}
