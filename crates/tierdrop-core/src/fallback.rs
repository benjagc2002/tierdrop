//! Walk the provider ladder for one task, handling fallback, health, handoff and budget.

use crate::adapters;
use crate::attempt::run_attempt;
use crate::budget::{Budget, BudgetCheck, Ledger};
use crate::health::Health;
use crate::ladder::{Ladder, LadderState};
use crate::watchdog::{Verdict, WatchdogConfig};
use crate::worktree;
use crate::{Adapter, Event, Handoff, Provider, Task};
use std::io;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// Summary of one provider attempt recorded during a fallback run.
#[derive(Debug, Clone, PartialEq)]
pub struct AttemptRecord {
    pub provider: Provider,
    pub verdict: Verdict,
    pub cost_usd: f64,
    pub started_ms: u64,
    pub duration_ms: u64,
    pub first_output_ms: Option<u64>,
    pub max_silence_ms: u64,
    pub tool_calls: u32,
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

/// Mutable provider and budget state shared across tasks running in parallel.
#[derive(Debug, Default)]
pub struct Shared {
    pub state: LadderState,
    pub health: Health,
    pub ledger: Option<Ledger>,
}

/// Runner that walks a [`Ladder`] for a single [`Task`].
pub struct Fallback<'a> {
    pub ladder: &'a Ladder,
    pub shared: &'a Mutex<Shared>,
    pub watchdog: WatchdogConfig,
    pub budget: Option<Budget>,
    pub make_adapter: &'a (dyn Fn(Provider) -> Option<Box<dyn Adapter>> + Sync),
}

impl Fallback<'_> {
    pub fn run(
        &self,
        task: &Task,
        on_event: &mut dyn FnMut(Provider, &Event),
    ) -> io::Result<RunReport> {
        let max_attempts = self.ladder.rungs().len().saturating_mul(2);
        let mut attempts = Vec::new();
        let mut handoff: Option<Handoff> = None;

        while attempts.len() < max_attempts {
            let provider = {
                let mut shared = lock_shared(self.shared);
                let now = adapters::now_ms();
                if let Some(budget) = self.budget.as_ref() {
                    let ledger = shared.ledger.get_or_insert_with(Ledger::default);
                    if let BudgetCheck::Stop { spent_usd, cap_usd } = budget.check(ledger, now) {
                        return Ok(RunReport {
                            attempts,
                            finished_by: None,
                            stop: Some(Stop::Budget { spent_usd, cap_usd }),
                        });
                    }
                }

                match self.ladder.pick(&shared.state, now) {
                    Some(p) => p,
                    None => {
                        return Ok(RunReport {
                            attempts,
                            finished_by: None,
                            stop: Some(Stop::LadderExhausted),
                        });
                    }
                }
            };

            let Some(mut adapter) = (self.make_adapter)(provider) else {
                lock_shared(self.shared).state.mark_broken(provider);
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
                started_ms: outcome.started_ms,
                duration_ms: outcome.duration_ms,
                first_output_ms: outcome.first_output_ms,
                max_silence_ms: outcome.max_silence_ms,
                tool_calls: outcome.tool_calls,
            });

            handoff = build_handoff(handoff, &outcome.events, &task.cwd);

            let terminal = {
                let mut shared = lock_shared(self.shared);
                if let Some(ledger) = shared.ledger.as_mut() {
                    ledger.charge(outcome.cost_usd, adapters::now_ms());
                } else if self.budget.is_some() {
                    let mut ledger = Ledger::default();
                    ledger.charge(outcome.cost_usd, adapters::now_ms());
                    shared.ledger = Some(ledger);
                }

                match &outcome.verdict {
                    Verdict::Done => {
                        shared.health.record(provider, &outcome.verdict);
                        Some(Some(provider))
                    }
                    Verdict::Quota { resets_at } => {
                        shared.state.mark_exhausted(provider, *resets_at);
                        None
                    }
                    Verdict::Hung => {
                        shared.state.mark_exhausted(provider, None);
                        None
                    }
                    Verdict::Failed { duration_ms, .. } => {
                        if shared.health.record(provider, &outcome.verdict) {
                            shared.state.mark_broken(provider);
                        }
                        if *duration_ms >= shared.health.fast_fail_ms() {
                            Some(None)
                        } else {
                            None
                        }
                    }
                }
            };

            if let Some(finished_by) = terminal {
                return Ok(RunReport {
                    attempts,
                    finished_by,
                    stop: None,
                });
            }
        }

        Ok(RunReport {
            attempts,
            finished_by: None,
            stop: Some(Stop::LadderExhausted),
        })
    }
}

fn lock_shared(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|err| err.into_inner())
}

fn build_handoff(prev: Option<Handoff>, events: &[Event], cwd: &Path) -> Option<Handoff> {
    let summary = last_message(events)
        .filter(|s| !s.is_empty())
        .or_else(|| prev.map(|h| h.summary))
        .unwrap_or_default();
    let files_touched = worktree::changed_files(cwd).unwrap_or_default();

    if summary.is_empty() && files_touched.is_empty() {
        None
    } else {
        Some(Handoff {
            summary,
            files_touched,
        })
    }
}

fn last_message(events: &[Event]) -> Option<String> {
    events.iter().rev().find_map(|ev| match ev {
        Event::Message(text) => Some(text.clone()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::OnExceed;
    use crate::Probe;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tempfile::TempDir;

    struct StubAdapter {
        provider: Provider,
        events: Vec<Event>,
        script: String,
        on_handoff: Option<Arc<Mutex<Vec<Option<Handoff>>>>>,
    }

    impl StubAdapter {
        fn new(provider: Provider, events: Vec<Event>) -> Self {
            Self {
                provider,
                events,
                script: "echo trigger".to_string(),
                on_handoff: None,
            }
        }
    }

    impl Adapter for StubAdapter {
        fn provider(&self) -> Provider {
            self.provider
        }
        fn probe(&self) -> Probe {
            Probe::default()
        }
        fn command(&self, task: &Task, resume: Option<&Handoff>) -> Command {
            if let Some(log) = &self.on_handoff {
                log.lock().unwrap().push(resume.cloned());
            }
            let mut cmd = Command::new("sh");
            cmd.args(["-c", &self.script]).current_dir(&task.cwd);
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
        let dir = TempDir::new().unwrap();
        let ladder = Ladder::new(vec![Provider::Opencode, Provider::Codex]).unwrap();
        let shared = Mutex::new(Shared {
            health: Health::new(1_000, 2),
            ..Shared::default()
        });
        let make = |p: Provider| -> Option<Box<dyn Adapter>> {
            Some(Box::new(StubAdapter::new(
                p,
                vec![Event::TurnEnd {
                    ok: false,
                    error: Some("tests failed".into()),
                    duration_ms: Some(5_000),
                    cost_usd: None,
                }],
            )))
        };
        let fb = Fallback {
            ladder: &ladder,
            shared: &shared,
            watchdog: WatchdogConfig::default(),
            budget: None,
            make_adapter: &make,
        };
        let report = fb
            .run(&Task::new("fix", dir.path()), &mut |_, _| {})
            .unwrap();
        assert_eq!(report.attempts.len(), 1);
        assert_eq!(report.finished_by, None);
        assert_eq!(report.stop, None);
    }

    #[test]
    fn missing_adapter_marks_provider_broken_and_handoff_carries_last_message() {
        let dir = TempDir::new().unwrap();
        let ladder =
            Ladder::new(vec![Provider::Gemini, Provider::Opencode, Provider::Codex]).unwrap();
        let shared = Mutex::new(Shared::default());
        let handoffs = Arc::new(Mutex::new(Vec::new()));
        let handoffs_ref = handoffs.clone();
        let make = move |p: Provider| -> Option<Box<dyn Adapter>> {
            match p {
                Provider::Gemini => None,
                Provider::Opencode => Some(Box::new(StubAdapter {
                    provider: p,
                    events: vec![
                        Event::Message("first".into()),
                        Event::Message("partial progress".into()),
                        Event::QuotaExhausted { resets_at: None },
                    ],
                    script: "echo trigger".into(),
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
                    script: "echo trigger".into(),
                    on_handoff: Some(handoffs_ref.clone()),
                })),
                _ => None,
            }
        };
        let fb = Fallback {
            ladder: &ladder,
            shared: &shared,
            watchdog: WatchdogConfig::default(),
            budget: None,
            make_adapter: &make,
        };
        let report = fb
            .run(&Task::new("fix", dir.path()), &mut |_, _| {})
            .unwrap();
        assert_eq!(report.finished_by, Some(Provider::Codex));
        assert!(!shared
            .lock()
            .unwrap()
            .state
            .is_available(Provider::Gemini, adapters::now_ms()));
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
    fn handoff_includes_changed_files_from_git_repo_even_without_message() {
        let dir = TempDir::new().unwrap();
        let status = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .arg("init")
            .output()
            .unwrap();
        assert!(status.status.success());

        let ladder = Ladder::new(vec![Provider::Opencode, Provider::Codex]).unwrap();
        let shared = Mutex::new(Shared::default());
        let handoffs = Arc::new(Mutex::new(Vec::new()));
        let handoffs_ref = handoffs.clone();

        let make = move |p: Provider| -> Option<Box<dyn Adapter>> {
            match p {
                Provider::Opencode => Some(Box::new(StubAdapter {
                    provider: p,
                    events: vec![Event::QuotaExhausted { resets_at: None }],
                    script: "echo hi > touched.txt; echo trigger".into(),
                    on_handoff: Some(handoffs_ref.clone()),
                })),
                Provider::Codex => Some(Box::new(StubAdapter {
                    provider: p,
                    events: vec![Event::TurnEnd {
                        ok: true,
                        error: None,
                        duration_ms: Some(10),
                        cost_usd: None,
                    }],
                    script: "echo trigger".into(),
                    on_handoff: Some(handoffs_ref.clone()),
                })),
                _ => None,
            }
        };

        let fb = Fallback {
            ladder: &ladder,
            shared: &shared,
            watchdog: WatchdogConfig::default(),
            budget: None,
            make_adapter: &make,
        };
        let report = fb
            .run(&Task::new("edit", dir.path()), &mut |_, _| {})
            .unwrap();
        assert_eq!(report.finished_by, Some(Provider::Codex));
        let seen = handoffs.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], None);
        assert_eq!(
            seen[1],
            Some(Handoff {
                summary: String::new(),
                files_touched: vec![PathBuf::from("touched.txt")],
            })
        );
    }

    #[test]
    fn budget_warn_allows_run_to_continue_and_initializes_missing_ledger() {
        let dir = TempDir::new().unwrap();
        let ladder = Ladder::new(vec![Provider::Codex]).unwrap();
        let shared = Mutex::new(Shared::default());
        let budget = Budget {
            daily_usd: 0.001,
            on_exceed: OnExceed::Warn,
        };
        let make = |p: Provider| -> Option<Box<dyn Adapter>> {
            Some(Box::new(StubAdapter::new(
                p,
                vec![Event::TurnEnd {
                    ok: true,
                    error: None,
                    duration_ms: Some(10),
                    cost_usd: Some(0.01),
                }],
            )))
        };
        let fb = Fallback {
            ladder: &ladder,
            shared: &shared,
            watchdog: WatchdogConfig::default(),
            budget: Some(budget),
            make_adapter: &make,
        };

        // First run starts with shared.ledger == None, initializes it, and charges 0.01.
        let first = fb
            .run(&Task::new("fix", dir.path()), &mut |_, _| {})
            .unwrap();
        assert_eq!(first.finished_by, Some(Provider::Codex));
        assert_eq!(first.stop, None);
        let spent = shared
            .lock()
            .unwrap()
            .ledger
            .as_ref()
            .expect("ledger initialized")
            .spent_today(adapters::now_ms());
        assert!((spent - 0.01).abs() < 1e-9);

        // Second run exceeds daily_usd, but OnExceed::Warn allows it to continue.
        let second = fb
            .run(&Task::new("fix 2", dir.path()), &mut |_, _| {})
            .unwrap();
        assert_eq!(second.finished_by, Some(Provider::Codex));
        assert_eq!(second.stop, None);
    }

    #[test]
    fn hard_cap_stops_repeated_distinct_fast_failures() {
        let dir = TempDir::new().unwrap();
        let ladder = Ladder::new(vec![Provider::Opencode]).unwrap();
        let shared = Mutex::new(Shared::default());
        let attempt_num = AtomicUsize::new(0);
        let make = move |p: Provider| -> Option<Box<dyn Adapter>> {
            let n = attempt_num.fetch_add(1, Ordering::Relaxed) + 1;
            let err = match n {
                1 => "alpha failure",
                2 => "beta failure",
                _ => "gamma failure",
            };
            Some(Box::new(StubAdapter::new(
                p,
                vec![Event::TurnEnd {
                    ok: false,
                    error: Some(err.into()),
                    duration_ms: Some(10),
                    cost_usd: None,
                }],
            )))
        };
        let fb = Fallback {
            ladder: &ladder,
            shared: &shared,
            watchdog: WatchdogConfig::default(),
            budget: None,
            make_adapter: &make,
        };
        let report = fb
            .run(&Task::new("fix", dir.path()), &mut |_, _| {})
            .unwrap();
        assert_eq!(report.attempts.len(), 2);
        assert_eq!(report.finished_by, None);
        assert_eq!(report.stop, Some(Stop::LadderExhausted));
    }
}
