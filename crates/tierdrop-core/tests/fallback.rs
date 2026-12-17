//! Integration tests for fallback supervision using fake agent CLIs.

mod common;

use common::FakeAdapter;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tierdrop_core::budget::{Budget, Ledger, OnExceed};
use tierdrop_core::fallback::{Fallback, Shared, Stop};
use tierdrop_core::ladder::Ladder;
use tierdrop_core::watchdog::{Verdict, WatchdogConfig};
use tierdrop_core::{Adapter, Event, Provider, Task};

#[test]
fn quota_falls_back_to_next_provider() {
    let ladder = Ladder::new(vec![Provider::Opencode, Provider::Codex]).unwrap();
    let shared = Mutex::new(Shared::default());
    let make = |p: Provider| -> Option<Box<dyn Adapter>> {
        match p {
            Provider::Opencode => Some(Box::new(FakeAdapter::new(p, "fake-quota.sh"))),
            Provider::Codex => Some(Box::new(FakeAdapter::new(p, "fake-ok.sh"))),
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
    let shared = Mutex::new(Shared::default());
    let make = |p: Provider| -> Option<Box<dyn Adapter>> {
        match p {
            Provider::Opencode => Some(Box::new(FakeAdapter::new(p, "fake-hang.sh"))),
            Provider::Codex => Some(Box::new(FakeAdapter::new(p, "fake-ok.sh"))),
            _ => None,
        }
    };

    let fb = Fallback {
        ladder: &ladder,
        shared: &shared,
        watchdog: WatchdogConfig {
            hang_after_ms: 1_000,
        },
        budget: None,
        make_adapter: &make,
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
    let shared = Mutex::new(Shared::default());
    let make = |p: Provider| -> Option<Box<dyn Adapter>> {
        match p {
            Provider::Opencode => Some(Box::new(FakeAdapter::new(p, "fake-broken.sh"))),
            Provider::Codex => Some(Box::new(FakeAdapter::new(p, "fake-ok.sh"))),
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
    let shared = Mutex::new(Shared {
        ledger: Some(Ledger::default()),
        ..Shared::default()
    });
    let budget = Budget {
        daily_usd: 0.001,
        on_exceed: OnExceed::Stop,
    };
    let make = |p: Provider| -> Option<Box<dyn Adapter>> {
        Some(Box::new(FakeAdapter::new(p, "fake-ok.sh")))
    };

    let fb = Fallback {
        ladder: &ladder,
        shared: &shared,
        watchdog: WatchdogConfig::default(),
        budget: Some(budget),
        make_adapter: &make,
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
    let shared = Mutex::new(Shared::default());
    let make = |p: Provider| -> Option<Box<dyn Adapter>> {
        Some(Box::new(FakeAdapter::new(p, "fake-quota.sh")))
    };

    let fb = Fallback {
        ladder: &ladder,
        shared: &shared,
        watchdog: WatchdogConfig::default(),
        budget: None,
        make_adapter: &make,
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
    let shared = Mutex::new(Shared::default());
    let make = |p: Provider| -> Option<Box<dyn Adapter>> {
        Some(Box::new(FakeAdapter::new(p, "fake-orphan.sh")))
    };

    let fb = Fallback {
        ladder: &ladder,
        shared: &shared,
        watchdog: WatchdogConfig {
            hang_after_ms: 60_000,
        },
        budget: None,
        make_adapter: &make,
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
