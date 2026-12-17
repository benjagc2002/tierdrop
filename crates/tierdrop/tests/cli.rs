use assert_cmd::Command;
use predicates::prelude::*;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;
use tierdrop_core::telemetry::AttemptLine;

fn tierdrop() -> Command {
    Command::cargo_bin("tierdrop").unwrap()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[test]
fn help_lists_subcommands() {
    tierdrop()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("run"))
        .stdout(predicate::str::contains("doctor"))
        .stdout(predicate::str::contains("report"));
}

#[test]
fn run_help_shows_flags() {
    tierdrop()
        .args(["run", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--ladder"))
        .stdout(predicate::str::contains("--jobs"))
        .stdout(predicate::str::contains("--daily-budget"))
        .stdout(predicate::str::contains("--repo"))
        .stdout(predicate::str::contains("--config"))
        .stdout(predicate::str::contains("--in-place"))
        .stdout(predicate::str::contains("--keep-worktrees"));
}

#[test]
fn doctor_lists_every_provider() {
    let out = tierdrop()
        .arg("doctor")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(out).unwrap();
    for name in ["claude", "codex", "gemini", "opencode"] {
        assert!(text.contains(name), "missing {name} in:\n{text}");
    }
}

#[cfg(unix)]
#[test]
fn doctor_finds_binary_on_path_and_reports_missing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let fake = dir.path().join("codex");
    std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    tierdrop()
        .arg("doctor")
        .env("PATH", dir.path())
        .assert()
        .success()
        .stdout(predicate::str::is_match(r"codex\s+found").unwrap())
        .stdout(predicate::str::is_match(r"claude\s+missing").unwrap());
}

#[test]
fn run_without_ladder_exits_2_with_message() {
    let dir = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    tierdrop()
        .args(["run", "do a thing", "--repo"])
        .arg(dir.path())
        .env("TIERDROP_STATE_DIR", state.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "no ladder: pass --ladder or add tierdrop.toml",
        ));
}

#[test]
fn report_empty_state_dir_prints_no_runs_recorded_yet() {
    let state = TempDir::new().unwrap();
    tierdrop()
        .arg("report")
        .env("TIERDROP_STATE_DIR", state.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("no runs recorded yet"));
}

#[test]
fn report_reads_fixture_supports_json_since_and_malformed_footer() {
    let state = TempDir::new().unwrap();
    let now = now_ms();
    let old_ts = now.saturating_sub(10 * 86_400_000); // 10 days ago
    let recent_ts = now.saturating_sub(60_000); // 1 minute ago

    let lines = vec![
        AttemptLine {
            v: 1,
            run_id: "old-1".into(),
            task: 1,
            provider: "claude".into(),
            outcome: "done".into(),
            error: None,
            started_ms: old_ts,
            duration_ms: 4_000,
            first_output_ms: Some(300),
            max_silence_ms: 500,
            tool_calls: 1,
            cost_usd: Some(0.12),
        },
        AttemptLine {
            v: 1,
            run_id: "recent-2".into(),
            task: 1,
            provider: "opencode".into(),
            outcome: "quota".into(),
            error: None,
            started_ms: recent_ts,
            duration_ms: 1_200,
            first_output_ms: Some(200),
            max_silence_ms: 1_000,
            tool_calls: 0,
            cost_usd: None,
        },
        AttemptLine {
            v: 1,
            run_id: "recent-2".into(),
            task: 1,
            provider: "codex".into(),
            outcome: "done".into(),
            error: None,
            started_ms: recent_ts + 1_200,
            duration_ms: 2_400,
            first_output_ms: Some(150),
            max_silence_ms: 800,
            tool_calls: 2,
            cost_usd: Some(0.01),
        },
        AttemptLine {
            v: 1,
            run_id: "recent-2".into(),
            task: 2,
            provider: "codex".into(),
            outcome: "failed".into(),
            error: Some("compile error".into()),
            started_ms: recent_ts + 4_000,
            duration_ms: 1_800,
            first_output_ms: Some(100),
            max_silence_ms: 600,
            tool_calls: 0,
            cost_usd: None,
        },
    ];

    let mut content = String::new();
    for l in &lines {
        content.push_str(&serde_json::to_string(l).unwrap());
        content.push('\n');
    }
    content.push_str("{broken json line\n");
    std::fs::write(state.path().join("attempts.ndjson"), content).unwrap();

    // Human table shows all providers, success percentages, and malformed footer.
    tierdrop()
        .arg("report")
        .env("TIERDROP_STATE_DIR", state.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("codex"))
        .stdout(predicate::str::contains("50%"))
        .stdout(predicate::str::contains("opencode"))
        .stdout(predicate::str::contains("0%"))
        .stdout(predicate::str::contains("claude"))
        .stdout(predicate::str::contains("100%"))
        .stdout(predicate::str::contains("skipped 1 malformed lines"));

    // --json prints valid JSON Report on stdout and malformed notice on stderr.
    let json_out = tierdrop()
        .args(["report", "--json"])
        .env("TIERDROP_STATE_DIR", state.path())
        .assert()
        .success()
        .stderr(predicate::str::contains("skipped 1 malformed lines"))
        .get_output()
        .stdout
        .clone();
    let parsed: serde_json::Value = serde_json::from_slice(&json_out).expect("valid report JSON");
    assert_eq!(parsed["runs"], 2);
    assert_eq!(parsed["tasks"], 3);
    assert_eq!(parsed["attempts"], 4);
    assert_eq!(parsed["fallbacks"], 1);
    assert_eq!(parsed["providers"].as_array().unwrap().len(), 3);

    // --since 7d filters out the 10-day-old claude line.
    let filtered_out = tierdrop()
        .args(["report", "--since", "7d", "--json"])
        .env("TIERDROP_STATE_DIR", state.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let filtered: serde_json::Value =
        serde_json::from_slice(&filtered_out).expect("valid filtered JSON");
    assert_eq!(filtered["runs"], 1);
    assert_eq!(filtered["attempts"], 3);
    let provider_names: Vec<&str> = filtered["providers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["provider"].as_str().unwrap())
        .collect();
    assert!(!provider_names.contains(&"claude"));
    assert!(provider_names.contains(&"codex"));
    assert!(provider_names.contains(&"opencode"));

    // Invalid --since exits 2.
    tierdrop()
        .args(["report", "--since", "bogus"])
        .env("TIERDROP_STATE_DIR", state.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("invalid --since"));
}

#[cfg(unix)]
#[test]
fn doctor_versions_prints_first_line_while_plain_doctor_does_not_run_binary() {
    use std::os::unix::fs::PermissionsExt;
    let bin_dir = TempDir::new().unwrap();

    let codex = bin_dir.path().join("codex");
    std::fs::write(
        &codex,
        "#!/bin/sh\necho 'codex-cli 0.99.0'\necho 'more info'\n",
    )
    .unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Plain doctor stays fast even if another binary on PATH would hang if invoked.
    let claude = bin_dir.path().join("claude");
    std::fs::write(&claude, "#!/bin/sh\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();

    let start = Instant::now();
    tierdrop()
        .arg("doctor")
        .env("PATH", bin_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::is_match(r"codex\s+found").unwrap())
        .stdout(predicate::str::is_match(r"claude\s+found").unwrap())
        .stdout(predicate::str::contains("codex-cli 0.99.0").not());
    assert!(start.elapsed() < Duration::from_secs(2));

    // Remove the slow fake claude so doctor --versions runs fast against fake codex.
    std::fs::remove_file(&claude).unwrap();
    tierdrop()
        .args(["doctor", "--versions"])
        .env("PATH", bin_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("codex-cli 0.99.0"))
        .stdout(predicate::str::contains("more info").not())
        .stdout(predicate::str::is_match(r"claude\s+missing").unwrap());
}

#[cfg(unix)]
#[test]
fn fake_cli_run_appends_telemetry_and_report_renders_it() {
    use std::os::unix::fs::PermissionsExt;
    let bin_dir = TempDir::new().unwrap();
    let repo_dir = TempDir::new().unwrap();
    let state_dir = TempDir::new().unwrap();

    // Fake opencode fails immediately with quota exhaustion on stderr.
    let opencode = bin_dir.path().join("opencode");
    std::fs::write(
        &opencode,
        "#!/bin/sh\necho 'Error: 429 rate limit exceeded: quota exhausted' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&opencode, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Fake codex emits valid CodexAdapter JSON lines and succeeds.
    let codex = bin_dir.path().join("codex");
    std::fs::write(
        &codex,
        concat!(
            "#!/bin/sh\n",
            "echo '{\"type\":\"thread.started\",\"thread_id\":\"t-1\"}'\n",
            "echo '{\"type\":\"item.completed\",\"item\":{\"id\":\"m-1\",\"type\":\"agent_message\",\"text\":\"all set\"}}'\n",
            "echo '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":10,\"cached_input_tokens\":0,\"output_tokens\":5}}'\n",
            "exit 0\n",
        ),
    )
    .unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();

    tierdrop()
        .args([
            "run",
            "do fake work",
            "--in-place",
            "--ladder",
            "opencode,codex",
            "--repo",
        ])
        .arg(repo_dir.path())
        .env("PATH", bin_dir.path())
        .env("TIERDROP_STATE_DIR", state_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("done"))
        .stdout(predicate::str::contains("codex"));

    // Telemetry file has 2 attempt lines (opencode quota, codex done).
    let ndjson_path = state_dir.path().join("attempts.ndjson");
    let (recorded, malformed) = tierdrop_core::telemetry::read_all(&ndjson_path).unwrap();
    assert_eq!(malformed, 0);
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].provider, "opencode");
    assert_eq!(recorded[0].outcome, "quota");
    assert_eq!(recorded[0].task, 1);
    assert_eq!(recorded[1].provider, "codex");
    assert_eq!(recorded[1].outcome, "done");
    assert_eq!(recorded[1].task, 1);
    assert_eq!(recorded[0].run_id, recorded[1].run_id);

    // tierdrop report reads that file and renders both providers.
    tierdrop()
        .arg("report")
        .env("TIERDROP_STATE_DIR", state_dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("runs: 1"))
        .stdout(predicate::str::contains("fallbacks: 1"))
        .stdout(predicate::str::contains("opencode"))
        .stdout(predicate::str::contains("codex"))
        .stdout(predicate::str::contains("100%"))
        .stdout(predicate::str::contains("0%"));
}

#[test]
fn run_rejects_unknown_ladder_provider() {
    tierdrop()
        .args(["run", "x", "--ladder", "claude,bogus"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unknown provider"));
}

#[test]
fn run_in_place_with_multiple_prompts_exits_1_and_prints_table() {
    let dir = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    tierdrop()
        .args([
            "run",
            "first task",
            "second task",
            "--in-place",
            "--ladder",
            "codex",
            "--repo",
        ])
        .arg(dir.path())
        .env("TIERDROP_STATE_DIR", state.path())
        .assert()
        .code(1)
        .stdout(predicate::str::contains("status"))
        .stdout(predicate::str::contains("error"));
}

#[test]
fn run_loads_ladder_from_repo_config_when_flag_omitted() {
    let dir = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    std::fs::write(dir.path().join("tierdrop.toml"), "ladder = [\"codex\"]\n").unwrap();
    tierdrop()
        .args(["run", "first", "second", "--in-place", "--repo"])
        .arg(dir.path())
        .env("TIERDROP_STATE_DIR", state.path())
        .assert()
        .code(1)
        .stdout(predicate::str::contains("error"));
}
