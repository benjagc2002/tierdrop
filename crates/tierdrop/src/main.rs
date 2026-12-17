use clap::{Parser, Subcommand};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tierdrop_core::adapters;
use tierdrop_core::budget::{Budget, OnExceed};
use tierdrop_core::config::Config;
use tierdrop_core::fallback::Stop;
use tierdrop_core::ladder::Ladder;
use tierdrop_core::report;
use tierdrop_core::runner::{run_tasks, Progress, RunnerConfig, TaskResult};
use tierdrop_core::telemetry::{self, AttemptLine};
use tierdrop_core::watchdog::WatchdogConfig;
use tierdrop_core::{path::which, Event, Provider};

const DEFAULT_FAST_FAIL_MS: u64 = 15_000;
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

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
    Doctor {
        /// Also run `<binary> --version` (5s timeout) for each found CLI
        #[arg(long)]
        versions: bool,
    },
    /// Show a cost and reliability report of past runs
    Report {
        /// Only include attempts within the given window (e.g. 30m, 12h, 7d)
        #[arg(long, value_name = "WINDOW")]
        since: Option<String>,
        /// Print the report as pretty JSON
        #[arg(long)]
        json: bool,
    },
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

    let run_id = format!("{}-{}", now_ms(), std::process::id());
    let telemetry_path = default_telemetry_path();
    let warned_telemetry = AtomicBool::new(false);
    let last_provider: std::sync::Mutex<std::collections::HashMap<usize, Provider>> =
        std::sync::Mutex::new(std::collections::HashMap::new());

    let results = run_tasks(&cfg, &prompts, &adapters::for_provider, &|progress| {
        if let Progress::Finished { index, result } = &progress {
            if let (Some(path), Some(report)) = (telemetry_path.as_deref(), result.report.as_ref())
            {
                if !report.attempts.is_empty() {
                    let lines: Vec<AttemptLine> = report
                        .attempts
                        .iter()
                        .map(|r| AttemptLine::from_record(&run_id, index + 1, r))
                        .collect();
                    if let Err(err) = telemetry::append(path, &lines) {
                        if !warned_telemetry.swap(true, Ordering::Relaxed) {
                            eprintln!(
                                "warning: failed to write telemetry {}: {err}",
                                path.display()
                            );
                        }
                    }
                }
            }
        }
        // Say when a task moves down the ladder: that is the moment worth seeing.
        if let Progress::Started { index, provider } = &progress {
            let prev = last_provider
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(*index, *provider);
            if let Some(prev) = prev.filter(|p| p != provider) {
                eprintln!("[{} {}] falling back from {prev}", index + 1, provider);
                return;
            }
        }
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

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn default_state_dir() -> Option<PathBuf> {
    state_dir_from_env(
        std::env::var_os("TIERDROP_STATE_DIR").map(PathBuf::from),
        std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

fn default_ledger_path() -> Option<PathBuf> {
    default_state_dir().map(|d| d.join("ledger.json"))
}

fn default_telemetry_path() -> Option<PathBuf> {
    default_state_dir().map(|d| d.join("attempts.ndjson"))
}

fn state_dir_from_env(
    tierdrop_state_dir: Option<PathBuf>,
    xdg_state_home: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(override_dir) = tierdrop_state_dir {
        if !override_dir.as_os_str().is_empty() {
            return Some(override_dir);
        }
    }
    if let Some(xdg) = xdg_state_home {
        if !xdg.as_os_str().is_empty() {
            return Some(xdg.join("tierdrop"));
        }
    }
    if let Some(home) = home {
        if !home.as_os_str().is_empty() {
            return Some(home.join(".local").join("state").join("tierdrop"));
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
            Event::ToolStart { name, detail, .. } => Some(match detail {
                Some(d) => format!(
                    "[{} {}] tool {name} {}",
                    index + 1,
                    provider,
                    adapters::truncate(d, 60)
                ),
                None => format!("[{} {}] tool {name}", index + 1, provider),
            }),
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
                Some(format!(
                    "[{} {}] failed: {}",
                    index + 1,
                    provider,
                    adapters::truncate(first, 100)
                ))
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

#[derive(Debug, PartialEq, Eq)]
enum VersionProbe {
    Output(String),
    TimedOut,
    Unavailable,
}

fn probe_version(path: &Path, timeout: Duration) -> VersionProbe {
    let mut child = match std::process::Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return VersionProbe::Unavailable,
    };

    let stdout_rx = child.stdout.take().map(spawn_first_line_reader);
    let stderr_rx = child.stderr.take().map(spawn_first_line_reader);
    let deadline = Instant::now() + timeout;

    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let grace = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(200));
                if let Some(line) = stdout_rx
                    .and_then(|rx| rx.recv_timeout(grace).ok())
                    .flatten()
                {
                    return VersionProbe::Output(line);
                }
                if let Some(line) = stderr_rx
                    .and_then(|rx| rx.recv_timeout(grace).ok())
                    .flatten()
                {
                    return VersionProbe::Output(line);
                }
                return VersionProbe::Unavailable;
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return VersionProbe::TimedOut;
                }
                std::thread::sleep((deadline - now).min(Duration::from_millis(20)));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return VersionProbe::Unavailable;
            }
        }
    }
}

fn spawn_first_line_reader<R: Read + Send + 'static>(reader: R) -> mpsc::Receiver<Option<String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf_reader = BufReader::new(reader);
        let mut buf = Vec::new();
        let mut sent = false;
        loop {
            buf.clear();
            match buf_reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if !sent {
                        let text = String::from_utf8_lossy(&buf);
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            let _ = tx.send(Some(trimmed.to_string()));
                            sent = true;
                        }
                    }
                }
            }
        }
        if !sent {
            let _ = tx.send(None);
        }
    });
    rx
}

fn doctor(versions: bool) -> ExitCode {
    for p in Provider::ALL {
        match which(p.binary()) {
            Some(path) if versions => match probe_version(&path, VERSION_PROBE_TIMEOUT) {
                VersionProbe::Output(ver) => {
                    println!("{:<11} found    {}  {ver}", p.name(), path.display());
                }
                VersionProbe::TimedOut => {
                    println!(
                        "{:<11} found    {}  (version timed out)",
                        p.name(),
                        path.display()
                    );
                }
                VersionProbe::Unavailable => {
                    println!("{:<11} found    {}", p.name(), path.display());
                }
            },
            Some(path) => println!("{:<11} found    {}", p.name(), path.display()),
            None => println!("{:<11} missing  ({} not on PATH)", p.name(), p.binary()),
        }
    }
    ExitCode::SUCCESS
}

fn report_cmd(since: Option<String>, json: bool) -> ExitCode {
    let since_ms = match since {
        Some(raw) => match report::parse_since(&raw) {
            Some(window_ms) => Some(now_ms().saturating_sub(window_ms)),
            None => {
                eprintln!("invalid --since '{raw}': expected a duration like 30m, 12h, or 7d");
                return ExitCode::from(2);
            }
        },
        None => None,
    };

    let Some(path) = default_telemetry_path() else {
        eprintln!(
            "could not determine state directory (set TIERDROP_STATE_DIR, XDG_STATE_HOME, or HOME)"
        );
        return ExitCode::from(2);
    };

    let (lines, malformed) = match telemetry::read_all(&path) {
        Ok(res) => res,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            println!("no runs recorded yet ({})", path.display());
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("failed to read telemetry {}: {err}", path.display());
            return ExitCode::from(1);
        }
    };

    if lines.is_empty() {
        println!("no runs recorded yet ({})", path.display());
        if malformed > 0 {
            println!("skipped {malformed} malformed lines");
        }
        return ExitCode::SUCCESS;
    }

    let rep = report::build(&lines, since_ms);
    if json {
        match serde_json::to_string_pretty(&rep) {
            Ok(encoded) => println!("{encoded}"),
            Err(err) => {
                eprintln!("failed to encode report JSON: {err}");
                return ExitCode::from(1);
            }
        }
        if malformed > 0 {
            eprintln!("skipped {malformed} malformed lines");
        }
    } else {
        print!("{}", report::render(&rep));
        if malformed > 0 {
            println!("skipped {malformed} malformed lines");
        }
    }
    ExitCode::SUCCESS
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
        Command::Doctor { versions } => doctor(versions),
        Command::Report { since, json } => report_cmd(since, json),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tierdrop_core::fallback::RunReport;

    #[test]
    fn state_dir_prefers_override_then_xdg_then_home() {
        assert_eq!(
            state_dir_from_env(
                Some(PathBuf::from("/custom")),
                Some(PathBuf::from("/xdg")),
                Some(PathBuf::from("/home/u")),
            ),
            Some(PathBuf::from("/custom"))
        );
        assert_eq!(
            state_dir_from_env(
                Some(PathBuf::from("")),
                Some(PathBuf::from("/xdg")),
                Some(PathBuf::from("/home/u")),
            ),
            Some(PathBuf::from("/xdg/tierdrop"))
        );
        assert_eq!(
            state_dir_from_env(None, None, Some(PathBuf::from("/home/u"))),
            Some(PathBuf::from("/home/u/.local/state/tierdrop"))
        );
        assert_eq!(
            state_dir_from_env(
                None,
                Some(PathBuf::from("")),
                Some(PathBuf::from("/home/u"))
            ),
            Some(PathBuf::from("/home/u/.local/state/tierdrop"))
        );
        assert_eq!(state_dir_from_env(None, None, None), None);
    }

    #[cfg(unix)]
    #[test]
    fn probe_version_reads_first_non_empty_line_and_kills_on_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();

        let ok_bin = dir.path().join("ok-cli");
        std::fs::write(
            &ok_bin,
            "#!/bin/sh\necho ''\necho '  mycli 2.3.4  '\necho 'extra'\n",
        )
        .unwrap();
        std::fs::set_permissions(&ok_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            probe_version(&ok_bin, Duration::from_secs(2)),
            VersionProbe::Output("mycli 2.3.4".to_string())
        );

        let hang_bin = dir.path().join("hang-cli");
        std::fs::write(&hang_bin, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&hang_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let start = Instant::now();
        assert_eq!(
            probe_version(&hang_bin, Duration::from_millis(150)),
            VersionProbe::TimedOut
        );
        assert!(start.elapsed() < Duration::from_secs(2));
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
