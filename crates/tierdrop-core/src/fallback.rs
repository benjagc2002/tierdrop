//! Walk the provider ladder for one task, handling fallback, health, handoff and budget.

use crate::adapters;
use crate::attempt::run_attempt;
use crate::budget::{Budget, BudgetCheck, Ledger};
use crate::health::Health;
use crate::ladder::{Ladder, LadderState};
use crate::watchdog::{Verdict, WatchdogConfig};
use crate::{Adapter, Event, Handoff, Provider, Task};
use std::io;

/// Summary of one provider attempt recorded during a fallback run.
#[derive(Debug, Clone, PartialEq)]
pub struct AttemptRecord {
    pub provider: Provider,
    pub verdict: Verdict,
    pub cost_usd: f64,
}

/// Reason a fallback run stopped before completing the task.
#[derive(Debug, Clone, PartialEq)]
pub enum Stop {
    LadderExhausted,
    Budget { spent_usd: f64, cap_usd: f64 },
}

/// Complete report for running one task through the ladder.
#[derive(Debug, Clone, PartialEq)]
pub struct RunReport {
    pub attempts: Vec<AttemptRecord>,
    pub finished_by: Option<Provider>,
    pub stop: Option<Stop>,
}

/// Runner that walks a [`Ladder`] for a single [`Task`].
pub struct Fallback<'a> {
    pub ladder: &'a Ladder,
    pub state: &'a mut LadderState,
    pub health: &'a mut Health,
    pub watchdog: WatchdogConfig,
    pub budget: Option<(&'a Budget, &'a mut Ledger)>,
    pub make_adapter: &'a mut dyn FnMut(Provider) -> Option<Box<dyn Adapter>>,
}

impl Fallback<'_> {
    pub fn run(
        &mut self,
        task: &Task,
        on_event: &mut dyn FnMut(Provider, &Event),
    ) -> io::Result<RunReport> {
        let max_attempts = self.ladder.rungs().len().saturating_mul(2);
        let mut attempts = Vec::new();
        let mut handoff: Option<Handoff> = None;

        while attempts.len() < max_attempts {
            let now = adapters::now_ms();
            if let Some((budget, ledger)) = self.budget.as_ref() {
                if let BudgetCheck::Stop { spent_usd, cap_usd } = budget.check(ledger, now) {
                    return Ok(RunReport {
                        attempts,
                        finished_by: None,
                        stop: Some(Stop::Budget { spent_usd, cap_usd }),
                    });
                }
            }

            let Some(provider) = self.ladder.pick(self.state, now) else {
                return Ok(RunReport {
                    attempts,
                    finished_by: None,
                    stop: Some(Stop::LadderExhausted),
                });
            };

            let Some(mut adapter) = (self.make_adapter)(provider) else {
                self.state.mark_broken(provider);
                continue;
            };

            let cmd = adapter.command(task, handoff.as_ref());
            let outcome = run_attempt(adapter.as_mut(), cmd, &self.watchdog, &mut |ev| {
                on_event(provider, ev)
            })?;

            attempts.push(AttemptRecord {
                provider,
                verdict: outcome.verdict.clone(),
                cost_usd: outcome.cost_usd,
            });
            if let Some((_, ledger)) = self.budget.as_mut() {
                ledger.charge(outcome.cost_usd, adapters::now_ms());
            }

            if let Some(h) = last_message_handoff(&outcome.events) {
                handoff = Some(h);
            }

            match &outcome.verdict {
                Verdict::Done => {
                    self.health.record(provider, &outcome.verdict);
                    return Ok(RunReport {
                        attempts,
                        finished_by: Some(provider),
                        stop: None,
                    });
                }
                Verdict::Quota { resets_at } => {
                    self.state.mark_exhausted(provider, *resets_at);
                }
                Verdict::Hung => {
                    self.state.mark_exhausted(provider, None);
                }
                Verdict::Failed { duration_ms, .. } => {
                    if self.health.record(provider, &outcome.verdict) {
                        self.state.mark_broken(provider);
                    }
                    if *duration_ms >= self.health.fast_fail_ms() {
                        return Ok(RunReport {
                            attempts,
                            finished_by: None,
                            stop: None,
                        });
                    }
                }
            }
        }

        Ok(RunReport {
            attempts,
            finished_by: None,
            stop: Some(Stop::LadderExhausted),
        })
    }
}

fn last_message_handoff(events: &[Event]) -> Option<Handoff> {
    events.iter().rev().find_map(|ev| match ev {
        Event::Message(text) => Some(Handoff {
            summary: text.clone(),
            files_touched: Vec::new(),
        }),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::OnExceed;
    use crate::Probe;
    use std::process::Command;

    struct StubAdapter {
        provider: Provider,
        events: Vec<Event>,
        on_handoff: Option<std::sync::Arc<std::sync::Mutex<Vec<Option<Handoff>>>>>,
    }

    impl Adapter for StubAdapter {
        fn provider(&self) -> Provider {
            self.provider
        }
        fn probe(&self) -> Probe {
            Probe::default()
        }
        fn command(&self, _task: &Task, resume: Option<&Handoff>) -> Command {
            if let Some(log) = &self.on_handoff {
                log.lock().unwrap().push(resume.cloned());
            }
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "echo trigger"]);
            cmd
        }
        fn parse(&mut self, _line: &str) -> Vec<Event> {
            std::mem::take(&mut self.events)
        }
        fn on_exit(&mut self, _code: Option<i32>, _stderr: &str) -> Vec<Event> {
            Vec::new()
        }
    }

    #[test]
    fn slow_failure_returns_without_finished_by_or_stop() {
        let ladder = Ladder::new(vec![Provider::Opencode, Provider::Codex]).unwrap();
        let mut state = LadderState::default();
        let mut health = Health::new(1_000, 2);
        let mut make = |p: Provider| -> Option<Box<dyn Adapter>> {
            Some(Box::new(StubAdapter {
                provider: p,
                events: vec![Event::TurnEnd {
                    ok: false,
                    error: Some("tests failed".into()),
                    duration_ms: Some(5_000),
                    cost_usd: None,
                }],
                on_handoff: None,
            }))
        };
        let mut fb = Fallback {
            ladder: &ladder,
            state: &mut state,
            health: &mut health,
            watchdog: WatchdogConfig::default(),
            budget: None,
            make_adapter: &mut make,
        };
        let report = fb.run(&Task::new("fix", "."), &mut |_, _| {}).unwrap();
        assert_eq!(report.attempts.len(), 1);
        assert_eq!(report.finished_by, None);
        assert_eq!(report.stop, None);
    }

    #[test]
    fn missing_adapter_marks_provider_broken_and_handoff_carries_last_message() {
        let ladder =
            Ladder::new(vec![Provider::Gemini, Provider::Opencode, Provider::Codex]).unwrap();
        let mut state = LadderState::default();
        let mut health = Health::default();
        let handoffs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let handoffs_ref = handoffs.clone();
        let mut make = move |p: Provider| -> Option<Box<dyn Adapter>> {
            match p {
                Provider::Gemini => None,
                Provider::Opencode => Some(Box::new(StubAdapter {
                    provider: p,
                    events: vec![
                        Event::Message("first".into()),
                        Event::Message("partial progress".into()),
                        Event::QuotaExhausted { resets_at: None },
                    ],
                    on_handoff: Some(handoffs_ref.clone()),
                })),
                Provider::Codex => Some(Box::new(StubAdapter {
                    provider: p,
                    events: vec![Event::TurnEnd {
                        ok: true,
                        error: None,
                        duration_ms: Some(50),
                        cost_usd: None,
                    }],
                    on_handoff: Some(handoffs_ref.clone()),
                })),
                _ => None,
            }
        };
        let mut fb = Fallback {
            ladder: &ladder,
            state: &mut state,
            health: &mut health,
            watchdog: WatchdogConfig::default(),
            budget: None,
            make_adapter: &mut make,
        };
        let report = fb.run(&Task::new("fix", "."), &mut |_, _| {}).unwrap();
        assert_eq!(report.finished_by, Some(Provider::Codex));
        assert!(!state.is_available(Provider::Gemini, adapters::now_ms()));
        let seen = handoffs.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], None);
        assert_eq!(
            seen[1],
            Some(Handoff {
                summary: "partial progress".into(),
                files_touched: Vec::new(),
            })
        );
    }

    #[test]
    fn budget_warn_allows_run_to_continue() {
        let ladder = Ladder::new(vec![Provider::Codex]).unwrap();
        let mut state = LadderState::default();
        let mut health = Health::default();
        let budget = Budget {
            daily_usd: 0.001,
            on_exceed: OnExceed::Warn,
        };
        let mut ledger = Ledger::default();
        ledger.charge(1.0, adapters::now_ms());
        let mut make = |p: Provider| -> Option<Box<dyn Adapter>> {
            Some(Box::new(StubAdapter {
                provider: p,
                events: vec![Event::TurnEnd {
                    ok: true,
                    error: None,
                    duration_ms: Some(10),
                    cost_usd: Some(0.01),
                }],
                on_handoff: None,
            }))
        };
        let mut fb = Fallback {
            ladder: &ladder,
            state: &mut state,
            health: &mut health,
            watchdog: WatchdogConfig::default(),
            budget: Some((&budget, &mut ledger)),
            make_adapter: &mut make,
        };
        let report = fb.run(&Task::new("fix", "."), &mut |_, _| {}).unwrap();
        assert_eq!(report.finished_by, Some(Provider::Codex));
        assert_eq!(report.stop, None);
    }

    #[test]
    fn hard_cap_stops_repeated_distinct_fast_failures() {
        let ladder = Ladder::new(vec![Provider::Opencode]).unwrap();
        let mut state = LadderState::default();
        let mut health = Health::default();
        let mut attempt_num = 0usize;
        let mut make = move |p: Provider| -> Option<Box<dyn Adapter>> {
            attempt_num += 1;
            let err = match attempt_num {
                1 => "alpha failure",
                2 => "beta failure",
                _ => "gamma failure",
            };
            Some(Box::new(StubAdapter {
                provider: p,
                events: vec![Event::TurnEnd {
                    ok: false,
                    error: Some(err.into()),
                    duration_ms: Some(10),
                    cost_usd: None,
                }],
                on_handoff: None,
            }))
        };
        let mut fb = Fallback {
            ladder: &ladder,
            state: &mut state,
            health: &mut health,
            watchdog: WatchdogConfig::default(),
            budget: None,
            make_adapter: &mut make,
        };
        let report = fb.run(&Task::new("fix", "."), &mut |_, _| {}).unwrap();
        assert_eq!(report.attempts.len(), 2);
        assert_eq!(report.finished_by, None);
        assert_eq!(report.stop, Some(Stop::LadderExhausted));
    }
}
