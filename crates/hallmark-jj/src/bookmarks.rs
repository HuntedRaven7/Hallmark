//! jj bookmark management and UI-facing normalized commands.
//!
//! Bookmarks are jj's equivalent of Git branches. This module maps `jj bookmark`
//! and `jj git push` onto the shared [`Bookmark`] model and provides a small
//! command enum the UI (and CLI/MCP layers) can dispatch without building raw
//! jj argument vectors.

use serde::{Deserialize, Serialize};

use hallmark_core::{
    Bookmark, CoreError, Operation, OperationKind, RefName, Result, VcsBackend, VcsCapability,
    require_vcs,
};

use crate::JjBackend;

/// A bookmark action requested from the UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BookmarkCommand {
    /// Create a local bookmark at `rev` (defaults to the working-copy change).
    Create { name: String, rev: Option<String> },
    /// Move an existing local bookmark to `rev`.
    Move { name: String, rev: String },
    /// Delete a local bookmark (propagated to remotes on the next push).
    Delete { name: String },
    /// Start tracking a remote bookmark, importing it as a local bookmark.
    Track { name: String, remote: String },
    /// Stop tracking a remote bookmark.
    Untrack {
        name: String,
        remote: Option<String>,
    },
    /// Push one local bookmark to a Git remote, tracking it automatically.
    Push {
        name: String,
        remote: Option<String>,
    },
    /// Push pending local bookmark deletions to a Git remote.
    PushDeletions { remote: Option<String> },
}

/// Result of applying a [`BookmarkCommand`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkCommandResult {
    pub command: BookmarkCommand,
    /// Normalized bookmarks after the command, newest state first.
    pub bookmarks: Vec<Bookmark>,
    /// The operation recorded by jj for the command, when available.
    pub operation: Option<Operation>,
}

/// Normalized local and remote bookmark view for the UI.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkView {
    /// Local bookmarks (`remote: None`).
    pub local: Vec<Bookmark>,
    /// Remote bookmarks, including tracked and untracked entries.
    pub remote: Vec<Bookmark>,
    /// Remote bookmarks that are not currently tracked.
    pub untracked_remote: Vec<Bookmark>,
}

impl BookmarkView {
    /// Partition a normalized bookmark list into local, remote and untracked groups.
    #[must_use]
    pub fn from_bookmarks(bookmarks: Vec<Bookmark>) -> Self {
        let local = bookmarks
            .iter()
            .filter(|b| b.remote.is_none())
            .cloned()
            .collect();
        let remote = bookmarks
            .iter()
            .filter(|b| b.remote.is_some())
            .cloned()
            .collect();
        let untracked_remote = bookmarks
            .iter()
            .filter(|b| b.remote.is_some() && !b.is_tracked)
            .cloned()
            .collect();
        Self {
            local,
            remote,
            untracked_remote,
        }
    }

    /// Find one local bookmark by name.
    #[must_use]
    pub fn local(&self, name: &str) -> Option<&Bookmark> {
        self.local.iter().find(|b| b.name == name)
    }

    /// Find one remote bookmark by name and remote.
    #[must_use]
    pub fn remote(&self, name: &str, remote: &str) -> Option<&Bookmark> {
        self.remote
            .iter()
            .find(|b| b.name == name && b.remote.as_deref() == Some(remote))
    }
}

/// Validate a jj bookmark name so it cannot be interpreted as an option or a
/// glob pattern.
pub(crate) fn check_bookmark_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.starts_with('-')
        || name.contains(char::is_whitespace)
        || name.contains(char::is_control)
        || name.contains(['@', '*', '?', '[', ']', '\0'])
    {
        return Err(CoreError::Backend(format!("invalid bookmark name: {name}")));
    }
    Ok(())
}

/// Validate a Git remote name.
pub(crate) fn check_remote_name(name: &str) -> Result<()> {
    check_bookmark_name(name)?;
    if name == "git" {
        return Err(CoreError::Backend(
            "git is an internal jj remote, not a user remote".to_owned(),
        ));
    }
    Ok(())
}

/// Extract the bookmark short name from a `RefName`, accepting
/// `feature`, `refs/heads/feature`, `refs/bookmarks/feature` and
/// `refs/remotes/origin/feature`.
pub(crate) fn bookmark_from_ref(target: &RefName) -> Result<String> {
    let raw = target.as_str();
    let short = if let Some(rest) = raw.strip_prefix("refs/remotes/") {
        rest.split_once('/')
            .map(|(_remote, name)| name)
            .unwrap_or(rest)
    } else {
        target.short_name()
    };
    check_bookmark_name(short)?;
    Ok(short.to_owned())
}

impl JjBackend {
    fn require_bookmarks(&self) -> Result<()> {
        require_vcs(
            self.name(),
            self.capabilities(),
            &[VcsCapability::Bookmarks],
        )
    }

    /// Group the normalized bookmark list for display in the UI.
    pub async fn bookmark_view(&self, repo: &hallmark_core::RepoId) -> Result<BookmarkView> {
        Ok(BookmarkView::from_bookmarks(self.bookmarks(repo).await?))
    }

    /// Create a bookmark at `rev` (defaults to `@`).
    pub async fn create_bookmark(
        &self,
        repo: &hallmark_core::RepoId,
        name: &str,
        rev: Option<&str>,
    ) -> Result<Bookmark> {
        self.require_version()?;
        self.require_bookmarks()?;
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
        self.find_bookmark(repo, name, None).await
    }

    /// Move an existing local bookmark to `rev`.
    pub async fn move_bookmark(
        &self,
        repo: &hallmark_core::RepoId,
        name: &str,
        rev: &str,
    ) -> Result<Bookmark> {
        self.require_version()?;
        self.require_bookmarks()?;
        check_bookmark_name(name)?;
        let root = self.root_of(repo)?;
        let rev = Self::check_rev(rev)?.to_owned();
        self.cli
            .write(&root, &["bookmark", "move", name, "-t", &rev])?;
        self.find_bookmark(repo, name, None).await
    }

    /// Delete a local bookmark. The deletion is propagated to tracked remotes
    /// on the next [`Self::push_bookmark_deletions`].
    pub async fn delete_bookmark(&self, repo: &hallmark_core::RepoId, name: &str) -> Result<()> {
        self.require_version()?;
        self.require_bookmarks()?;
        check_bookmark_name(name)?;
        let root = self.root_of(repo)?;
        self.cli.write(&root, &["bookmark", "delete", name])?;
        Ok(())
    }

    /// Start tracking a remote bookmark. When `remote` is `None`, jj tracks
    /// matching bookmarks across all remotes; when `Some`, the exact symbol
    /// `name@remote` is tracked.
    pub async fn track_bookmark(
        &self,
        repo: &hallmark_core::RepoId,
        name: &str,
        remote: Option<&str>,
    ) -> Result<Bookmark> {
        self.require_version()?;
        self.require_bookmarks()?;
        check_bookmark_name(name)?;
        let root = self.root_of(repo)?;
        let symbol;
        let arg = match remote {
            Some(remote) => {
                check_remote_name(remote)?;
                symbol = format!("{name}@{remote}");
                symbol.as_str()
            }
            None => name,
        };
        self.cli.write(&root, &["bookmark", "track", arg])?;
        self.find_bookmark(repo, name, None).await
    }

    /// Stop tracking a remote bookmark without deleting it from the remote.
    pub async fn untrack_bookmark(
        &self,
        repo: &hallmark_core::RepoId,
        name: &str,
        remote: Option<&str>,
    ) -> Result<()> {
        self.require_version()?;
        self.require_bookmarks()?;
        check_bookmark_name(name)?;
        let root = self.root_of(repo)?;
        let symbol;
        let arg = match remote {
            Some(remote) => {
                check_remote_name(remote)?;
                symbol = format!("{name}@{remote}");
                symbol.as_str()
            }
            None => name,
        };
        self.cli.write(&root, &["bookmark", "untrack", arg])?;
        Ok(())
    }

    /// Push a local bookmark to a Git remote. Defaults to `origin` (or the first
    /// configured remote when there is no `origin`). jj automatically starts
    /// tracking the bookmark on that remote.
    pub async fn push_bookmark(
        &self,
        repo: &hallmark_core::RepoId,
        name: &str,
        remote: Option<&str>,
    ) -> Result<()> {
        self.require_version()?;
        check_bookmark_name(name)?;
        let root = self.root_of(repo)?;
        let chosen = self.resolve_remote(repo, remote).await?;
        self.cli.write(
            &root,
            &["git", "push", "--remote", &chosen, "--bookmark", name],
        )?;
        Ok(())
    }

    /// Propagate pending local bookmark deletions to a Git remote
    /// (`jj git push --deleted`).
    pub async fn push_bookmark_deletions(
        &self,
        repo: &hallmark_core::RepoId,
        remote: Option<&str>,
    ) -> Result<()> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        let chosen = self.resolve_remote(repo, remote).await?;
        self.cli
            .write(&root, &["git", "push", "--remote", &chosen, "--deleted"])?;
        Ok(())
    }

    /// Apply a UI-facing [`BookmarkCommand`] and return the resulting bookmarks
    /// plus the operation recorded in the op log.
    pub async fn apply_bookmark_command(
        &self,
        repo: &hallmark_core::RepoId,
        command: BookmarkCommand,
    ) -> Result<BookmarkCommandResult> {
        self.require_version()?;
        self.require_bookmarks()?;
        match &command {
            BookmarkCommand::Create { name, rev } => {
                self.create_bookmark(repo, name, rev.as_deref()).await?;
            }
            BookmarkCommand::Move { name, rev } => {
                self.move_bookmark(repo, name, rev).await?;
            }
            BookmarkCommand::Delete { name } => {
                self.delete_bookmark(repo, name).await?;
            }
            BookmarkCommand::Track { name, remote } => {
                self.track_bookmark(repo, name, Some(remote)).await?;
            }
            BookmarkCommand::Untrack { name, remote } => {
                self.untrack_bookmark(repo, name, remote.as_deref()).await?;
            }
            BookmarkCommand::Push { name, remote } => {
                self.push_bookmark(repo, name, remote.as_deref()).await?;
            }
            BookmarkCommand::PushDeletions { remote } => {
                self.push_bookmark_deletions(repo, remote.as_deref())
                    .await?;
            }
        }
        let bookmarks = self.bookmarks(repo).await?;
        let operation = self.operations(repo, 1).await?.into_iter().next();
        Ok(BookmarkCommandResult {
            command,
            bookmarks,
            operation,
        })
    }

    /// List recent bookmark-related operations from the op log.
    pub async fn bookmark_operations(
        &self,
        repo: &hallmark_core::RepoId,
        limit: usize,
    ) -> Result<Vec<Operation>> {
        Ok(self
            .operations(repo, limit)
            .await?
            .into_iter()
            .filter(|op| {
                matches!(
                    op.kind,
                    OperationKind::BookmarkMove | OperationKind::Push | OperationKind::Fetch
                )
            })
            .collect())
    }

    async fn find_bookmark(
        &self,
        repo: &hallmark_core::RepoId,
        name: &str,
        remote: Option<&str>,
    ) -> Result<Bookmark> {
        self.bookmarks(repo)
            .await?
            .into_iter()
            .find(|b| b.name == name && b.remote.as_deref() == remote)
            .ok_or_else(|| CoreError::NotFound {
                kind: "bookmark",
                id: name.to_owned(),
            })
    }

    async fn resolve_remote(
        &self,
        repo: &hallmark_core::RepoId,
        remote: Option<&str>,
    ) -> Result<String> {
        if let Some(remote) = remote {
            check_remote_name(remote)?;
            return Ok(remote.to_owned());
        }
        if let Ok(info) = self.refresh(repo).await {
            if info.remotes.iter().any(|r| r.name == "origin") {
                return Ok("origin".to_owned());
            }
            if let Some(first) = info.remotes.first() {
                return Ok(first.name.clone());
            }
        }
        Ok("origin".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookmark_view_partitions_local_and_remote_entries() {
        let main_local = Bookmark {
            name: "main".to_owned(),
            target: None,
            remote: None,
            is_tracked: true,
        };
        let main_origin = Bookmark {
            name: "main".to_owned(),
            target: None,
            remote: Some("origin".to_owned()),
            is_tracked: true,
        };
        let other_origin = Bookmark {
            name: "other".to_owned(),
            target: None,
            remote: Some("origin".to_owned()),
            is_tracked: false,
        };
        let view = BookmarkView::from_bookmarks(vec![
            main_local.clone(),
            main_origin.clone(),
            other_origin.clone(),
        ]);
        assert_eq!(view.local, vec![main_local.clone()]);
        assert_eq!(view.remote, vec![main_origin.clone(), other_origin.clone()]);
        assert_eq!(view.untracked_remote, vec![other_origin]);
        assert_eq!(view.local("main"), Some(&main_local));
        assert_eq!(view.remote("main", "origin"), Some(&main_origin));
        assert_eq!(view.remote("main", "upstream"), None);
    }

    #[test]
    fn names_reject_options_glob_metacharacters_and_remotes() {
        assert!(check_bookmark_name("feature/x").is_ok());
        assert!(check_bookmark_name("main").is_ok());
        for bad in ["", "-x", "a b", "a@origin", "feat*", "a\nb", "a\0b"] {
            assert!(
                check_bookmark_name(bad).is_err(),
                "expected invalid name: {bad:?}"
            );
        }
        assert!(check_remote_name("origin").is_ok());
        assert!(check_remote_name("git").is_err());
    }

    #[test]
    fn ref_names_normalize_to_bookmark_names() {
        assert_eq!(
            bookmark_from_ref(&RefName::new("refs/heads/feature")).unwrap(),
            "feature"
        );
        assert_eq!(
            bookmark_from_ref(&RefName::new("refs/bookmarks/feature")).unwrap(),
            "feature"
        );
        assert_eq!(
            bookmark_from_ref(&RefName::new("refs/remotes/origin/feature")).unwrap(),
            "feature"
        );
        assert_eq!(
            bookmark_from_ref(&RefName::new("feature")).unwrap(),
            "feature"
        );
    }

    #[test]
    fn bookmark_command_json_is_stable() {
        let command = BookmarkCommand::Push {
            name: "feature".to_owned(),
            remote: Some("origin".to_owned()),
        };
        let json = serde_json::to_string(&command).unwrap();
        assert_eq!(
            json,
            r#"{"action":"push","name":"feature","remote":"origin"}"#
        );
        let decoded: BookmarkCommand = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, command);
    }

    #[test]
    fn bookmarks_capability_is_checked() {
        let backend = JjBackend::default();
        assert!(backend.require_bookmarks().is_ok());
    }
}
