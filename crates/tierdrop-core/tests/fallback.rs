//! Integration tests for fallback supervision using fake agent CLIs.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};
use tierdrop_core::adapters;
use tierdrop_core::budget::{Budget, Ledger, OnExceed};
use tierdrop_core::fallback::{Fallback, Stop};
use tierdrop_core::health::Health;
use tierdrop_core::ladder::{Ladder, LadderState};
use tierdrop_core::watchdog::{Verdict, WatchdogConfig};
use tierdrop_core::{Adapter, Event, Handoff, Probe, Provider, Task};

struct FakeAdapter {
    provider: Provider,
    script: PathBuf,
    saw_turn_end: bool,
}

impl FakeAdapter {
    fn new(provider: Provider, script_name: &str) -> Self {
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fake-clis")
            .join(script_name);
        Self {
            provider,
            script,
            saw_turn_end: false,
        }
    }
}

impl Adapter for FakeAdapter {
    fn provider(&self) -> Provider {
        self.provider
    }

    fn probe(&self) -> Probe {
        Probe {
            installed: true,
            version: Some("fake-1".into()),
        }
    }

    fn command(&self, task: &Task, _resume: Option<&Handoff>) -> Command {
        let mut cmd = Command::new("sh");
        cmd.arg(&self.script).current_dir(&task.cwd);
        cmd
    }

    fn parse(&mut self, line: &str) -> Vec<Event> {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            return Vec::new();
        };
        match v.get("type").and_then(|t| t.as_str()) {
            Some("start") => {
                let session_id = v
                    .get("session")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string();
                vec![Event::Session {
                    session_id,
                    model: None,
                }]
            }
            Some("message") => {
                let text = v
                    .get("text")
                    .and_then(|t| t.as_str())
                    .unwrap_or_default()
                    .to_string();
                vec![Event::Message(text)]
            }
            Some("usage") => vec![Event::Usage {
                input_tokens: v.get("input_tokens").and_then(|n| n.as_u64()).unwrap_or(0),
                output_tokens: v.get("output_tokens").and_then(|n| n.as_u64()).unwrap_or(0),
                cost_usd: v.get("cost_usd").and_then(|c| c.as_f64()),
            }],
            Some("result") => {
                self.saw_turn_end = true;
                let ok = v.get("status").and_then(|s| s.as_str()) == Some("success");
                let error = if ok {
                    None
                } else {
                    v.get("error")
                        .and_then(|e| e.as_str())
                        .map(str::to_string)
                        .or_else(|| Some("fake result failed".to_string()))
                };
                vec![Event::TurnEnd {
                    ok,
                    error,
                    duration_ms: None,
                    cost_usd: None,
                }]
            }
            _ => Vec::new(),
        }
    }

    fn on_exit(&mut self, code: Option<i32>, stderr: &str) -> Vec<Event> {
        adapters::close_on_exit(self.saw_turn_end, code, stderr)
    }
}

#[test]
fn quota_falls_back_to_next_provider() {
    let ladder = Ladder::new(vec![Provider::Opencode, Provider::Codex]).unwrap();
    let mut state = LadderState::default();
    let mut health = Health::default();
    let mut make = |p: Provider| -> Option<Box<dyn Adapter>> {
        match p {
            Provider::Opencode => Some(Box::new(FakeAdapter::new(p, "fake-quota.sh"))),
            Provider::Codex => Some(Box::new(FakeAdapter::new(p, "fake-ok.sh"))),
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

    let mut seen_providers = Vec::new();
    let report = fb
        .run(&Task::new("say hi", "."), &mut |p, _| {
            seen_providers.push(p)
        })
        .unwrap();

    assert_eq!(report.finished_by, Some(Provider::Codex));
    assert_eq!(report.stop, None);
    assert_eq!(report.attempts.len(), 2);
    assert_eq!(report.attempts[0].provider, Provider::Opencode);
    assert!(matches!(report.attempts[0].verdict, Verdict::Quota { .. }));
    assert_eq!(report.attempts[1].provider, Provider::Codex);
    assert_eq!(report.attempts[1].verdict, Verdict::Done);
    assert!(seen_providers.contains(&Provider::Opencode));
    assert!(seen_providers.contains(&Provider::Codex));
}

#[test]
fn hang_kills_process_group_and_falls_back() {
    let ladder = Ladder::new(vec![Provider::Opencode, Provider::Codex]).unwrap();
    let mut state = LadderState::default();
    let mut health = Health::default();
    let mut make = |p: Provider| -> Option<Box<dyn Adapter>> {
        match p {
            Provider::Opencode => Some(Box::new(FakeAdapter::new(p, "fake-hang.sh"))),
            Provider::Codex => Some(Box::new(FakeAdapter::new(p, "fake-ok.sh"))),
            _ => None,
        }
    };

    let mut fb = Fallback {
        ladder: &ladder,
        state: &mut state,
        health: &mut health,
        watchdog: WatchdogConfig {
            hang_after_ms: 1_000,
        },
        budget: None,
        make_adapter: &mut make,
    };

    let start = Instant::now();
    let mut saw_hang_event = false;
    let report = fb
        .run(&Task::new("do work", "."), &mut |p, ev| {
            if p == Provider::Opencode && *ev == Event::Hang {
                saw_hang_event = true;
            }
        })
        .unwrap();
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_secs(5),
        "hang fallback took too long: {elapsed:?}"
    );
    assert!(saw_hang_event);
    assert_eq!(report.finished_by, Some(Provider::Codex));
    assert_eq!(report.stop, None);
    assert_eq!(report.attempts.len(), 2);
    assert_eq!(report.attempts[0].verdict, Verdict::Hung);
    assert_eq!(report.attempts[1].verdict, Verdict::Done);
}

#[test]
fn broken_cli_is_retried_once_marked_broken_and_falls_back() {
    let ladder = Ladder::new(vec![Provider::Opencode, Provider::Codex]).unwrap();
    let mut state = LadderState::default();
    let mut health = Health::default();
    let mut make = |p: Provider| -> Option<Box<dyn Adapter>> {
        match p {
            Provider::Opencode => Some(Box::new(FakeAdapter::new(p, "fake-broken.sh"))),
            Provider::Codex => Some(Box::new(FakeAdapter::new(p, "fake-ok.sh"))),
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

    let report = fb.run(&Task::new("do work", "."), &mut |_, _| {}).unwrap();

    assert_eq!(report.finished_by, Some(Provider::Codex));
    assert_eq!(report.stop, None);
    assert_eq!(report.attempts.len(), 3);
    assert_eq!(report.attempts[0].provider, Provider::Opencode);
    assert!(matches!(report.attempts[0].verdict, Verdict::Failed { .. }));
    assert_eq!(report.attempts[1].provider, Provider::Opencode);
    assert!(matches!(report.attempts[1].verdict, Verdict::Failed { .. }));
    assert_eq!(report.attempts[2].provider, Provider::Codex);
    assert_eq!(report.attempts[2].verdict, Verdict::Done);
}

#[test]
fn budget_stop_blocks_second_run_after_first_exceeds_cap() {
    let ladder = Ladder::new(vec![Provider::Codex]).unwrap();
    let mut state = LadderState::default();
    let mut health = Health::default();
    let budget = Budget {
        daily_usd: 0.001,
        on_exceed: OnExceed::Stop,
    };
    let mut ledger = Ledger::default();
    let mut make = |p: Provider| -> Option<Box<dyn Adapter>> {
        Some(Box::new(FakeAdapter::new(p, "fake-ok.sh")))
    };

    let mut fb = Fallback {
        ladder: &ladder,
        state: &mut state,
        health: &mut health,
        watchdog: WatchdogConfig::default(),
        budget: Some((&budget, &mut ledger)),
        make_adapter: &mut make,
    };

    let first = fb.run(&Task::new("first", "."), &mut |_, _| {}).unwrap();
    assert_eq!(first.finished_by, Some(Provider::Codex));
    assert_eq!(first.stop, None);
    assert_eq!(first.attempts.len(), 1);
    assert!((first.attempts[0].cost_usd - 0.002).abs() < 1e-9);

    let second = fb.run(&Task::new("second", "."), &mut |_, _| {}).unwrap();
    assert_eq!(second.finished_by, None);
    assert!(second.attempts.is_empty());
    assert!(matches!(
        second.stop,
        Some(Stop::Budget { spent_usd, cap_usd })
            if (spent_usd - 0.002).abs() < 1e-9 && (cap_usd - 0.001).abs() < 1e-9
    ));
}

#[test]
fn all_quota_ladder_ends_as_ladder_exhausted() {
    let ladder = Ladder::new(vec![Provider::Opencode, Provider::Codex]).unwrap();
    let mut state = LadderState::default();
    let mut health = Health::default();
    let mut make = |p: Provider| -> Option<Box<dyn Adapter>> {
        Some(Box::new(FakeAdapter::new(p, "fake-quota.sh")))
    };

    let mut fb = Fallback {
        ladder: &ladder,
        state: &mut state,
        health: &mut health,
        watchdog: WatchdogConfig::default(),
        budget: None,
        make_adapter: &mut make,
    };

    let report = fb.run(&Task::new("do work", "."), &mut |_, _| {}).unwrap();

    assert_eq!(report.finished_by, None);
    assert_eq!(report.stop, Some(Stop::LadderExhausted));
    assert_eq!(report.attempts.len(), 2);
    assert!(matches!(report.attempts[0].verdict, Verdict::Quota { .. }));
    assert!(matches!(report.attempts[1].verdict, Verdict::Quota { .. }));
}

#[test]
fn finished_cli_with_orphan_holding_stdout_does_not_wait_for_hang_timeout() {
    let ladder = Ladder::new(vec![Provider::Opencode]).unwrap();
    let mut state = LadderState::default();
    let mut health = Health::default();
    let mut make = |p: Provider| -> Option<Box<dyn Adapter>> {
        Some(Box::new(FakeAdapter::new(p, "fake-orphan.sh")))
    };

    let mut fb = Fallback {
        ladder: &ladder,
        state: &mut state,
        health: &mut health,
        watchdog: WatchdogConfig {
            hang_after_ms: 60_000,
        },
        budget: None,
        make_adapter: &mut make,
    };

    let start = Instant::now();
    let report = fb.run(&Task::new("do work", "."), &mut |_, _| {}).unwrap();
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_secs(5),
        "waited on an orphan's pipe: {elapsed:?}"
    );
    assert_eq!(report.finished_by, Some(Provider::Opencode));
}
