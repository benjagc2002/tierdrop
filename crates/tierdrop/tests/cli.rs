use assert_cmd::Command;
use predicates::prelude::*;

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
        .stdout(predicate::str::contains("--budget"));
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
    let dir = std::env::temp_dir().join(format!("tierdrop-doctor-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("codex");
    std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    tierdrop()
        .arg("doctor")
        .env("PATH", &dir)
        .assert()
        .success()
        .stdout(predicate::str::is_match(r"codex\s+found").unwrap())
        .stdout(predicate::str::is_match(r"claude\s+missing").unwrap());

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn run_and_report_are_not_implemented() {
    tierdrop()
        .args(["run", "do a thing"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("not implemented yet"));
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
