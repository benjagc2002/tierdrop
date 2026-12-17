use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use tierdrop_core::adapters;
use tierdrop_core::budget::{Budget, OnExceed};
use tierdrop_core::config::Config;
use tierdrop_core::fallback::Stop;
use tierdrop_core::ladder::Ladder;
use tierdrop_core::runner::{run_tasks, Progress, RunnerConfig, TaskResult};
use tierdrop_core::watchdog::WatchdogConfig;
use tierdrop_core::{path::which, Event, Provider};

const DEFAULT_FAST_FAIL_MS: u64 = 15_000;

#[derive(Parser)]
#[command(
    name = "tierdrop",
    version,
    about = "Run coding-agent CLIs in parallel, free tiers first, with automatic fallback"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run one or more tasks, falling back down the ladder on quota exhaustion or hangs
    Run {
        /// Task prompts to execute
        #[arg(required = true)]
        prompts: Vec<String>,
        /// Target git repository directory
        #[arg(long, value_name = "DIR", default_value = ".")]
        repo: PathBuf,
        /// Path to tierdrop.toml config file
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// Providers to try in order, e.g. opencode,codex,claude
        #[arg(long, value_delimiter = ',', value_parser = clap::value_parser!(Provider))]
        ladder: Vec<Provider>,
        /// Maximum number of concurrent tasks
        #[arg(long, value_name = "N", default_value_t = 4)]
        jobs: usize,
        /// Daily spending cap in USD (stops when exceeded)
        #[arg(long, value_name = "USD")]
        daily_budget: Option<f64>,
        /// Run directly in the repository instead of git worktrees (single task only)
        #[arg(long)]
        in_place: bool,
        /// Keep git worktree directories after tasks finish
        #[arg(long)]
        keep_worktrees: bool,
    },
    /// Check which provider CLIs are installed (no network)
    Doctor,
    /// Show a cost and reliability report of past runs
    Report,
}

#[allow(clippy::too_many_arguments)]
fn run_cmd(
    prompts: Vec<String>,
    repo: PathBuf,
    config_path: Option<PathBuf>,
    cli_ladder: Vec<Provider>,
    jobs: usize,
    daily_budget: Option<f64>,
    in_place: bool,
    keep_worktrees: bool,
) -> ExitCode {
    if let Some(cap) = daily_budget {
        if !cap.is_finite() || cap < 0.0 {
            eprintln!("invalid --daily-budget: expected a non-negative number");
            return ExitCode::from(2);
        }
    }

    let file_config = match load_config(&repo, config_path.as_deref()) {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };

    let ladder = if !cli_ladder.is_empty() {
        match Ladder::new(cli_ladder) {
            Ok(l) => l,
            Err(err) => {
                eprintln!("invalid --ladder: {err}");
                return ExitCode::from(2);
            }
        }
    } else if let Some(cfg) = &file_config {
        cfg.ladder.clone()
    } else {
        eprintln!("no ladder: pass --ladder or add tierdrop.toml");
        return ExitCode::from(2);
    };

    let budget = match daily_budget {
        Some(daily_usd) => Some(Budget {
            daily_usd,
            on_exceed: OnExceed::Stop,
        }),
        None => file_config.as_ref().and_then(|c| c.budget),
    };

    let watchdog = file_config
        .as_ref()
        .map(|c| c.watchdog)
        .unwrap_or_else(WatchdogConfig::default);
    let fast_fail_ms = file_config
        .as_ref()
        .map(|c| c.fast_fail_ms)
        .unwrap_or(DEFAULT_FAST_FAIL_MS);

    let cfg = RunnerConfig {
        repo,
        ladder,
        watchdog,
        fast_fail_ms,
        budget,
        ledger_path: default_ledger_path(),
        jobs,
        use_worktrees: !in_place,
        keep_worktrees,
    };

    let results = run_tasks(&cfg, &prompts, &adapters::for_provider, &|progress| {
        if let Some(line) = format_progress(&progress) {
            eprintln!("{line}");
        }
    });

    print_summary_table(&results);

    if !results.is_empty() && results.iter().all(|r| task_status(r) == "done") {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

fn load_config(repo: &Path, explicit: Option<&Path>) -> Result<Option<Config>, String> {
    let path = match explicit {
        Some(p) => p.to_path_buf(),
        None => {
            let candidate = repo.join("tierdrop.toml");
            if !candidate.exists() {
                return Ok(None);
            }
            candidate
        }
    };
    let text = std::fs::read_to_string(&path)
        .map_err(|err| format!("failed to read config {}: {err}", path.display()))?;
    let cfg = Config::from_toml(&text)
        .map_err(|err| format!("failed to parse config {}: {err}", path.display()))?;
    Ok(Some(cfg))
}

fn default_ledger_path() -> Option<PathBuf> {
    ledger_path_from_env(
        std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

fn ledger_path_from_env(xdg_state_home: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(xdg) = xdg_state_home {
        if !xdg.as_os_str().is_empty() {
            return Some(xdg.join("tierdrop").join("ledger.json"));
        }
    }
    if let Some(home) = home {
        if !home.as_os_str().is_empty() {
            return Some(
                home.join(".local")
                    .join("state")
                    .join("tierdrop")
                    .join("ledger.json"),
            );
        }
    }
    None
}

fn format_progress(progress: &Progress) -> Option<String> {
    match progress {
        Progress::Started { index, provider } => {
            Some(format!("[{} {}] started", index + 1, provider))
        }
        Progress::Event {
            index,
            provider,
            event,
        } => match event {
            Event::ToolStart { name, .. } => {
                Some(format!("[{} {}] tool {name}", index + 1, provider))
            }
            Event::Message(text) => {
                let single = text.trim().replace(['\r', '\n'], " ");
                if single.is_empty() {
                    None
                } else {
                    Some(format!(
                        "[{} {}] {}",
                        index + 1,
                        provider,
                        adapters::truncate(&single, 100)
                    ))
                }
            }
            Event::QuotaExhausted { .. } => {
                Some(format!("[{} {}] quota exhausted", index + 1, provider))
            }
            Event::Hang => Some(format!("[{} {}] no output, killing", index + 1, provider)),
            Event::TurnEnd {
                ok: false, error, ..
            } => {
                let first = error
                    .as_deref()
                    .and_then(|e| e.lines().map(str::trim).find(|l| !l.is_empty()))
                    .unwrap_or("unknown error");
                Some(format!("[{} {}] failed: {first}", index + 1, provider))
            }
            Event::TextDelta(_)
            | Event::Usage { .. }
            | Event::Session { .. }
            | Event::ToolEnd { .. }
            | Event::TurnEnd { ok: true, .. } => None,
        },
        Progress::Finished { index, result } => result
            .error
            .as_ref()
            .map(|err| format!("[{}] error: {err}", index + 1)),
    }
}

fn task_status(result: &TaskResult) -> &'static str {
    if result.error.is_some() {
        return "error";
    }
    let Some(report) = &result.report else {
        return "error";
    };
    if report.finished_by.is_some() {
        return "done";
    }
    match report.stop {
        Some(Stop::Budget { .. }) => "stopped:budget",
        Some(Stop::LadderExhausted) => "stopped:ladder",
        None => "failed",
    }
}

fn print_summary_table(results: &[TaskResult]) {
    println!(
        "{:<3} {:<15} {:<12} {:<11} {:<11} branch",
        "#", "status", "provider", "attempts", "cost"
    );
    for result in results {
        let status = task_status(result);
        let provider = result
            .report
            .as_ref()
            .and_then(|rep| {
                rep.finished_by
                    .or_else(|| rep.attempts.last().map(|a| a.provider))
            })
            .map(Provider::name)
            .unwrap_or("-");
        let attempts = result
            .report
            .as_ref()
            .map(|rep| rep.attempts.len())
            .unwrap_or(0);
        // Subscription CLIs report no cost; an empty float sum is -0.0. Show "-" for both.
        let cost = if result.cost_usd > 0.0 {
            format!("${:.4}", result.cost_usd)
        } else {
            "-".to_string()
        };
        let branch = result.branch.as_deref().unwrap_or("-");
        println!(
            "{:<3} {:<15} {:<12} {:<11} {:<11} {}",
            result.index + 1,
            status,
            provider,
            attempts,
            cost,
            branch
        );
    }
}

fn doctor() -> ExitCode {
    for p in Provider::ALL {
        match which(p.binary()) {
            Some(path) => println!("{:<11} found    {}", p.name(), path.display()),
            None => println!("{:<11} missing  ({} not on PATH)", p.name(), p.binary()),
        }
    }
    ExitCode::SUCCESS
}

fn not_implemented(what: &str) -> ExitCode {
    eprintln!("tierdrop {what}: not implemented yet");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Run {
            prompts,
            repo,
            config,
            ladder,
            jobs,
            daily_budget,
            in_place,
            keep_worktrees,
        } => run_cmd(
            prompts,
            repo,
            config,
            ladder,
            jobs,
            daily_budget,
            in_place,
            keep_worktrees,
        ),
        Command::Doctor => doctor(),
        Command::Report => not_implemented("report"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tierdrop_core::fallback::RunReport;

    #[test]
    fn ledger_path_prefers_xdg_state_home_over_home() {
        assert_eq!(
            ledger_path_from_env(Some(PathBuf::from("/xdg")), Some(PathBuf::from("/home/u"))),
            Some(PathBuf::from("/xdg/tierdrop/ledger.json"))
        );
        assert_eq!(
            ledger_path_from_env(None, Some(PathBuf::from("/home/u"))),
            Some(PathBuf::from("/home/u/.local/state/tierdrop/ledger.json"))
        );
        assert_eq!(
            ledger_path_from_env(Some(PathBuf::from("")), Some(PathBuf::from("/home/u"))),
            Some(PathBuf::from("/home/u/.local/state/tierdrop/ledger.json"))
        );
        assert_eq!(ledger_path_from_env(None, None), None);
    }

    #[test]
    fn format_progress_renders_expected_lines_and_silences_noise() {
        assert_eq!(
            format_progress(&Progress::Started {
                index: 0,
                provider: Provider::Opencode,
            }),
            Some("[1 opencode] started".to_string())
        );
        assert_eq!(
            format_progress(&Progress::Event {
                index: 1,
                provider: Provider::Codex,
                event: Event::ToolStart {
                    id: "t1".into(),
                    name: "bash".into(),
                    detail: None,
                },
            }),
            Some("[2 codex] tool bash".to_string())
        );
        assert_eq!(
            format_progress(&Progress::Event {
                index: 0,
                provider: Provider::Claude,
                event: Event::QuotaExhausted { resets_at: None },
            }),
            Some("[1 claude] quota exhausted".to_string())
        );
        assert_eq!(
            format_progress(&Progress::Event {
                index: 0,
                provider: Provider::Claude,
                event: Event::Hang,
            }),
            Some("[1 claude] no output, killing".to_string())
        );
        assert_eq!(
            format_progress(&Progress::Event {
                index: 0,
                provider: Provider::Claude,
                event: Event::TurnEnd {
                    ok: false,
                    error: Some("\nfirst error line\nsecond line".into()),
                    duration_ms: None,
                    cost_usd: None,
                },
            }),
            Some("[1 claude] failed: first error line".to_string())
        );

        let long_msg = "a".repeat(120);
        let formatted = format_progress(&Progress::Event {
            index: 0,
            provider: Provider::Codex,
            event: Event::Message(long_msg),
        })
        .unwrap();
        assert_eq!(formatted, format!("[1 codex] {}…", "a".repeat(100)));

        // Silent variants.
        assert_eq!(
            format_progress(&Progress::Event {
                index: 0,
                provider: Provider::Codex,
                event: Event::TextDelta("hi".into()),
            }),
            None
        );
        assert_eq!(
            format_progress(&Progress::Event {
                index: 0,
                provider: Provider::Codex,
                event: Event::Usage {
                    input_tokens: 1,
                    output_tokens: 2,
                    cost_usd: Some(0.01),
                },
            }),
            None
        );
        assert_eq!(
            format_progress(&Progress::Event {
                index: 0,
                provider: Provider::Codex,
                event: Event::Session {
                    session_id: "s".into(),
                    model: None,
                },
            }),
            None
        );
    }

    #[test]
    fn task_status_maps_all_outcomes() {
        let base = TaskResult {
            index: 0,
            prompt: "p".into(),
            report: None,
            error: None,
            branch: None,
            committed: false,
            cost_usd: 0.0,
        };
        assert_eq!(
            task_status(&TaskResult {
                error: Some("boom".into()),
                ..base.clone()
            }),
            "error"
        );
        assert_eq!(
            task_status(&TaskResult {
                report: Some(RunReport {
                    attempts: vec![],
                    finished_by: Some(Provider::Codex),
                    stop: None,
                }),
                ..base.clone()
            }),
            "done"
        );
        assert_eq!(
            task_status(&TaskResult {
                report: Some(RunReport {
                    attempts: vec![],
                    finished_by: None,
                    stop: Some(Stop::Budget {
                        spent_usd: 1.0,
                        cap_usd: 1.0,
                    }),
                }),
                ..base.clone()
            }),
            "stopped:budget"
        );
        assert_eq!(
            task_status(&TaskResult {
                report: Some(RunReport {
                    attempts: vec![],
                    finished_by: None,
                    stop: Some(Stop::LadderExhausted),
                }),
                ..base.clone()
            }),
            "stopped:ladder"
        );
        assert_eq!(
            task_status(&TaskResult {
                report: Some(RunReport {
                    attempts: vec![],
                    finished_by: None,
                    stop: None,
                }),
                ..base
            }),
            "failed"
        );
    }
}
