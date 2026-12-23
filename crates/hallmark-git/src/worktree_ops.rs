//! Worktree dashboard operations: enriched listing, creation and safe removal.
//!
//! Wraps `git worktree list|add|remove|prune` through the bounded [`ProcessPool`] and
//! enriches each [`Worktree`] with dirty status, checked-out branch, repository name and
//! any linked PR or task reference (inferred from the branch name or explicitly registered
//! in `<git-dir>/hallmark-worktrees.json`).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use hallmark_core::{VcsCapability, Worktree, WorktreeStatus};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::backend::GitBackend;
use crate::detect::{require_git_capability, safe_name};
use crate::error::GitError;
use crate::process::CommandSpec;
use crate::rebase_ops::git_dir;
use crate::repos::parse_worktree_list;

/// Result alias for worktree operations.
pub type Result<T> = std::result::Result<T, WorktreeError>;

/// Errors produced by worktree dashboard operations.
#[derive(Debug, Error)]
pub enum WorktreeError {
    /// Removing the main worktree is not allowed.
    #[error("cannot remove the main worktree")]
    MainWorktree,

    /// Removal refused while unsaved work exists, unless explicitly confirmed.
    #[error(
        "worktree {path} has {count} unsaved change(s): {preview}; confirm force removal to discard them"
    )]
    UnsavedWork {
        path: String,
        count: usize,
        preview: String,
    },

    /// Target path or branch name is invalid or already in use.
    #[error("invalid worktree request: {0}")]
    InvalidRequest(String),

    /// Worktree was not found in this repository.
    #[error("worktree not found: {0}")]
    NotFound(String),

    /// Underlying `git` failure.
    #[error(transparent)]
    Git(#[from] GitError),

    /// Filesystem or JSON failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// Capability guard failure.
    #[error(transparent)]
    Core(#[from] hallmark_core::CoreError),

    /// JSON serialization failure.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl From<WorktreeError> for GitError {
    fn from(err: WorktreeError) -> Self {
        match err {
            WorktreeError::Git(git) => git,
            other => GitError::backend(other.to_string()),
        }
    }
}

/// Explicit confirmation to discard unsaved work when removing a worktree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorktreeRemovalApproval {
    #[default]
    Refuse,
    Confirmed,
}

/// Optional explicit PR/task association stored per worktree path.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeLink {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
}

/// One row of the worktree dashboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeRow {
    pub worktree: Worktree,
    /// Directory name of the worktree path.
    pub repo: String,
    /// Short branch name (or `"detached"`).
    pub branch: String,
    /// Abbreviated `HEAD` OID, when available.
    pub head: String,
    /// Number of staged/unstaged tracked files changed.
    pub dirty_files: usize,
    /// Plain-language status (`"clean"`, `"2 changed files"`, `"locked"`, `"prunable"`).
    pub status: String,
    pub dirty: bool,
    pub linked_pr: Option<u64>,
    pub task: Option<String>,
}

impl WorktreeRow {
    /// True when force removal would discard unsaved tracked changes.
    #[must_use]
    pub const fn has_unsaved_work(&self) -> bool {
        self.dirty_files > 0
    }
}

/// Infer a linked PR number or task identifier from a branch name.
///
/// Recognises `pr/123`, `pr-123`, `pull/123`, `gh-123`, `review/123`, `task/ABC-42`,
/// and `ABC-42-<slug>` ticket prefixes.
#[must_use]
pub fn parse_pr_or_task(branch: &str) -> (Option<u64>, Option<String>) {
    let lower = branch.to_ascii_lowercase();
    for prefix in ["pr/", "pull/", "review/", "pr-", "gh-"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let number: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(pr) = number.parse::<u64>() {
                return (Some(pr), None);
            }
        }
    }
    if let Some(rest) = lower.strip_prefix("task/") {
        let task: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        if !task.is_empty() {
            return (None, Some(task.to_ascii_uppercase()));
        }
    }
    // Uppercase ticket prefix at the start of the branch, e.g. `ABC-42-fix-login`.
    let upper: String = branch
        .chars()
        .take_while(|c| c.is_ascii_uppercase())
        .collect();
    if upper.len() >= 2 {
        let rest = branch[upper.len()..].trim_start_matches('-');
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return (None, Some(format!("{upper}-{digits}")));
        }
    }
    (None, None)
}

/// Load explicit worktree links from `<git-dir>/hallmark-worktrees.json`.
#[must_use]
pub fn load_links(git_dir: &Path) -> BTreeMap<String, WorktreeLink> {
    let Ok(text) = fs::read_to_string(git_dir.join("hallmark-worktrees.json")) else {
        return BTreeMap::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// Register an explicit PR/task link for one worktree path.
pub fn save_link(git_dir: &Path, path: &str, link: WorktreeLink) -> Result<()> {
    let mut links = load_links(git_dir);
    links.insert(path.to_owned(), link);
    fs::write(
        git_dir.join("hallmark-worktrees.json"),
        serde_json::to_string_pretty(&links)?,
    )?;
    Ok(())
}

/// Normalize a path for `git` CLI arguments on all platforms.
#[must_use]
pub fn clean_git_path(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    text.strip_prefix("//?/").unwrap_or(&text).to_owned()
}

/// Compare two worktree paths across symlinks (`/var` → `/private/var`) and Windows 8.3 names.
fn same_worktree_path(a: &str, b: &Path) -> bool {
    if a == clean_git_path(b) || Path::new(a) == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (Path::new(a).canonicalize(), b.canonicalize()) {
        return ca == cb;
    }
    false
}

/// Remove the explicit link entry for `path`, if any.
pub fn remove_link(git_dir: &Path, path: &str) -> Result<()> {
    let mut links = load_links(git_dir);
    if links.remove(path).is_some() {
        fs::write(
            git_dir.join("hallmark-worktrees.json"),
            serde_json::to_string_pretty(&links)?,
        )?;
    }
    Ok(())
}

/// List all worktrees with status, branch and linked PR/task information.
pub async fn list_worktrees(
    pool: &crate::ProcessPool,
    root: &Path,
) -> Result<(Vec<WorktreeRow>, PathBuf)> {
    require_git_capability(VcsCapability::Worktrees)?;
    let git_dir = git_dir(pool, root).await.map_err(GitError::from)?;
    let out = pool
        .submit(CommandSpec::git(["worktree", "list", "--porcelain"], root)?)?
        .await?;
    let worktrees = parse_worktree_list(&out, &git_dir);
    let links = load_links(&git_dir);
    let mut rows = Vec::with_capacity(worktrees.len());
    for worktree in worktrees {
        let path = PathBuf::from(&worktree.path);
        let branch = worktree
            .head
            .as_ref()
            .map(|r| r.0.strip_prefix("refs/heads/").unwrap_or(&r.0).to_owned())
            .unwrap_or_else(|| "detached".to_owned());
        let (dirty_files, head) = if path.is_dir() {
            let status = pool
                .git(["status", "--porcelain", "-uall"], &path)
                .await
                .map(|o| {
                    o.stdout_utf8()
                        .lines()
                        .filter(|line| !line.trim().is_empty())
                        .count()
                })
                .unwrap_or(0);
            let head = pool
                .git(["rev-parse", "--short", "HEAD"], &path)
                .await
                .map(|o| o.stdout_trimmed())
                .unwrap_or_default();
            (status, head)
        } else {
            (0, String::new())
        };
        let link = links.get(&worktree.path);
        let (inferred_pr, inferred_task) = parse_pr_or_task(&branch);
        let status = match worktree.status {
            WorktreeStatus::Locked => "locked",
            WorktreeStatus::Prunable => "prunable",
            WorktreeStatus::Missing => "missing",
            WorktreeStatus::Active if dirty_files > 0 => {
                if dirty_files == 1 {
                    "1 changed file"
                } else {
                    "changed files"
                }
            }
            WorktreeStatus::Active => "clean",
        };
        rows.push(WorktreeRow {
            repo: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| worktree.path.clone()),
            worktree,
            branch,
            head,
            dirty: dirty_files > 0,
            dirty_files,
            status: if dirty_files > 1 {
                format!("{dirty_files} changed files")
            } else {
                status.to_owned()
            },
            linked_pr: link.and_then(|l| l.pr).or(inferred_pr),
            task: link.and_then(|l| l.task.clone()).or(inferred_task),
        });
    }
    Ok((rows, git_dir))
}

/// Validate removal safety before invoking `git worktree remove`.
pub fn check_removal_safe(row: &WorktreeRow, approval: WorktreeRemovalApproval) -> Result<()> {
    if row.worktree.is_main {
        return Err(WorktreeError::MainWorktree);
    }
    if row.has_unsaved_work() && approval != WorktreeRemovalApproval::Confirmed {
        return Err(WorktreeError::UnsavedWork {
            path: row.worktree.path.clone(),
            count: row.dirty_files,
            preview: "unsaved tracked changes".to_owned(),
        });
    }
    Ok(())
}

/// Create a linked worktree at `path` for `branch` (new or existing), optionally at `start`.
pub async fn create_worktree(
    pool: &crate::ProcessPool,
    root: &Path,
    path: &Path,
    branch: &str,
    start: Option<&str>,
    create_branch: bool,
) -> Result<WorktreeRow> {
    require_git_capability(VcsCapability::Worktrees)?;
    // Pass forward-slash paths to `git` so Windows joins never mix `/` and `\`, and strip
    // Rust's `\\?\` verbatim prefix (Git for Windows does not accept `//?/C:/...` paths).
    let normalized = clean_git_path(path);
    let path = PathBuf::from(&normalized);
    if path.exists() {
        return Err(WorktreeError::InvalidRequest(format!(
            "path {} already exists",
            path.display()
        )));
    }
    if create_branch {
        safe_name(branch).map_err(|e| WorktreeError::InvalidRequest(e.to_string()))?;
    } else if branch.is_empty()
        || branch.starts_with('-')
        || branch.contains(['\0', ' ', '~', '^', ':', '?', '*', '['])
    {
        return Err(WorktreeError::InvalidRequest(format!(
            "invalid branch name {branch:?}"
        )));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut args: Vec<OsString> = vec!["worktree".into(), "add".into(), "-q".into()];
    if create_branch {
        args.push("-b".into());
        args.push(branch.into());
    }
    args.push(normalized.clone().into());
    if create_branch {
        if let Some(start) = start {
            args.push(start.into());
        }
    } else {
        args.push(branch.into());
    }
    pool.submit(CommandSpec::new(crate::detect::ensure_git()?, args, root))?
        .await?;

    let (rows, _) = list_worktrees(pool, root).await?;
    rows.into_iter()
        .find(|row| {
            same_worktree_path(&row.worktree.path, &path) || (create_branch && row.branch == branch)
        })
        .ok_or(WorktreeError::NotFound(normalized))
}

/// Remove a linked worktree, refusing unsaved work unless `approval` is confirmed.
pub async fn remove_worktree(
    pool: &crate::ProcessPool,
    root: &Path,
    path: &Path,
    approval: WorktreeRemovalApproval,
) -> Result<String> {
    require_git_capability(VcsCapability::Worktrees)?;
    let (rows, git_dir) = list_worktrees(pool, root).await?;
    let normalized = clean_git_path(path);
    let row = rows
        .iter()
        .find(|row| same_worktree_path(&row.worktree.path, path))
        .ok_or_else(|| WorktreeError::NotFound(normalized.clone()))?;
    check_removal_safe(row, approval)?;

    let missing = matches!(
        row.worktree.status,
        WorktreeStatus::Prunable | WorktreeStatus::Missing
    );
    if missing {
        pool.git(["worktree", "prune"], root).await?;
        return Ok(format!("Pruned stale worktree {}", row.repo));
    }
    let mut args = vec!["worktree".to_owned(), "remove".to_owned()];
    if row.has_unsaved_work() && approval == WorktreeRemovalApproval::Confirmed {
        args.push("--force".to_owned());
    }
    args.push(row.worktree.path.clone());
    pool.git(args, root).await?;
    remove_link(&git_dir, &row.worktree.path)?;
    Ok(format!("Removed worktree {}", row.repo))
}

impl GitBackend {
    /// Enriched worktree dashboard rows for a registered repository.
    pub async fn worktree_rows(
        &self,
        repo: &hallmark_core::RepoId,
    ) -> Result<(Vec<WorktreeRow>, PathBuf)> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        list_worktrees(self.pool(), &root).await
    }

    /// Create a linked worktree for a registered repository.
    pub async fn add_worktree(
        &self,
        repo: &hallmark_core::RepoId,
        path: &Path,
        branch: &str,
        start: Option<&str>,
        create_branch: bool,
    ) -> Result<WorktreeRow> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        create_worktree(self.pool(), &root, path, branch, start, create_branch).await
    }

    /// Remove a linked worktree from a registered repository.
    pub async fn remove_dashboard_worktree(
        &self,
        repo: &hallmark_core::RepoId,
        path: &Path,
        approval: WorktreeRemovalApproval,
    ) -> Result<String> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        remove_worktree(self.pool(), &root, path, approval).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pr_and_task_links_from_branch_names() {
        assert_eq!(parse_pr_or_task("pr/123-fix"), (Some(123), None));
        assert_eq!(parse_pr_or_task("gh-42"), (Some(42), None));
        assert_eq!(parse_pr_or_task("review/7"), (Some(7), None));
        assert_eq!(
            parse_pr_or_task("task/ABC-9"),
            (None, Some("ABC-9".to_owned()))
        );
        assert_eq!(
            parse_pr_or_task("ABC-42-fix-login"),
            (None, Some("ABC-42".to_owned()))
        );
        assert_eq!(parse_pr_or_task("main"), (None, None));
    }

    #[test]
    fn removal_safety_refuses_main_and_unsaved_work() {
        let mut row = WorktreeRow {
            worktree: Worktree {
                id: hallmark_core::WorktreeId("a".to_owned()),
                path: "/tmp/a".to_owned(),
                head: None,
                working_copy: None,
                status: WorktreeStatus::Active,
                is_main: true,
            },
            repo: "a".to_owned(),
            branch: "main".to_owned(),
            head: "abc".to_owned(),
            dirty_files: 0,
            status: "clean".to_owned(),
            dirty: false,
            linked_pr: None,
            task: None,
        };
        assert!(matches!(
            check_removal_safe(&row, WorktreeRemovalApproval::Confirmed),
            Err(WorktreeError::MainWorktree)
        ));
        row.worktree.is_main = false;
        row.dirty_files = 2;
        assert!(matches!(
            check_removal_safe(&row, WorktreeRemovalApproval::Refuse),
            Err(WorktreeError::UnsavedWork { count: 2, .. })
        ));
        assert!(check_removal_safe(&row, WorktreeRemovalApproval::Confirmed).is_ok());
    }
}
