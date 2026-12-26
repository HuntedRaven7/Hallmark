//! Cross-platform path normalization and stable repository identifiers.

use std::path::{Path, PathBuf};

/// Canonicalize `path` if it exists, falling back to an absolute lexical path.
pub fn canonical(path: &Path) -> PathBuf {
    match path.canonicalize() {
        Ok(canonical) => canonical,
        Err(_) => {
            if path.is_absolute() {
                normalize(path)
            } else {
                std::env::current_dir()
                    .map_or_else(|_| normalize(path), |cwd| normalize(&cwd.join(path)))
            }
        }
    }
}

/// Render `path` as a `/`-separated UTF-8 string.
#[must_use]
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Forward-slash separated string form of a path, for domain types and fixtures.
///
/// Rust's `\\?\` verbatim prefix on Windows is stripped so Git for Windows never receives
/// `//?/C:/...` path arguments (see `worktree_ops::clean_git_path`).
#[must_use]
pub fn slash_string(path: &Path) -> String {
    let text = normalize(path).to_string_lossy().replace('\\', "/");
    text.strip_prefix("//?/").unwrap_or(&text).to_owned()
}

/// Stable, platform-independent 64-bit FNV-1a hash of a normalized path.
#[must_use]
pub fn fnv1a(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Stable identifier for a repository root (used as `RepoId` and `WorktreeId`).
#[must_use]
pub fn repo_key(path: &Path) -> String {
    let mut text = slash_string(&canonical(path));
    if cfg!(windows) {
        text.make_ascii_lowercase();
    }
    format!("git:{:016x}", fnv1a(&text))
}

/// Validate a repo-relative `/`-separated path for use with `git` pathspecs.
pub fn validate_rel_path(path: &str) -> crate::error::Result<String> {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') {
        return Err(crate::error::GitError::backend(format!(
            "invalid repo-relative path: {path}"
        )));
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part == ".git"
            || part.starts_with('-')
            || part.contains('\0')
        {
            return Err(crate::error::GitError::backend(format!(
                "invalid repo-relative path: {path}"
            )));
        }
        parts.push(part);
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_key_is_stable_and_distinct() {
        let a = repo_key(Path::new("/tmp/hallmark/example"));
        let b = repo_key(Path::new("/tmp/hallmark/example/"));
        let c = repo_key(Path::new("/tmp/hallmark/other"));
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with("git:"));
    }

    #[test]
    fn slash_string_uses_forward_slashes() {
        assert_eq!(slash_string(Path::new("a/b/c")), "a/b/c");
    }

    #[test]
    fn validate_rel_path_rejects_traversal() {
        assert_eq!(validate_rel_path("src/lib.rs").unwrap(), "src/lib.rs");
        assert!(validate_rel_path("../secret").is_err());
        assert!(validate_rel_path(".git/config").is_err());
        assert!(validate_rel_path("-f").is_err());
        assert!(validate_rel_path("").is_err());
    }
}
