//! Fast working-tree status computed in-process with `gix`.
//!
//! [`status_at`] produces the same two-character porcelain status codes as
//! `git status --porcelain -uall` while avoiding a subprocess spawn on every
//! filesystem event. Ignored paths are excluded by `gix`'s exclude stack; the
//! filesystem watcher still observes events below ignored directories so status
//! refreshes are never lost.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use gix::bstr::ByteSlice;
use gix::progress::Discard;
use gix::status::{Item, UntrackedFiles, tree_index::TrackRenames};
use serde::{Deserialize, Serialize};

use crate::error::{GitError, Result};

/// Target end-to-end latency from a filesystem event to an updated status.
pub const STATUS_LATENCY_TARGET: Duration = Duration::from_millis(250);

/// Status of one side (staged or unstaged) of a file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageStatus {
    #[default]
    Unmodified,
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChange,
    Unmerged,
    Untracked,
    Ignored,
}

impl StageStatus {
    /// Porcelain v1 status character (`' '` for unmodified).
    #[must_use]
    pub fn code(self) -> char {
        match self {
            Self::Unmodified => ' ',
            Self::Added => 'A',
            Self::Modified => 'M',
            Self::Deleted => 'D',
            Self::Renamed => 'R',
            Self::Copied => 'C',
            Self::TypeChange => 'T',
            Self::Unmerged => 'U',
            Self::Untracked => '?',
            Self::Ignored => '!',
        }
    }
}

/// One path's staged (index vs HEAD) and unstaged (worktree vs index) status.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusEntry {
    /// Repo-relative `/`-separated UTF-8 path.
    pub path: String,
    pub staged: StageStatus,
    pub unstaged: StageStatus,
}

impl StatusEntry {
    /// Render this entry as a `git status --porcelain` v1 line (without newline).
    #[must_use]
    pub fn porcelain(&self) -> String {
        if self.staged == StageStatus::Unmerged || self.unstaged == StageStatus::Unmerged {
            format!("UU {}", self.path)
        } else if self.staged == StageStatus::Unmodified && self.unstaged == StageStatus::Untracked
        {
            format!("?? {}", self.path)
        } else if self.staged == StageStatus::Unmodified && self.unstaged == StageStatus::Ignored {
            format!("!! {}", self.path)
        } else {
            format!(
                "{}{} {}",
                self.staged.code(),
                self.unstaged.code(),
                self.path
            )
        }
    }
}

/// Snapshot of a repository's working tree and index status.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// Sorted by repo-relative path for deterministic comparison.
    pub entries: Vec<StatusEntry>,
    /// Short HEAD branch name, if available.
    pub head: Option<String>,
    pub is_bare: bool,
    /// Diagnostic message when status could not be computed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Time spent computing this status snapshot.
    #[serde(skip)]
    pub elapsed: Duration,
}

impl Status {
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn within_target(&self) -> bool {
        self.elapsed <= STATUS_LATENCY_TARGET
    }

    #[must_use]
    pub fn staged_files(&self) -> Vec<&StatusEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.staged != StageStatus::Unmodified)
            .collect()
    }

    #[must_use]
    pub fn unstaged_files(&self) -> Vec<&StatusEntry> {
        self.entries
            .iter()
            .filter(|entry| {
                entry.unstaged != StageStatus::Unmodified
                    && entry.unstaged != StageStatus::Untracked
                    && entry.unstaged != StageStatus::Ignored
            })
            .collect()
    }

    #[must_use]
    pub fn untracked_files(&self) -> Vec<&StatusEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.unstaged == StageStatus::Untracked)
            .collect()
    }

    #[must_use]
    pub fn conflicted_files(&self) -> Vec<&StatusEntry> {
        self.entries
            .iter()
            .filter(|entry| {
                entry.staged == StageStatus::Unmerged || entry.unstaged == StageStatus::Unmerged
            })
            .collect()
    }

    /// Render as porcelain v1 text, directly comparable with `git status --porcelain -uall`.
    ///
    /// Git emits tracked changes first (sorted by path), followed by untracked entries
    /// (sorted by path); [`Self::entries`] stays sorted by path for UI consumers.
    #[must_use]
    pub fn to_porcelain(&self) -> String {
        let mut out = String::new();
        for entry in self.entries.iter().filter(|entry| {
            entry.staged != StageStatus::Unmodified
                || !matches!(
                    entry.unstaged,
                    StageStatus::Unmodified | StageStatus::Untracked | StageStatus::Ignored
                )
        }) {
            out.push_str(&entry.porcelain());
            out.push('\n');
        }
        for entry in self
            .entries
            .iter()
            .filter(|entry| entry.unstaged == StageStatus::Untracked)
        {
            out.push_str(&entry.porcelain());
            out.push('\n');
        }
        for entry in self.entries.iter().filter(|entry| {
            entry.unstaged == StageStatus::Ignored && entry.staged == StageStatus::Unmodified
        }) {
            out.push_str(&entry.porcelain());
            out.push('\n');
        }
        out
    }
}

/// Compute status for a Git working tree (or bare repository) at `root`.
pub fn status_at(root: &Path) -> Result<Status> {
    let repo = gix::open(root).map_err(|err| {
        GitError::backend(format!(
            "could not open git repo at {}: {err}",
            root.display()
        ))
    })?;
    status_for(&repo)
}

/// Compute status from an already-open `gix::Repository`.
pub fn status_for(repo: &gix::Repository) -> Result<Status> {
    let started = Instant::now();
    let head = repo
        .head_name()
        .ok()
        .flatten()
        .map(|name| String::from_utf8_lossy(name.shorten().as_bytes()).into_owned());
    let is_bare = repo.is_bare();
    if is_bare {
        return Ok(Status {
            entries: Vec::new(),
            head,
            is_bare,
            error: None,
            elapsed: started.elapsed(),
        });
    }

    let platform = repo
        .status(Discard)
        .map_err(|err| GitError::backend(format!("gix status: {err}")))?
        .untracked_files(UntrackedFiles::Files)
        .tree_index_track_renames(TrackRenames::Disabled);
    let iter = platform
        .into_iter(std::iter::empty::<gix::bstr::BString>())
        .map_err(|err| GitError::backend(format!("gix status failed: {err}")))?;

    let mut entries: BTreeMap<String, StatusEntry> = BTreeMap::new();
    for item in iter {
        let item = item.map_err(|err| GitError::backend(format!("gix status failed: {err}")))?;
        match item {
            Item::IndexWorktree(iw) => {
                let path = bstr_to_string(iw.rela_path().as_bytes());
                if let Some(status) = map_index_worktree(&iw) {
                    let entry = entries.entry(path.clone()).or_insert_with(|| StatusEntry {
                        path: path.clone(),
                        ..StatusEntry::default()
                    });
                    match status {
                        StageStatus::Unmerged => {
                            entry.staged = StageStatus::Unmerged;
                            entry.unstaged = StageStatus::Unmerged;
                        }
                        StageStatus::Untracked => {
                            // Empty directories are not reported by `git status --porcelain -uall`.
                            if !repo.workdir().is_some_and(|workdir| {
                                let full = workdir.join(&path);
                                full.symlink_metadata().is_ok_and(|meta| !meta.is_dir())
                            }) {
                                continue;
                            }
                            entry.unstaged = StageStatus::Untracked;
                        }
                        other => entry.unstaged = other,
                    }
                }
            }
            Item::TreeIndex(change) => {
                use gix::diff::index::Change;
                let (location, staged) = match change {
                    Change::Addition { location, .. } => (location, StageStatus::Added),
                    Change::Deletion { location, .. } => (location, StageStatus::Deleted),
                    Change::Modification { location, .. } => (location, StageStatus::Modified),
                    Change::Rewrite { location, copy, .. } => (
                        location,
                        if copy {
                            StageStatus::Copied
                        } else {
                            StageStatus::Renamed
                        },
                    ),
                };
                let path = bstr_to_string(location.as_ref().as_bytes());
                let entry = entries.entry(path.clone()).or_insert_with(|| StatusEntry {
                    path: path.clone(),
                    ..StatusEntry::default()
                });
                entry.staged = staged;
            }
        }
    }

    Ok(Status {
        entries: entries.into_values().collect(),
        head,
        is_bare,
        error: None,
        elapsed: started.elapsed(),
    })
}

fn bstr_to_string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn map_index_worktree(item: &gix::status::index_worktree::Item) -> Option<StageStatus> {
    use gix::status::index_worktree::iter::Summary;
    match item.summary()? {
        Summary::Removed => Some(StageStatus::Deleted),
        Summary::Added => Some(StageStatus::Untracked),
        Summary::Modified => Some(StageStatus::Modified),
        Summary::TypeChange => Some(StageStatus::TypeChange),
        Summary::Conflict => Some(StageStatus::Unmerged),
        Summary::IntentToAdd => Some(StageStatus::Added),
        Summary::Renamed => Some(StageStatus::Renamed),
        Summary::Copied => Some(StageStatus::Copied),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_test::git::GitFixture;

    #[test]
    fn porcelain_codes_match_git_v1() {
        let entry = StatusEntry {
            path: "src/a.rs".to_owned(),
            staged: StageStatus::Modified,
            unstaged: StageStatus::Modified,
        };
        assert_eq!(entry.porcelain(), "MM src/a.rs");
        assert_eq!(
            StatusEntry {
                path: "new.txt".to_owned(),
                staged: StageStatus::Unmodified,
                unstaged: StageStatus::Untracked,
            }
            .porcelain(),
            "?? new.txt"
        );
        assert_eq!(
            StatusEntry {
                path: "conflict.txt".to_owned(),
                staged: StageStatus::Unmerged,
                unstaged: StageStatus::Unmerged,
            }
            .porcelain(),
            "UU conflict.txt"
        );
    }

    #[test]
    fn gix_status_matches_porcelain_on_a_real_fixture() {
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("status").expect("init");
        repo.write_text("tracked.txt", "base\n").expect("write");
        repo.write_text("ignored.tmp", "noise\n")
            .expect("write ignored");
        repo.write_text(".gitignore", "*.tmp\n")
            .expect("write gitignore");
        repo.commit_all("base").expect("commit");

        assert!(status_at(repo.path()).expect("status").is_clean());

        repo.write_text("tracked.txt", "changed\n").expect("modify");
        repo.write_text("new.txt", "new\n").expect("untracked");
        repo.stage("new.txt").expect("stage");
        repo.write_text("ignored.tmp", "still ignored\n")
            .expect("modify ignored");

        let status = status_at(repo.path()).expect("status");
        assert_eq!(status.to_porcelain(), "A  new.txt\n M tracked.txt\n");
        assert!(status.within_target());
    }

    #[test]
    fn bare_repo_status_is_empty() {
        let fixture = GitFixture::new().expect("fixture");
        let bare = fixture.bare_remote("bare.git").expect("bare");
        let status = status_at(&bare).expect("status");
        assert!(status.is_bare);
        assert!(status.is_clean());
    }
}
