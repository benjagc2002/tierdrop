//! Integration tests for the parallel task runner with real git worktrees and fake CLIs.

mod common;

use common::FakeAdapter;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tierdrop_core::budget::Ledger;
use tierdrop_core::ladder::Ladder;
use tierdrop_core::runner::{run_tasks, Progress, RunnerConfig};
use tierdrop_core::watchdog::{Verdict, WatchdogConfig};
use tierdrop_core::{Adapter, Provider};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_temp_repo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    git(dir.path(), &["init"]);
    std::fs::write(dir.path().join("README.md"), "base\n").unwrap();
    git(dir.path(), &["add", "README.md"]);
    git(
        dir.path(),
        &[
            "-c",
            "user.name=tester",
            "-c",
            "user.email=tester@example.com",
            "commit",
            "-m",
            "initial commit",
        ],
    );
    dir
}

#[test]
fn three_parallel_tasks_run_in_worktrees_with_quota_fallback_and_clean_checkout() {
    let repo = init_temp_repo();
    let ledger_dir = TempDir::new().expect("ledger tempdir");
    let ledger_path = ledger_dir.path().join("ledger.json");

    let cfg = RunnerConfig {
        repo: repo.path().to_path_buf(),
        ladder: Ladder::new(vec![Provider::Opencode, Provider::Codex]).unwrap(),
        watchdog: WatchdogConfig::default(),
        fast_fail_ms: 15_000,
        budget: None,
        ledger_path: Some(ledger_path.clone()),
        jobs: 3,
        use_worktrees: true,
        keep_worktrees: false,
    };

    let prompts = vec![
        "add alpha feature".to_string(),
        "beta quota trigger task".to_string(),
        "add gamma feature".to_string(),
    ];

    let make = |p: Provider| -> Option<Box<dyn Adapter>> {
        match p {
            Provider::Opencode => Some(Box::new(FakeAdapter::with_selector(p, |task| {
                if task.prompt.contains("beta quota trigger") {
                    "fake-quota.sh".to_string()
                } else {
                    "fake-write.sh".to_string()
                }
            }))),
            Provider::Codex => Some(Box::new(FakeAdapter::new(p, "fake-write.sh"))),
            _ => None,
        }
    };

    let progress_log = Mutex::new(Vec::new());
    let start = Instant::now();
    let results = run_tasks(&cfg, &prompts, &make, &|ev| {
        progress_log.lock().unwrap().push(ev);
    });
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_secs(15),
        "runner integration test took too long: {elapsed:?}"
    );
    assert_eq!(results.len(), 3);

    // Every task finished, committed, and has its tierdrop/... branch.
    for (idx, res) in results.iter().enumerate() {
        assert_eq!(res.index, idx);
        assert_eq!(res.prompt, prompts[idx]);
        assert_eq!(res.error, None, "unexpected error on task {idx}");
        assert!(res.committed, "task {idx} should have committed");
        let report = res.report.as_ref().expect("report present");
        assert!(
            report.finished_by.is_some(),
            "task {idx} should have finished_by"
        );
        assert!((res.cost_usd - 0.002).abs() < 1e-9);

        let branch = res.branch.as_deref().expect("branch present");
        assert!(branch.starts_with("tierdrop/"), "bad branch: {branch}");

        // Branch exists and has exactly 1 new commit above HEAD containing tierdrop-fake-*.txt.
        let count = git(
            repo.path(),
            &["rev-list", "--count", &format!("HEAD..{branch}")],
        );
        assert_eq!(count, "1", "expected 1 commit on {branch}");

        let changed = git(
            repo.path(),
            &["diff-tree", "--no-commit-id", "--name-only", "-r", branch],
        );
        assert!(
            changed.starts_with("tierdrop-fake-") && changed.ends_with(".txt"),
            "unexpected committed file on {branch}: {changed}"
        );
    }

    // Task 2 (index 1) must have attempted Opencode (Quota) then Codex (Done).
    let task2_report = results[1].report.as_ref().unwrap();
    assert_eq!(task2_report.attempts.len(), 2);
    assert_eq!(task2_report.attempts[0].provider, Provider::Opencode);
    assert!(matches!(
        task2_report.attempts[0].verdict,
        Verdict::Quota { .. }
    ));
    assert_eq!(task2_report.attempts[1].provider, Provider::Codex);
    assert_eq!(task2_report.attempts[1].verdict, Verdict::Done);
    assert_eq!(task2_report.finished_by, Some(Provider::Codex));

    // No worktree directories remain under .git/tierdrop-worktrees.
    let wt_root = repo.path().join(".git").join("tierdrop-worktrees");
    if wt_root.exists() {
        let entries: Vec<_> = std::fs::read_dir(&wt_root)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(entries.is_empty(), "worktree dirs left behind: {entries:?}");
    }

    // Main checkout stays completely clean.
    let status = git(repo.path(), &["status", "--porcelain"]);
    assert!(status.is_empty(), "main checkout dirty:\n{status}");

    // Progress emitted Started and Finished for all tasks.
    let events = progress_log.lock().unwrap();
    let finished_count = events
        .iter()
        .filter(|e| matches!(e, Progress::Finished { .. }))
        .count();
    assert_eq!(finished_count, 3);
    assert!(events.iter().any(|e| matches!(
        e,
        Progress::Started {
            index: 1,
            provider: Provider::Opencode
        }
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        Progress::Started {
            index: 1,
            provider: Provider::Codex
        }
    )));

    // Ledger was persisted with total spend (3 * 0.002 = 0.006).
    let saved = Ledger::load(&ledger_path).expect("load ledger");
    assert!((saved.spent_usd - 0.006).abs() < 1e-9);
}

#[test]
fn keep_worktrees_preserves_worktree_directory() {
    let repo = init_temp_repo();
    let cfg = RunnerConfig {
        repo: repo.path().to_path_buf(),
        ladder: Ladder::new(vec![Provider::Codex]).unwrap(),
        watchdog: WatchdogConfig::default(),
        fast_fail_ms: 15_000,
        budget: None,
        ledger_path: None,
        jobs: 1,
        use_worktrees: true,
        keep_worktrees: true,
    };

    let prompts = vec!["keep me".to_string()];
    let make = |p: Provider| -> Option<Box<dyn Adapter>> {
        Some(Box::new(FakeAdapter::new(p, "fake-write.sh")))
    };

    let results = run_tasks(&cfg, &prompts, &make, &|_| {});
    assert_eq!(results.len(), 1);
    assert!(results[0].committed);

    let wt_dir = repo
        .path()
        .join(".git")
        .join("tierdrop-worktrees")
        .join("keep-me-1");
    assert!(
        wt_dir.exists(),
        "expected kept worktree at {}",
        wt_dir.display()
    );
}
