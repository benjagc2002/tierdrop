//! Git worktree management via the `git` CLI.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A git worktree created for a single task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
}

/// Errors produced when invoking `git` for worktree operations.
#[derive(Debug)]
pub enum GitError {
    NotARepo(PathBuf),
    Command { args: String, stderr: String },
    Io(std::io::Error),
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GitError::NotARepo(path) => write!(f, "not a git repository: {}", path.display()),
            GitError::Command { args, stderr } => {
                if stderr.is_empty() {
                    write!(f, "git {args} failed")
                } else {
                    write!(f, "git {args} failed: {stderr}")
                }
            }
            GitError::Io(err) => write!(f, "git I/O error: {err}"),
        }
    }
}

impl std::error::Error for GitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            GitError::Io(err) => Some(err),
            GitError::NotARepo(_) | GitError::Command { .. } => None,
        }
    }
}

/// `git -C repo rev-parse --git-common-dir` (absolute), then
/// `git -C repo worktree add -b <branch> <common>/tierdrop-worktrees/<id> HEAD`.
/// branch = "tierdrop/<id>". Worktrees live inside .git so they never show in `git status`.
pub fn create(repo: &Path, id: &str) -> Result<Worktree, GitError> {
    let output = run_git(repo, &["rev-parse", "--git-common-dir"])?;
    let common_raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let common_path = PathBuf::from(&common_raw);
    let common = if common_path.is_absolute() {
        common_path
    } else {
        let base = if repo.is_absolute() {
            repo.to_path_buf()
        } else {
            std::env::current_dir().map_err(GitError::Io)?.join(repo)
        };
        base.join(common_path)
    };
    let common = std::fs::canonicalize(&common).unwrap_or(common);

    let worktrees_dir = common.join("tierdrop-worktrees");
    std::fs::create_dir_all(&worktrees_dir).map_err(GitError::Io)?;

    // Re-running the same prompt must not collide with the branch an earlier run left behind.
    let mut k = 1usize;
    let (path, branch) = loop {
        let candidate = if k == 1 {
            id.to_string()
        } else {
            format!("{id}-{k}")
        };
        let path = worktrees_dir.join(&candidate);
        let branch = format!("tierdrop/{candidate}");
        if !path.exists() && !branch_exists(repo, &branch) {
            break (path, branch);
        }
        k += 1;
    };
    let path_str = path.to_string_lossy().into_owned();
    run_git(repo, &["worktree", "add", "-b", &branch, &path_str, "HEAD"])?;

    Ok(Worktree { path, branch })
}

/// Paths from `git -C dir status --porcelain=v1 -z --untracked-files=all` (relative to dir).
pub fn changed_files(dir: &Path) -> Result<Vec<PathBuf>, GitError> {
    let output = run_git(
        dir,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    let parts: Vec<&[u8]> = output.stdout.split(|&b| b == 0).collect();
    let mut files = Vec::new();
    let mut i = 0;
    while i < parts.len() {
        let entry = parts[i];
        if entry.is_empty() {
            i += 1;
            continue;
        }
        if entry.len() >= 4 && entry[2] == b' ' {
            let x = entry[0];
            let y = entry[1];
            let path = path_from_bytes(&entry[3..]);
            files.push(path);
            if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
                // Porcelain -z emits the original path as the next NUL-delimited field.
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    Ok(files)
}

/// If dirty: `git add -A` then `git commit -m <message>` **inside the worktree only**.
/// Returns Ok(true) when a commit was made. Uses `-c user.name=tierdrop -c user.email=tierdrop@localhost`
/// only when the repo has no user.email configured.
pub fn commit_all(wt: &Worktree, message: &str) -> Result<bool, GitError> {
    if changed_files(&wt.path)?.is_empty() {
        return Ok(false);
    }

    run_git(&wt.path, &["add", "-A"])?;

    // Guard against the edge case where `git add -A` leaves nothing staged.
    let diff = Command::new("git")
        .arg("-C")
        .arg(&wt.path)
        .args(["diff", "--cached", "--quiet"])
        .output()
        .map_err(GitError::Io)?;
    if diff.status.success() {
        return Ok(false);
    }

    if has_user_email(&wt.path)? {
        run_git(&wt.path, &["commit", "-m", message])?;
    } else {
        run_git(
            &wt.path,
            &[
                "-c",
                "user.name=tierdrop",
                "-c",
                "user.email=tierdrop@localhost",
                "commit",
                "-m",
                message,
            ],
        )?;
    }

    Ok(true)
}

/// `git worktree remove --force <path>`; the branch stays.
pub fn remove(repo: &Path, wt: &Worktree) -> Result<(), GitError> {
    let path_str = wt.path.to_string_lossy().into_owned();
    run_git(repo, &["worktree", "remove", "--force", &path_str])?;
    Ok(())
}

/// `slug(prompt, n)` -> lowercase ascii alnum words joined by '-', max 40 chars, + "-<n>"; empty -> "task-<n>".
pub fn task_id(prompt: &str, n: usize) -> String {
    let mut slug = String::new();
    let mut in_word = false;
    for ch in prompt.chars() {
        if ch.is_ascii_alphanumeric() {
            if !in_word && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(ch.to_ascii_lowercase());
            in_word = true;
        } else {
            in_word = false;
        }
    }

    if slug.is_empty() {
        return format!("task-{n}");
    }

    if slug.len() > 40 {
        slug.truncate(40);
    }
    let trimmed = slug.trim_end_matches('-');
    if trimmed.is_empty() {
        format!("task-{n}")
    } else {
        format!("{trimmed}-{n}")
    }
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn has_user_email(dir: &Path) -> Result<bool, GitError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["config", "--get", "user.email"])
        .output()
        .map_err(GitError::Io)?;
    if !output.status.success() {
        return Ok(false);
    }
    Ok(!String::from_utf8_lossy(&output.stdout).trim().is_empty())
}

fn run_git(dir: &Path, args: &[&str]) -> Result<Output, GitError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(GitError::Io)?;
    if output.status.success() {
        return Ok(output);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if stderr.to_ascii_lowercase().contains("not a git repository") {
        return Err(GitError::NotARepo(dir.to_path_buf()));
    }
    Err(GitError::Command {
        args: args.join(" "),
        stderr,
    })
}

fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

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

    fn init_repo() -> TempDir {
        let dir = TempDir::new().expect("tempdir");
        git(dir.path(), &["init"]);
        std::fs::write(dir.path().join("README.md"), "hello\n").unwrap();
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
    fn task_id_builds_slug_truncates_and_handles_empty() {
        assert_eq!(task_id("Fix the login bug!", 1), "fix-the-login-bug-1");
        assert_eq!(task_id("  Add   REST_v2 / API  ", 2), "add-rest-v2-api-2");
        assert_eq!(task_id("", 1), "task-1");
        assert_eq!(task_id("!!!   ---   ñññ", 3), "task-3");

        let long = "a".repeat(50);
        assert_eq!(task_id(&long, 4), format!("{}-4", "a".repeat(40)));

        // Truncating right on a word boundary does not produce a double hyphen.
        let boundary = format!("{} beta", "a".repeat(39));
        assert_eq!(task_id(&boundary, 5), format!("{}-5", "a".repeat(39)));
    }

    #[test]
    fn create_changed_files_commit_all_and_remove_lifecycle() {
        let repo = init_repo();
        let wt = create(repo.path(), "fix-bug-1").expect("create worktree");
        assert_eq!(wt.branch, "tierdrop/fix-bug-1");
        assert!(wt.path.exists());
        assert!(wt.path.to_string_lossy().contains("tierdrop-worktrees"));

        // Worktrees live inside .git so the main checkout stays clean.
        assert!(changed_files(repo.path()).unwrap().is_empty());
        assert!(changed_files(&wt.path).unwrap().is_empty());

        // Clean worktree does not create a commit.
        assert!(!commit_all(&wt, "tierdrop: nothing").unwrap());

        // Create nested untracked file, space-named file, and modify tracked file.
        std::fs::create_dir_all(wt.path.join("src/nested")).unwrap();
        std::fs::write(wt.path.join("src/nested/new.rs"), "fn f() {}\n").unwrap();
        std::fs::write(wt.path.join("file with spaces.txt"), "hi\n").unwrap();
        std::fs::write(wt.path.join("README.md"), "updated\n").unwrap();

        let mut files = changed_files(&wt.path).unwrap();
        files.sort();
        assert_eq!(
            files,
            vec![
                PathBuf::from("README.md"),
                PathBuf::from("file with spaces.txt"),
                PathBuf::from("src/nested/new.rs"),
            ]
        );

        // Commit inside worktree only.
        assert!(commit_all(&wt, "tierdrop: update files").unwrap());
        assert!(changed_files(&wt.path).unwrap().is_empty());
        assert_eq!(
            git(&wt.path, &["log", "-1", "--pretty=%s"]),
            "tierdrop: update files"
        );

        // Remove worktree; directory disappears while branch and commit remain.
        remove(repo.path(), &wt).expect("remove worktree");
        assert!(!wt.path.exists());
        let branch_ref = git(repo.path(), &["rev-parse", "--verify", &wt.branch]);
        assert!(!branch_ref.is_empty());
        assert_eq!(
            git(repo.path(), &["log", "-1", "--pretty=%s", &wt.branch]),
            "tierdrop: update files"
        );
        assert!(changed_files(repo.path()).unwrap().is_empty());
    }

    #[test]
    fn create_twice_with_same_id_gets_a_new_branch() {
        let repo = init_repo();
        let first = create(repo.path(), "same-1").expect("first");
        remove(repo.path(), &first).expect("remove keeps the branch");
        let second = create(repo.path(), "same-1").expect("second");
        assert_eq!(second.branch, "tierdrop/same-1-2");
        assert_ne!(first.path, second.path);
    }

    #[test]
    fn changed_files_handles_renames_and_non_repo() {
        let non_repo = TempDir::new().unwrap();
        assert!(matches!(
            changed_files(non_repo.path()),
            Err(GitError::NotARepo(_))
        ));
        assert!(matches!(
            create(non_repo.path(), "x-1"),
            Err(GitError::NotARepo(_))
        ));

        let repo = init_repo();
        git(repo.path(), &["mv", "README.md", "DOCS.md"]);
        assert_eq!(
            changed_files(repo.path()).unwrap(),
            vec![PathBuf::from("DOCS.md")]
        );
    }

    #[test]
    fn commit_all_respects_configured_email_and_falls_back_when_unset() {
        let repo = init_repo();

        // Explicit local identity is preserved.
        git(repo.path(), &["config", "user.name", "Alice"]);
        git(repo.path(), &["config", "user.email", "alice@example.com"]);
        let wt1 = create(repo.path(), "alice-1").unwrap();
        std::fs::write(wt1.path.join("a.txt"), "1\n").unwrap();
        assert!(commit_all(&wt1, "tierdrop: alice").unwrap());
        assert_eq!(
            git(&wt1.path, &["log", "-1", "--pretty=%ae"]),
            "alice@example.com"
        );
        remove(repo.path(), &wt1).unwrap();

        // Empty local user.email simulates missing identity even when global gitconfig exists.
        git(repo.path(), &["config", "user.email", ""]);
        let wt2 = create(repo.path(), "fallback-2").unwrap();
        std::fs::write(wt2.path.join("b.txt"), "2\n").unwrap();
        assert!(commit_all(&wt2, "tierdrop: fallback").unwrap());
        assert_eq!(
            git(&wt2.path, &["log", "-1", "--pretty=%an <%ae>"]),
            "tierdrop <tierdrop@localhost>"
        );
        remove(repo.path(), &wt2).unwrap();
    }
}
