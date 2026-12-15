//! Minimal `which`-style executable lookup (no dependencies, no network).

use std::path::{Path, PathBuf};

/// Find `binary` in the directories of the given `PATH`-style string.
pub fn find_in(binary: &str, path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    std::env::split_paths(path_var)
        .map(|dir| dir.join(binary))
        .find(|candidate| is_executable(candidate))
}

/// Find `binary` on the current process `PATH`.
pub fn which(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    find_in(binary, &path_var)
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.is_file()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn finds_sh_and_misses_garbage() {
        let path = OsString::from("/bin:/usr/bin");
        assert!(find_in("sh", &path).is_some());
        assert!(find_in("definitely-not-a-real-binary-xyz", &path).is_none());
    }
}
