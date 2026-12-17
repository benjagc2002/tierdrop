//! Parallel task runner built on std threads, shared ladder state, and git worktrees.

use crate::budget::{Budget, Ledger};
use crate::fallback::{Fallback, RunReport, Shared};
use crate::health::Health;
use crate::ladder::{Ladder, LadderState};
use crate::watchdog::WatchdogConfig;
use crate::worktree::{self, Worktree};
use crate::{Adapter, Event, Provider, Task};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Configuration for [`run_tasks`].
#[derive(Debug, Clone)]
pub struct RunnerConfig {
    pub repo: PathBuf,
    pub ladder: Ladder,
    pub watchdog: WatchdogConfig,
    pub fast_fail_ms: u64,
    pub budget: Option<Budget>,
    pub ledger_path: Option<PathBuf>,
    pub jobs: usize,
    pub use_worktrees: bool,
    pub keep_worktrees: bool,
}

/// Result of running one prompt through the runner.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskResult {
    pub index: usize,
    pub prompt: String,
    pub report: Option<RunReport>,
    pub error: Option<String>,
    pub branch: Option<String>,
    pub committed: bool,
    pub cost_usd: f64,
}

/// Progress updates emitted while [`run_tasks`] executes.
#[derive(Debug, Clone, PartialEq)]
pub enum Progress {
    Started {
        index: usize,
        provider: Provider,
    },
    Event {
        index: usize,
        provider: Provider,
        event: Event,
    },
    Finished {
        index: usize,
        result: TaskResult,
    },
}

/// Run `prompts` across up to `cfg.jobs` worker threads, returning results ordered by index.
pub fn run_tasks(
    cfg: &RunnerConfig,
    prompts: &[String],
    make_adapter: &(dyn Fn(Provider) -> Option<Box<dyn Adapter>> + Sync),
    on_progress: &(dyn Fn(Progress) + Sync),
) -> Vec<TaskResult> {
    if prompts.is_empty() {
        return Vec::new();
    }

    if !cfg.use_worktrees && prompts.len() > 1 {
        return prompts
            .iter()
            .enumerate()
            .map(|(index, prompt)| TaskResult {
                index,
                prompt: prompt.clone(),
                report: None,
                error: Some(
                    "in-place mode cannot run more than one prompt; enable worktrees or pass a single prompt"
                        .to_string(),
                ),
                branch: None,
                committed: false,
                cost_usd: 0.0,
            })
            .collect();
    }

    let initial_ledger = cfg
        .ledger_path
        .as_deref()
        .map(|p| Ledger::load(p).unwrap_or_default());

    let shared = Mutex::new(Shared {
        state: LadderState::default(),
        health: Health::new(cfg.fast_fail_ms, 2),
        ledger: initial_ledger,
    });
    let git_meta_lock = Mutex::new(());
    let ledger_save_lock = Mutex::new(());
    let next_index = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<TaskResult>>> = Mutex::new(vec![None; prompts.len()]);

    let workers = worker_count(cfg.jobs, prompts.len());

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let index = next_index.fetch_add(1, Ordering::Relaxed);
                if index >= prompts.len() {
                    break;
                }
                let result = run_one_task(
                    cfg,
                    index,
                    &prompts[index],
                    &shared,
                    &git_meta_lock,
                    &ledger_save_lock,
                    make_adapter,
                    on_progress,
                );
                on_progress(Progress::Finished {
                    index,
                    result: result.clone(),
                });
                results.lock().unwrap_or_else(|e| e.into_inner())[index] = Some(result);
            });
        }
    });

    results
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .map(|slot| slot.expect("every task index was executed"))
        .collect()
}

fn worker_count(jobs: usize, total_tasks: usize) -> usize {
    if total_tasks == 0 {
        return 0;
    }
    jobs.max(1).min(total_tasks)
}

#[allow(clippy::too_many_arguments)]
fn run_one_task(
    cfg: &RunnerConfig,
    index: usize,
    prompt: &str,
    shared: &Mutex<Shared>,
    git_meta_lock: &Mutex<()>,
    ledger_save_lock: &Mutex<()>,
    make_adapter: &(dyn Fn(Provider) -> Option<Box<dyn Adapter>> + Sync),
    on_progress: &(dyn Fn(Progress) + Sync),
) -> TaskResult {
    let wt: Option<Worktree> = if cfg.use_worktrees {
        let id = worktree::task_id(prompt, index + 1);
        let created = {
            let _guard = git_meta_lock.lock().unwrap_or_else(|e| e.into_inner());
            worktree::create(&cfg.repo, &id)
        };
        match created {
            Ok(wt) => Some(wt),
            Err(err) => {
                return TaskResult {
                    index,
                    prompt: prompt.to_string(),
                    report: None,
                    error: Some(err.to_string()),
                    branch: None,
                    committed: false,
                    cost_usd: 0.0,
                };
            }
        }
    } else {
        None
    };

    let cwd = wt
        .as_ref()
        .map(|w| w.path.clone())
        .unwrap_or_else(|| cfg.repo.clone());
    let branch = wt.as_ref().map(|w| w.branch.clone());
    let task = Task::new(prompt, cwd);

    let fallback = Fallback {
        ladder: &cfg.ladder,
        shared,
        watchdog: cfg.watchdog,
        budget: cfg.budget,
        make_adapter,
    };

    let mut current_provider: Option<Provider> = None;
    let run_res = fallback.run(&task, &mut |provider, ev| {
        if current_provider != Some(provider) {
            current_provider = Some(provider);
            on_progress(Progress::Started { index, provider });
        }
        on_progress(Progress::Event {
            index,
            provider,
            event: ev.clone(),
        });
    });

    if let Some(ledger_path) = cfg.ledger_path.as_deref() {
        save_ledger_best_effort(shared, ledger_save_lock, ledger_path);
    }

    match run_res {
        Ok(report) => {
            let cost_usd = report.attempts.iter().map(|a| a.cost_usd).sum();
            let mut committed = false;
            let mut error: Option<String> = None;

            if report.finished_by.is_some() {
                if let Some(ref w) = wt {
                    let msg = commit_message(prompt);
                    match worktree::commit_all(w, &msg) {
                        Ok(made) => committed = made,
                        Err(err) => error = Some(err.to_string()),
                    }
                }
            }

            if let Some(ref w) = wt {
                if !cfg.keep_worktrees {
                    let _guard = git_meta_lock.lock().unwrap_or_else(|e| e.into_inner());
                    if let Err(err) = worktree::remove(&cfg.repo, w) {
                        if error.is_none() {
                            error = Some(err.to_string());
                        }
                    }
                }
            }

            TaskResult {
                index,
                prompt: prompt.to_string(),
                report: Some(report),
                error,
                branch,
                committed,
                cost_usd,
            }
        }
        Err(io_err) => {
            if let Some(ref w) = wt {
                if !cfg.keep_worktrees {
                    let _guard = git_meta_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = worktree::remove(&cfg.repo, w);
                }
            }
            TaskResult {
                index,
                prompt: prompt.to_string(),
                report: None,
                error: Some(io_err.to_string()),
                branch,
                committed: false,
                cost_usd: 0.0,
            }
        }
    }
}

fn commit_message(prompt: &str) -> String {
    let first_line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let summary: String = first_line.chars().take(72).collect();
    if summary.is_empty() {
        "tierdrop: task".to_string()
    } else {
        format!("tierdrop: {summary}")
    }
}

fn save_ledger_best_effort(shared: &Mutex<Shared>, save_lock: &Mutex<()>, path: &Path) {
    let _save_guard = save_lock.lock().unwrap_or_else(|e| e.into_inner());
    let snapshot = {
        let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.ledger.clone()
    };
    if let Some(ledger) = snapshot {
        let _ = ledger.save(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Handoff, Probe};
    use std::process::Command;
    use std::sync::atomic::AtomicBool;
    use tempfile::TempDir;

    struct QuickOkAdapter {
        provider: Provider,
        emitted: bool,
    }

    impl Adapter for QuickOkAdapter {
        fn provider(&self) -> Provider {
            self.provider
        }
        fn probe(&self) -> Probe {
            Probe::default()
        }
        fn command(&self, task: &Task, _resume: Option<&Handoff>) -> Command {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "echo ok"]).current_dir(&task.cwd);
            cmd
        }
        fn parse(&mut self, _line: &str) -> Vec<Event> {
            if self.emitted {
                return Vec::new();
            }
            self.emitted = true;
            vec![
                Event::Message("done".into()),
                Event::TurnEnd {
                    ok: true,
                    error: None,
                    duration_ms: Some(10),
                    cost_usd: Some(0.01),
                },
            ]
        }
        fn on_exit(&mut self, _code: Option<i32>, _stderr: &str) -> Vec<Event> {
            Vec::new()
        }
    }

    #[test]
    fn worker_count_clamps_jobs_to_at_least_one_and_at_most_tasks() {
        assert_eq!(worker_count(0, 0), 0);
        assert_eq!(worker_count(0, 3), 1);
        assert_eq!(worker_count(1, 3), 1);
        assert_eq!(worker_count(2, 3), 2);
        assert_eq!(worker_count(10, 3), 3);
    }

    #[test]
    fn jobs_zero_clamps_to_one_and_completes_task() {
        let dir = TempDir::new().unwrap();
        let cfg = RunnerConfig {
            repo: dir.path().to_path_buf(),
            ladder: Ladder::new(vec![Provider::Codex]).unwrap(),
            watchdog: WatchdogConfig::default(),
            fast_fail_ms: 15_000,
            budget: None,
            ledger_path: None,
            jobs: 0,
            use_worktrees: false,
            keep_worktrees: false,
        };
        let prompts = vec!["single task".to_string()];
        let make = |p: Provider| -> Option<Box<dyn Adapter>> {
            Some(Box::new(QuickOkAdapter {
                provider: p,
                emitted: false,
            }))
        };

        let results = run_tasks(&cfg, &prompts, &make, &|_| {});
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].error, None);
        assert_eq!(
            results[0].report.as_ref().and_then(|r| r.finished_by),
            Some(Provider::Codex)
        );
        assert_eq!(results[0].branch, None);
        assert!(!results[0].committed);
    }

    #[test]
    fn in_place_with_multiple_prompts_errors_without_running() {
        let dir = TempDir::new().unwrap();
        let cfg = RunnerConfig {
            repo: dir.path().to_path_buf(),
            ladder: Ladder::new(vec![Provider::Codex]).unwrap(),
            watchdog: WatchdogConfig::default(),
            fast_fail_ms: 15_000,
            budget: None,
            ledger_path: None,
            jobs: 2,
            use_worktrees: false,
            keep_worktrees: false,
        };
        let called = AtomicBool::new(false);
        let make = |_p: Provider| -> Option<Box<dyn Adapter>> {
            called.store(true, Ordering::SeqCst);
            None
        };
        let prompts = vec!["first".to_string(), "second".to_string()];
        let results = run_tasks(&cfg, &prompts, &make, &|_| {});

        assert!(!called.load(Ordering::SeqCst));
        assert_eq!(results.len(), 2);
        for (i, res) in results.iter().enumerate() {
            assert_eq!(res.index, i);
            assert_eq!(res.prompt, prompts[i]);
            assert!(res.report.is_none());
            assert!(res.error.is_some());
            assert!(res.branch.is_none());
            assert!(!res.committed);
            assert_eq!(res.cost_usd, 0.0);
        }
    }

    #[test]
    fn commit_message_uses_first_non_empty_line_capped_at_72_chars() {
        assert_eq!(commit_message("fix bug\nmore details"), "tierdrop: fix bug");
        assert_eq!(commit_message("\n  hello  \nworld"), "tierdrop: hello");
        assert_eq!(commit_message("   \n  "), "tierdrop: task");

        let long = "x".repeat(100);
        assert_eq!(
            commit_message(&long),
            format!("tierdrop: {}", "x".repeat(72))
        );
    }
}
