use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

fn tierdrop() -> Command {
    Command::cargo_bin("tierdrop").unwrap()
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
    tierdrop()
        .args(["run", "do a thing", "--repo"])
        .arg(dir.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "no ladder: pass --ladder or add tierdrop.toml",
        ));
}

#[test]
fn report_is_not_implemented() {
    tierdrop()
        .arg("report")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("not implemented yet"));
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
        .assert()
        .code(1)
        .stdout(predicate::str::contains("status"))
        .stdout(predicate::str::contains("error"));
}

#[test]
fn run_loads_ladder_from_repo_config_when_flag_omitted() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("tierdrop.toml"), "ladder = [\"codex\"]\n").unwrap();
    tierdrop()
        .args(["run", "first", "second", "--in-place", "--repo"])
        .arg(dir.path())
        .assert()
        .code(1)
        .stdout(predicate::str::contains("error"));
}
