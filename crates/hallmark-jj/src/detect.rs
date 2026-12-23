//! Non-mutating detection of `.jj/` and explicit, consent-gated colocation.
//!
//! Hallmark **never** creates `.jj/` implicitly. Detecting a plain Git repository
//! only produces a [`ColocationPrompt`]; [`convert_to_colocated`] requires a
//! [`ColocationApproval`] issued by that prompt after the user explicitly agrees.

use std::fmt;
use std::path::{Path, PathBuf};

use hallmark_core::{CoreError, Result};

use crate::cli::JjCli;
use crate::version::VersionCheck;

/// Canonicalize `path`, returning a `CoreError::NotFound` when it does not exist.
pub(crate) fn canonical(path: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            CoreError::NotFound {
                kind: "path",
                id: path.display().to_string(),
            }
        } else {
            CoreError::Backend(format!("cannot access {}: {e}", path.display()))
        }
    })
}

/// Render a path with `/` separators for portable domain values (ADR 0002).
pub(crate) fn forward_slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Find the nearest ancestor containing a `.jj` directory (main repo) or `.jj`
/// file (linked jj workspace), without creating anything.
#[must_use]
pub fn find_jj_root(start: &Path) -> Option<PathBuf> {
    let dir = if start.is_file() {
        start.parent()?
    } else {
        start
    };
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(dir)
    };
    abs.ancestors()
        .find(|candidate| candidate.join(".jj").exists())
        .map(Path::to_path_buf)
}

/// Find the nearest ancestor containing `.git`, without creating anything.
#[must_use]
pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    let dir = if start.is_file() {
        start.parent()?
    } else {
        start
    };
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(dir)
    };
    abs.ancestors()
        .find(|candidate| candidate.join(".git").exists())
        .map(Path::to_path_buf)
}

/// User-facing description of what opting in to colocation changes and how to revert.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColocationPrompt {
    /// Git repository root where `.jj/` would be created.
    pub git_root: PathBuf,
    /// Exact argv used if the user approves.
    pub command: Vec<String>,
    /// Explanation of the changes made by opting in.
    pub changes: String,
    /// Explanation of how to undo the conversion.
    pub revert: String,
}

impl ColocationPrompt {
    /// Build the prompt for converting a plain Git repository at `git_root`.
    #[must_use]
    pub fn new(git_root: &Path) -> Self {
        let root = forward_slash(git_root);
        Self {
            git_root: git_root.to_path_buf(),
            command: vec![
                "jj".to_owned(),
                "git".to_owned(),
                "init".to_owned(),
                "--colocate".to_owned(),
                git_root.display().to_string(),
            ],
            changes: format!(
                "Creates a `.jj/` directory in {root} and imports the existing Git history into \
                 jj. Your files, commits and Git branches stay in place; jj snapshots the working \
                 tree automatically and exports bookmarks to Git (`jj git export`). Git's staging \
                 index is bypassed while working in jj. This happens only if you explicitly agree."
            ),
            revert: format!(
                "Run `jj git export` and then delete the `.jj/` directory in {root} \
                 (`rm -rf .jj` on Unix, `rmdir /s .jj` on Windows). Your Git repository, branches \
                 and working-tree files remain intact."
            ),
        }
    }

    /// Full text suitable for a confirmation dialog.
    #[must_use]
    pub fn text(&self) -> String {
        format!(
            "Convert to colocated jj\n\n{}\n\nTo revert:\n{}",
            self.changes, self.revert
        )
    }

    /// Issue an explicit approval token after presenting [`Self::text`] to the user.
    #[must_use]
    pub fn approve(&self) -> ColocationApproval {
        ColocationApproval {
            root: self.git_root.clone(),
        }
    }
}

impl fmt::Display for ColocationPrompt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text())
    }
}

/// Proof that the user explicitly accepted a [`ColocationPrompt`].
///
/// The only constructor is [`ColocationPrompt::approve`], so code cannot create
/// `.jj/` without first having a prompt to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColocationApproval {
    root: PathBuf,
}

impl ColocationApproval {
    /// Root that the user approved converting.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// Result of inspecting a path for jj/Git repositories and version support.
///
/// `inspect` is strictly read-only: it never creates `.jj/` or `.git/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectionReport {
    pub path: PathBuf,
    pub jj_root: Option<PathBuf>,
    pub git_root: Option<PathBuf>,
    pub version: VersionCheck,
    pub colocation_prompt: Option<ColocationPrompt>,
}

impl DetectionReport {
    /// Inspect `path` and its ancestors, plus the `jj` binary version on `PATH`.
    #[must_use]
    pub fn inspect(path: &Path) -> Self {
        let path = canonical(path).unwrap_or_else(|_| path.to_path_buf());
        let jj_root = find_jj_root(&path);
        let git_root = find_git_root(&path);
        let version = VersionCheck::detect();
        let prompt_root = git_root.as_deref().filter(|_| jj_root.is_none());
        let colocation_prompt = prompt_root.map(ColocationPrompt::new);
        Self {
            path,
            jj_root,
            git_root,
            version,
            colocation_prompt,
        }
    }

    /// Whether an existing `.jj/` was found at or above the inspected path.
    pub const fn is_jj(&self) -> bool {
        self.jj_root.is_some()
    }

    /// Whether the inspected path is a plain Git repo that can be offered colocation.
    pub const fn can_offer_colocation(&self) -> bool {
        self.jj_root.is_none() && self.git_root.is_some() && self.version.is_supported()
    }
}

/// Convert a plain Git repository at `root` to a colocated jj repository.
///
/// Requires both a supported `jj` binary and an explicit [`ColocationApproval`]
/// derived from a [`ColocationPrompt`]. Returns the jj workspace root.
pub fn convert_to_colocated(
    cli: &JjCli,
    root: &Path,
    approval: &ColocationApproval,
) -> Result<PathBuf> {
    cli.require_version()?;
    let root = canonical(root)?;
    if approval.root() != root {
        return Err(CoreError::Backend(
            "colocation approval does not match the requested repository".to_owned(),
        ));
    }
    if find_jj_root(&root).is_some() {
        return Err(CoreError::Backend(
            "a .jj/ directory already exists; no conversion needed".to_owned(),
        ));
    }
    if find_git_root(&root).as_deref() != Some(root.as_path()) {
        return Err(CoreError::Backend(format!(
            "{} is not the root of a Git repository",
            root.display()
        )));
    }
    let arg = root.display().to_string();
    cli.write(&root, &["git", "init", "--colocate", &arg])?;
    find_jj_root(&root).ok_or_else(|| {
        CoreError::Backend(format!(
            "jj git init --colocate did not create .jj/ in {}",
            root.display()
        ))
    })
}

/// Initialize a new colocated jj + Git repository at `path`.
///
/// The caller (`VcsBackend::init`) is responsible for obtaining user consent; this
/// function never guesses an existing Git repo or silently converts one.
pub fn init_colocated(cli: &JjCli, path: &Path) -> Result<PathBuf> {
    cli.require_version()?;
    if path.exists()
        && canonical(path)?
            .read_dir()
            .is_ok_and(|mut it| it.next().is_some())
    {
        return Err(CoreError::Backend(format!(
            "{} is not empty; use convert_to_colocated with explicit consent instead",
            path.display()
        )));
    }
    std::fs::create_dir_all(path)
        .map_err(|e| CoreError::Backend(format!("cannot create {}: {e}", path.display())))?;
    let root = canonical(path)?;
    let arg = root.display().to_string();
    cli.write(&root, &["git", "init", "--colocate", &arg])?;
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_explains_changes_revert_and_argv() {
        let prompt = ColocationPrompt::new(Path::new("/tmp/demo"));
        let text = prompt.text();
        assert!(text.contains("Convert to colocated jj"));
        assert!(text.contains(".jj/"));
        assert!(text.contains("jj git export"));
        assert!(text.contains("revert"));
        assert_eq!(
            prompt.command,
            vec![
                "jj",
                "git",
                "init",
                "--colocate",
                &Path::new("/tmp/demo").display().to_string()
            ]
        );
        assert_eq!(prompt.approve().root(), Path::new("/tmp/demo"));
    }

    #[test]
    fn find_roots_does_not_create_directories() {
        let temp = hallmark_test::git::GitFixture::new().unwrap();
        let plain = temp.init("plain").unwrap();
        assert_eq!(
            find_git_root(plain.path()),
            Some(plain.path().to_path_buf())
        );
        assert_eq!(find_jj_root(plain.path()), None);
        let report = DetectionReport::inspect(plain.path());
        assert!(!report.is_jj());
        assert!(!report.colocation_prompt.as_ref().unwrap().text().is_empty());
        assert!(!plain.path().join(".jj").exists());
    }
}
