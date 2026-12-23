//! `VcsBackend` implementation for jj, plus jj-specific read/write helpers.
//!
//! Reads use jj's `--no-graph -T json(...)` templates and `jj diff --git`; colocated
//! Git metadata (remotes, HEAD) is read in-process with `gix`. All writes go through
//! explicit-argv `jj` CLI commands serialized by [`crate::cli::JjCli`].

use std::fs;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use hallmark_core::{
    Author, Bookmark, Branch, CapabilitySet, Change, ChangeId, ChangeKind, ChangeStatus, CommitId,
    Conflict, ConflictResolution, CoreError, Diff, HunkSelection, Operation, OperationId,
    OperationKind, RefName, Repo, RepoId, Result, VcsBackend, VcsCapabilities, VcsCapability,
    VcsKind, Worktree, WorktreeId, WorktreeStatus, require_vcs,
};
use serde::Deserialize;

use crate::cli::JjCli;
use crate::conflict;
use crate::detect::{self, ColocationApproval, DetectionReport};
use crate::diff::{DiffEntry, parse_git_diff};
use crate::gix_reads;
use crate::template;
use crate::version::VersionCheck;

/// Opt-in Jujutsu backend.
///
/// Create with [`Self::new`] to enforce the minimum `jj` version up front, or with
/// [`Self::default`] for lazy version checking (used by [`Self::detect`], which
/// returns `Ok(None)` on plain Git repos without requiring `jj` at all).
#[derive(Clone, Debug, Default)]
pub struct JjBackend {
    cli: JjCli,
}

impl JjBackend {
    /// Construct a backend and immediately enforce the minimum `jj` version.
    pub fn new() -> Result<Self> {
        let backend = Self::default();
        backend.cli.require_version()?;
        Ok(backend)
    }

    /// The detected `jj` binary version.
    pub fn version(&self) -> &VersionCheck {
        self.cli.version()
    }

    /// Shared CLI runner (useful for diagnostics and conformance setup).
    pub fn cli(&self) -> &JjCli {
        &self.cli
    }

    /// Inspect `path` without creating anything, including the opt-in colocation offer.
    #[must_use]
    pub fn inspect(&self, path: &Path) -> DetectionReport {
        DetectionReport::inspect(path)
    }

    /// Convert a plain Git repository to colocated jj after explicit user approval.
    pub async fn convert_to_colocated(
        &self,
        path: &Path,
        approval: &ColocationApproval,
    ) -> Result<Repo> {
        let root = detect::convert_to_colocated(&self.cli, path, approval)?;
        self.repo_from_root(&root)
    }

    fn require_version(&self) -> Result<()> {
        self.cli.require_version().map(|_| ())
    }

    /// Resolve a [`RepoId`] to an existing jj workspace root.
    fn root_of(&self, repo: &RepoId) -> Result<PathBuf> {
        let path = Path::new(repo.as_str());
        let root = detect::find_jj_root(path).ok_or_else(|| CoreError::NotFound {
            kind: "repository",
            id: repo.as_str().to_owned(),
        })?;
        detect::canonical(&root)
    }

    fn repo_from_root(&self, root: &Path) -> Result<Repo> {
        let colocated = root.join(".jj").is_dir() && root.join(".git").exists();
        let (remotes, head) = if let Some(info) = gix_reads::read_gix(root) {
            (info.remotes, info.head)
        } else {
            (gix_reads::read_remotes_via_jj(&self.cli, root), None)
        };
        Ok(Repo {
            id: RepoId::new(detect::forward_slash(root)),
            name: root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "jj-repo".to_owned()),
            root: detect::forward_slash(root),
            kind: VcsKind::Jj,
            remotes,
            head,
            colocated,
            worktree: Some(WorktreeId::new("default")),
        })
    }

    fn check_rev(rev: &str) -> Result<&str> {
        let rev = if rev.is_empty() { "@" } else { rev };
        if rev.starts_with('-') || rev.contains('\0') || rev.contains('\n') {
            return Err(CoreError::Backend(format!(
                "invalid jj revision expression: {rev}"
            )));
        }
        Ok(rev)
    }

    fn log_rows(
        &self,
        root: &Path,
        revset: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<LogRow>> {
        let mut args = vec!["log", "--no-graph", "-T", template::LOG];
        let rev_arg;
        if let Some(revset) = revset {
            rev_arg = Self::check_rev(revset)?.to_owned();
            args.push("-r");
            args.push(&rev_arg);
        }
        let limit_arg;
        if let Some(limit) = limit {
            limit_arg = limit.to_string();
            args.push("-n");
            args.push(&limit_arg);
        }
        let mut rows: Vec<LogRow> = self.cli.json_lines(root, &args)?;
        rows.retain(|row| !row.root);
        Ok(rows)
    }

    /// Update the description of the working-copy change (`jj describe -m`).
    pub async fn describe(&self, repo: &RepoId, message: &str) -> Result<Change> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        self.cli.write(&root, &["describe", "-m", message])?;
        self.change(repo, &ChangeId::new("@")).await
    }

    /// Create a new empty working-copy change on top of `@` (`jj new`).
    pub async fn new_change(&self, repo: &RepoId, message: Option<&str>) -> Result<Change> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        match message {
            Some(msg) => self.cli.write(&root, &["new", "-m", msg])?,
            None => self.cli.write(&root, &["new"])?,
        };
        self.change(repo, &ChangeId::new("@")).await
    }

    /// Restore working-copy paths from their parents (`jj restore -- <paths>`).
    /// With an empty path list, restores all paths.
    pub async fn restore(&self, repo: &RepoId, paths: &[String]) -> Result<Change> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        let mut args = vec!["restore"];
        let safe: Vec<String> = paths
            .iter()
            .map(|p| conflict::safe_relative_path(p).map(str::to_owned))
            .collect::<Result<_>>()?;
        if !safe.is_empty() {
            args.push("--");
        }
        let refs: Vec<&str> = safe.iter().map(String::as_str).collect();
        args.extend(refs);
        self.cli.write(&root, &args)?;
        self.change(repo, &ChangeId::new("@")).await
    }

    /// Export jj bookmarks to the colocated Git repository (`jj git export`).
    pub async fn git_export(&self, repo: &RepoId) -> Result<()> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        self.cli.write(&root, &["git", "export"])?;
        Ok(())
    }

    /// Create a bookmark at `rev` (defaults to `@`).
    pub async fn create_bookmark(
        &self,
        repo: &RepoId,
        name: &str,
        rev: Option<&str>,
    ) -> Result<Bookmark> {
        self.require_version()?;
        check_bookmark_name(name)?;
        let root = self.root_of(repo)?;
        let mut args = vec!["bookmark", "create", name];
        let rev_arg;
        if let Some(rev) = rev {
            rev_arg = Self::check_rev(rev)?.to_owned();
            args.push("-r");
            args.push(&rev_arg);
        }
        self.cli.write(&root, &args)?;
        self.bookmarks(repo)
            .await?
            .into_iter()
            .find(|b| b.name == name && b.remote.is_none())
            .ok_or_else(|| CoreError::NotFound {
                kind: "bookmark",
                id: name.to_owned(),
            })
    }

    /// Move an existing local bookmark to `rev`.
    pub async fn move_bookmark(&self, repo: &RepoId, name: &str, rev: &str) -> Result<()> {
        self.require_version()?;
        check_bookmark_name(name)?;
        let root = self.root_of(repo)?;
        let rev = Self::check_rev(rev)?.to_owned();
        self.cli
            .write(&root, &["bookmark", "move", name, "-r", &rev])?;
        Ok(())
    }

    /// Delete a local bookmark.
    pub async fn delete_bookmark(&self, repo: &RepoId, name: &str) -> Result<()> {
        self.require_version()?;
        check_bookmark_name(name)?;
        let root = self.root_of(repo)?;
        self.cli.write(&root, &["bookmark", "delete", name])?;
        Ok(())
    }
}

fn check_bookmark_name(name: &str) -> Result<()> {
    if name.is_empty() || name.starts_with('-') || name.contains(char::is_whitespace) {
        return Err(CoreError::Backend(format!("invalid bookmark name: {name}")));
    }
    Ok(())
}

#[async_trait]
impl VcsBackend for JjBackend {
    fn name(&self) -> &'static str {
        "jj"
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::vcs(VcsCapabilities::jj())
    }

    async fn detect(&self, path: &Path) -> Result<Option<Repo>> {
        let Some(root) = detect::find_jj_root(path) else {
            return Ok(None);
        };
        self.require_version()?;
        let root = detect::canonical(&root)?;
        Ok(Some(self.repo_from_root(&root)?))
    }

    async fn open(&self, path: &Path) -> Result<Repo> {
        self.require_version()?;
        let root = detect::find_jj_root(path).ok_or_else(|| CoreError::NotFound {
            kind: "repository",
            id: path.display().to_string(),
        })?;
        let root = detect::canonical(&root)?;
        self.repo_from_root(&root)
    }

    async fn init(&self, path: &Path) -> Result<Repo> {
        self.require_version()?;
        let root = detect::init_colocated(&self.cli, path)?;
        self.repo_from_root(&root)
    }

    async fn refresh(&self, repo: &RepoId) -> Result<Repo> {
        let root = self.root_of(repo)?;
        self.require_version()?;
        self.repo_from_root(&root)
    }

    async fn worktrees(&self, repo: &RepoId) -> Result<Vec<Worktree>> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        let rows: Vec<WorkspaceRow> = self
            .cli
            .json_lines(&root, &["workspace", "list", "-T", template::WORKSPACE])?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let path = if row.root.is_empty() {
                detect::forward_slash(&root)
            } else {
                row.root.replace('\\', "/")
            };
            out.push(Worktree {
                id: WorktreeId::new(row.name),
                path,
                head: None,
                working_copy: Some(ChangeId::new(row.change_id)),
                status: WorktreeStatus::Active,
                is_main: row.current,
            });
        }
        Ok(out)
    }

    async fn change(&self, repo: &RepoId, id: &ChangeId) -> Result<Change> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        let rev = Self::check_rev(id.as_str())?.to_owned();
        let row = self
            .log_rows(&root, Some(&rev), Some(1))?
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::NotFound {
                kind: "change",
                id: id.as_str().to_owned(),
            })?;
        let diff = self.diff(repo, id).await?;
        let all_bookmarks = self.bookmarks(repo).await.unwrap_or_default();
        let bookmarks = all_bookmarks
            .into_iter()
            .filter(|b| {
                b.target
                    .as_ref()
                    .is_some_and(|t| t.as_str() == row.commit_id)
                    || row.bookmarks.iter().any(|name| name == &b.name)
            })
            .collect();
        let status = if row.conflict {
            ChangeStatus::Conflicted
        } else if row.empty {
            ChangeStatus::Empty
        } else if row.working_copy {
            ChangeStatus::Modified
        } else {
            ChangeStatus::Clean
        };
        let author = if row.author_name.is_empty() && row.author_email.is_empty() {
            None
        } else {
            Some(Author {
                name: row.author_name,
                email: row.author_email,
            })
        };
        Ok(Change {
            id: ChangeId::new(row.change_id),
            commit_id: Some(CommitId::new(row.commit_id)),
            parents: row.parents.into_iter().map(CommitId::new).collect(),
            kind: if row.working_copy {
                ChangeKind::WorkingCopy
            } else {
                ChangeKind::Commit
            },
            status,
            title: row
                .description
                .lines()
                .next()
                .unwrap_or_default()
                .to_owned(),
            description: row.description,
            author,
            timestamp: Some(
                row.committer_timestamp
                    .parse::<i64>()
                    .or_else(|_| row.author_timestamp.parse::<i64>())
                    .unwrap_or(0),
            ),
            bookmarks,
            branches: Vec::new(),
            diff,
            is_working_copy: row.working_copy,
            has_conflicts: row.conflict,
        })
    }

    async fn diff(&self, repo: &RepoId, id: &ChangeId) -> Result<Diff> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        let rev = Self::check_rev(id.as_str())?.to_owned();
        let raw = self.cli.output(&root, &["diff", "--git", "-r", &rev])?;
        let entries: Vec<DiffEntry> = self
            .cli
            .json_lines(&root, &["diff", "-T", template::DIFF_ENTRY, "-r", &rev])?;
        parse_git_diff(&raw, &entries)
    }

    async fn branches(&self, _repo: &RepoId) -> Result<Vec<Branch>> {
        // jj uses bookmarks, not Git-style branches (VcsCapabilities::jj().branches == false).
        Ok(Vec::new())
    }

    async fn bookmarks(&self, repo: &RepoId) -> Result<Vec<Bookmark>> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        let rows: Vec<BookmarkRow> = self
            .cli
            .json_lines(&root, &["bookmark", "list", "-a", "-T", template::BOOKMARK])?;
        let mut out = Vec::new();
        for row in &rows {
            if !row.present || row.remote.as_deref() == Some("git") {
                // `git` is the internal remote of a colocated repo, not a user remote.
                continue;
            }
            let is_tracked = if row.remote.is_some() {
                row.tracked
            } else {
                rows.iter().any(|other| {
                    other.remote.is_some()
                        && other.name == row.name
                        && other.tracked
                        && other.present
                })
            };
            let bookmark = Bookmark {
                name: row.name.clone(),
                target: if row.target.is_empty() {
                    None
                } else {
                    Some(CommitId::new(row.target.clone()))
                },
                remote: row.remote.clone(),
                is_tracked,
            };
            if !out.contains(&bookmark) {
                out.push(bookmark);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name).then(a.remote.cmp(&b.remote)));
        Ok(out)
    }

    async fn operations(&self, repo: &RepoId, limit: usize) -> Result<Vec<Operation>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.require_version()?;
        let root = self.root_of(repo)?;
        // Fetch one extra entry to account for the synthetic root operation we filter out.
        let limit_arg = (limit + 1).to_string();
        // `--at-op=@ --ignore-working-copy` avoids creating a snapshot operation just to read the op log.
        let rows: Vec<OperationRow> = self.cli.json_lines(
            &root,
            &[
                "op",
                "log",
                "--at-op=@",
                "--ignore-working-copy",
                "--no-graph",
                "-n",
                &limit_arg,
                "-T",
                template::OP_LOG,
            ],
        )?;
        Ok(rows
            .into_iter()
            .filter(|row| !row.id.bytes().all(|b| b == b'0'))
            .map(map_operation)
            .collect())
    }

    async fn conflicts(&self, repo: &RepoId, id: &ChangeId) -> Result<Vec<Conflict>> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        let rev = Self::check_rev(id.as_str())?.to_owned();
        conflict::conflicts_in_rev(&self.cli, &root, &rev, id)
    }

    async fn stage_hunks(&self, _repo: &RepoId, _hunks: &[HunkSelection]) -> Result<()> {
        require_vcs(
            self.name(),
            self.capabilities(),
            &[VcsCapability::PartialStaging],
        )
    }

    async fn unstage_hunks(&self, _repo: &RepoId, _hunks: &[HunkSelection]) -> Result<()> {
        require_vcs(
            self.name(),
            self.capabilities(),
            &[VcsCapability::PartialStaging],
        )
    }

    async fn commit(&self, repo: &RepoId, message: &str) -> Result<Change> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        self.cli.write(&root, &["commit", "-m", message])?;
        // After `jj commit`, the parent of the fresh working-copy commit is the
        // change that was just described and committed.
        self.change(repo, &ChangeId::new("@-")).await
    }

    async fn undo(&self, repo: &RepoId, op: Option<&OperationId>) -> Result<Operation> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        match op {
            Some(id) => {
                let id = Self::check_rev(id.as_str())?.to_owned();
                self.cli.write(&root, &["op", "restore", &id])?;
            }
            None => {
                self.cli.write(&root, &["undo"])?;
            }
        }
        self.operations(repo, 1)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::Backend("jj undo did not create an operation".to_owned()))
    }

    async fn resolve_conflict(
        &self,
        repo: &RepoId,
        conflict: &Conflict,
        resolution: ConflictResolution,
    ) -> Result<()> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        let path = conflict::safe_relative_path(&conflict.path)?;
        match resolution {
            ConflictResolution::Ours | ConflictResolution::Theirs => {
                let tool = if resolution == ConflictResolution::Ours {
                    ":ours"
                } else {
                    ":theirs"
                };
                self.cli
                    .write(&root, &["resolve", "-r", "@", "--tool", tool, "--", path])?;
            }
            other => {
                let verbatim = matches!(other, ConflictResolution::Custom(_));
                let content = match other {
                    ConflictResolution::Base => conflict.base.clone().unwrap_or_default(),
                    ConflictResolution::Both => {
                        let mut parts = Vec::new();
                        if let Some(ours) = &conflict.ours {
                            parts.push(ours.as_str());
                        }
                        if let Some(theirs) = &conflict.theirs {
                            parts.push(theirs.as_str());
                        }
                        parts.join("\n")
                    }
                    ConflictResolution::Custom(text) => text,
                    ConflictResolution::Ours | ConflictResolution::Theirs => unreachable!(),
                };
                let full = root.join(path);
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        CoreError::Backend(format!("cannot create {}: {e}", parent.display()))
                    })?;
                }
                // Custom resolutions are written verbatim; derived ones get a trailing LF.
                let content = if verbatim || content.is_empty() {
                    content
                } else {
                    format!("{content}\n")
                };
                fs::write(&full, content).map_err(|e| {
                    CoreError::Backend(format!("cannot write {}: {e}", full.display()))
                })?;
                // Trigger a working-copy snapshot so jj sees the resolution.
                self.cli.output(&root, &["status"])?;
            }
        }
        Ok(())
    }

    async fn push(&self, repo: &RepoId, target: &RefName, remote: &str) -> Result<()> {
        self.require_version()?;
        check_bookmark_name(remote)?;
        let root = self.root_of(repo)?;
        let bookmark = target.short_name().to_owned();
        check_bookmark_name(&bookmark)?;
        self.cli.write(
            &root,
            &["git", "push", "--remote", remote, "--bookmark", &bookmark],
        )?;
        Ok(())
    }

    async fn fetch(&self, repo: &RepoId, remote: &str) -> Result<()> {
        self.require_version()?;
        check_bookmark_name(remote)?;
        let root = self.root_of(repo)?;
        self.cli
            .write(&root, &["git", "fetch", "--remote", remote])?;
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize)]
struct LogRow {
    change_id: String,
    commit_id: String,
    description: String,
    #[serde(default)]
    author_name: String,
    #[serde(default)]
    author_email: String,
    #[serde(default)]
    author_timestamp: String,
    #[serde(default)]
    committer_timestamp: String,
    #[serde(default)]
    parents: Vec<String>,
    #[serde(default)]
    bookmarks: Vec<String>,
    #[serde(default)]
    conflict: bool,
    #[serde(default)]
    empty: bool,
    #[serde(default)]
    root: bool,
    #[serde(default)]
    working_copy: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct BookmarkRow {
    name: String,
    remote: Option<String>,
    #[serde(default)]
    tracked: bool,
    #[serde(default)]
    present: bool,
    #[serde(default)]
    target: String,
}

#[derive(Clone, Debug, Deserialize)]
struct OperationRow {
    id: String,
    description: String,
    #[serde(default)]
    attributes: String,
    #[serde(default)]
    user: String,
    #[serde(default)]
    timestamp: String,
    #[serde(default)]
    parents: Vec<String>,
    #[serde(default)]
    snapshot: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct WorkspaceRow {
    name: String,
    #[serde(default)]
    current: bool,
    #[serde(default)]
    change_id: String,
    #[serde(default)]
    root: String,
}

/// Map an `jj op log` entry onto the shared [`Operation`] type, including op-log
/// DAG parents and a plain-language `OperationKind`.
fn map_operation(row: OperationRow) -> Operation {
    let text = format!(
        "{} {}",
        row.description.to_ascii_lowercase(),
        row.attributes.to_ascii_lowercase()
    );
    let kind = if row.snapshot {
        OperationKind::Commit
    } else if text.contains("undo") {
        OperationKind::Undo
    } else if text.contains("redo") {
        OperationKind::Redo
    } else if text.contains("op restore") || text.contains("restore to") {
        OperationKind::Restore
    } else if text.contains("rebase") {
        OperationKind::Rebase
    } else if text.contains("squash") {
        OperationKind::Squash
    } else if text.contains("split") {
        OperationKind::Split
    } else if text.contains("absorb") {
        OperationKind::Absorb
    } else if text.contains("bookmark") {
        OperationKind::BookmarkMove
    } else if text.contains("git push") {
        OperationKind::Push
    } else if text.contains("git fetch") || text.contains("git import") {
        OperationKind::Fetch
    } else if text.contains("conflict") {
        OperationKind::ConflictResolve
    } else if text.contains("workspace") {
        OperationKind::WorktreeAdd
    } else {
        OperationKind::Commit
    };
    let author = if row.user.is_empty() {
        None
    } else if let Some((name, email)) = row.user.split_once('<') {
        Some(Author {
            name: name.trim().to_owned(),
            email: email.trim_end_matches('>').trim().to_owned(),
        })
    } else {
        Some(Author {
            name: row.user.clone(),
            email: String::new(),
        })
    };
    Operation {
        id: OperationId::new(row.id),
        kind,
        description: row.description,
        timestamp: row.timestamp.parse::<i64>().unwrap_or(0),
        author,
        affected: Vec::new(),
        parents: row.parents.into_iter().map(OperationId::new).collect(),
    }
}
