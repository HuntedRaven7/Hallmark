//! Plain-language undo built on `jj op log`, `jj undo`, `jj redo` and
//! `jj op restore`.
//!
//! jj records every mutation as a node in an operation DAG. This module maps
//! those raw entries onto the shared [`Operation`] type with human-readable
//! descriptions (matching the phrasing of the Git undo UI: "Discard changes to
//! a.txt" → "Create bookmark 'feature'", "Undo the last operation", etc.) and
//! exposes restore-to-arbitrary-operation for the UI's undo history.

use serde::{Deserialize, Serialize};

use hallmark_core::{
    Author, CoreError, Operation, OperationId, OperationKind, RepoId, Result, VcsBackend,
};

use crate::JjBackend;

/// One row of [`crate::template::OP_LOG`].
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct OperationRow {
    pub id: String,
    pub description: String,
    #[serde(default)]
    pub attributes: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub timestamp: String,
    #[serde(default)]
    pub parents: Vec<String>,
    #[serde(default)]
    pub snapshot: bool,
}

/// One op-log entry formatted for the plain-language undo UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoEntry {
    /// Normalized operation (id, kind, timestamp, parents, plain description).
    pub operation: Operation,
    /// Short plain-language label for the action that was performed.
    pub label: String,
    /// Whether this entry can be passed to [`JjBackend::restore_to_operation`].
    pub restorable: bool,
}

impl UndoEntry {
    /// Menu text for undoing back to *before* this operation, in the same
    /// imperative, plain-language style as the Git undo UI.
    #[must_use]
    pub fn menu_label(&self) -> String {
        match self.operation.kind {
            OperationKind::Undo | OperationKind::Redo | OperationKind::Restore => {
                self.label.clone()
            }
            _ => format!("Undo: {}", self.label),
        }
    }
}

/// Extract the argv words from jj's `attributes` field (`args: jj ...`),
/// handling single- and double-quoted arguments with spaces.
#[must_use]
pub fn parse_operation_args(attributes: &str) -> Vec<String> {
    let rest = attributes
        .trim()
        .strip_prefix("args:")
        .unwrap_or(attributes.trim());
    let mut args: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut has_token = false;
    for ch in rest.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => current.push(ch),
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    has_token = true;
                }
                c if c.is_whitespace() => {
                    if has_token {
                        args.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                }
                c => {
                    current.push(c);
                    has_token = true;
                }
            },
        }
    }
    if has_token {
        args.push(current);
    }
    let args = args
        .into_iter()
        .skip_while(|arg| arg == "jj")
        .collect::<Vec<_>>();
    // jj records the global flags used for the invocation before the subcommand
    // (e.g. `jj '--color=never' --no-pager --quiet git push ...`). Skip them so
    // the operation kind is derived from the actual command.
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg.starts_with('-') {
            index += if matches!(
                arg,
                "-R" | "--repository" | "--config" | "--config-file" | "--at-op" | "--at-operation"
            ) {
                2
            } else {
                1
            };
        } else {
            break;
        }
    }
    args.into_iter().skip(index).collect()
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn positional_names(args: &[String], skip: usize) -> Vec<&str> {
    let mut names = Vec::new();
    let mut skip_next = false;
    for arg in args.iter().skip(skip) {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "--" {
            continue;
        }
        if arg.starts_with('-') {
            // A flag that takes a value consumes the next word.
            skip_next = matches!(
                arg.as_str(),
                "-r" | "--revision" | "-m" | "--message" | "--remote" | "-t" | "--to"
            );
            continue;
        }
        names.push(arg.as_str());
    }
    names
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Map a raw jj op-log description plus `attributes` to an [`OperationKind`]
/// and a plain-language sentence suitable for the undo UI.
#[must_use]
pub fn plain_language_operation(
    description: &str,
    attributes: &str,
    snapshot: bool,
) -> (OperationKind, String) {
    let (kind, text) = plain_language_operation_inner(description, attributes, snapshot);
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned();
    (
        kind,
        if cleaned.is_empty() {
            "Apply an operation".to_owned()
        } else {
            cleaned
        },
    )
}

fn plain_language_operation_inner(
    description: &str,
    attributes: &str,
    snapshot: bool,
) -> (OperationKind, String) {
    let args = parse_operation_args(attributes);
    let cmd: Vec<&str> = args.iter().map(String::as_str).collect();

    if let Some(&head) = cmd.first() {
        match head {
            "undo" => return (OperationKind::Undo, "Undo the last operation".to_owned()),
            "redo" => return (OperationKind::Redo, "Redo the undone operation".to_owned()),
            "op" | "operation" => {
                return match cmd.get(1).copied() {
                    Some("restore") => (
                        OperationKind::Restore,
                        "Restore the repository to an earlier operation".to_owned(),
                    ),
                    Some("revert") => (
                        OperationKind::Restore,
                        "Revert an earlier operation".to_owned(),
                    ),
                    Some("abandon") => (
                        OperationKind::Restore,
                        "Abandon old operation history".to_owned(),
                    ),
                    _ => (
                        OperationKind::Restore,
                        "Update the operation log".to_owned(),
                    ),
                };
            }
            _ => {}
        }
    }

    if snapshot || description.starts_with("snapshot working copy") {
        return (
            OperationKind::Commit,
            "Snapshot the working copy".to_owned(),
        );
    }

    match cmd.first().copied() {
        Some("bookmark" | "b") => {
            let names = positional_names(&args, 2);
            let name = names.first().copied().unwrap_or("");
            let (kind, text) = match cmd.get(1).copied() {
                Some("create" | "c" | "set" | "s") => (
                    OperationKind::BookmarkMove,
                    format!("Create bookmark '{name}'"),
                ),
                Some("move" | "m" | "advance" | "a") => (
                    OperationKind::BookmarkMove,
                    format!("Move bookmark '{name}'"),
                ),
                Some("delete" | "d") => (
                    OperationKind::BookmarkMove,
                    format!("Delete bookmark '{name}'"),
                ),
                Some("forget" | "f") => (
                    OperationKind::BookmarkMove,
                    format!("Forget bookmark '{name}'"),
                ),
                Some("track" | "t") => (
                    OperationKind::BookmarkMove,
                    format!("Track remote bookmark '{name}'"),
                ),
                Some("untrack") => (
                    OperationKind::BookmarkMove,
                    format!("Untrack remote bookmark '{name}'"),
                ),
                Some("rename" | "r") => (
                    OperationKind::BookmarkMove,
                    format!("Rename bookmark '{name}'"),
                ),
                _ => (OperationKind::BookmarkMove, "Update bookmarks".to_owned()),
            };
            return (
                kind,
                if name.is_empty() {
                    match cmd.get(1).copied() {
                        Some("track" | "t") => "Track remote bookmarks".to_owned(),
                        Some("untrack") => "Untrack remote bookmarks".to_owned(),
                        Some("delete" | "d") => "Delete bookmarks".to_owned(),
                        Some("move" | "m" | "advance" | "a") => "Move bookmarks".to_owned(),
                        _ => "Update bookmarks".to_owned(),
                    }
                } else {
                    text
                },
            );
        }
        Some("git") => {
            let remote = flag_value(&args, "--remote").unwrap_or("the Git remote");
            return match cmd.get(1).copied() {
                Some("push") => (OperationKind::Push, format!("Push bookmarks to {remote}")),
                Some("fetch") => (OperationKind::Fetch, format!("Fetch from {remote}")),
                Some("import") => (OperationKind::Fetch, "Import Git refs".to_owned()),
                Some("export") => (
                    OperationKind::BookmarkMove,
                    "Export bookmarks to Git".to_owned(),
                ),
                Some("remote") => (OperationKind::Fetch, "Configure Git remotes".to_owned()),
                _ => (OperationKind::Fetch, "Update Git state".to_owned()),
            };
        }
        Some("split") => return (OperationKind::Split, "Split a change into two".to_owned()),
        Some("squash") => {
            return (
                OperationKind::Squash,
                "Squash changes into another change".to_owned(),
            );
        }
        Some("absorb") => {
            return (
                OperationKind::Absorb,
                "Absorb changes into ancestor changes".to_owned(),
            );
        }
        Some("rebase") => return (OperationKind::Rebase, "Rebase changes".to_owned()),
        Some("describe" | "desc") => {
            let message = flag_value(&args, "-m").or_else(|| flag_value(&args, "--message"));
            return (
                OperationKind::Amend,
                match message {
                    Some(msg) if !msg.trim().is_empty() => {
                        format!("Describe a change as '{}'", msg.trim())
                    }
                    _ => "Describe a change".to_owned(),
                },
            );
        }
        Some("commit" | "ci") => {
            return (
                OperationKind::Commit,
                "Commit the working-copy change".to_owned(),
            );
        }
        Some("new") => {
            return (
                OperationKind::Commit,
                "Create a new empty change".to_owned(),
            );
        }
        Some("restore") => {
            return (
                OperationKind::Restore,
                "Restore files from another change".to_owned(),
            );
        }
        Some("resolve") => {
            return (
                OperationKind::ConflictResolve,
                "Resolve a conflict".to_owned(),
            );
        }
        Some("abandon") => return (OperationKind::Restore, "Abandon a change".to_owned()),
        Some("workspace" | "workspaces") => {
            return (OperationKind::WorktreeAdd, "Update workspaces".to_owned());
        }
        Some("tag") => return (OperationKind::BookmarkMove, "Update tags".to_owned()),
        _ => {}
    }

    // Fall back to jj's own description when `attributes` are unavailable.
    let lower = description.to_ascii_lowercase();
    if lower.contains("undo:") || lower.starts_with("undo") {
        (OperationKind::Undo, "Undo the last operation".to_owned())
    } else if lower.contains("redo:") || lower.starts_with("redo") {
        (OperationKind::Redo, "Redo the undone operation".to_owned())
    } else if lower.contains("restore to operation") || lower.contains("op restore") {
        (
            OperationKind::Restore,
            "Restore the repository to an earlier operation".to_owned(),
        )
    } else if let Some((rest, _)) = description
        .strip_prefix("create bookmark ")
        .and_then(|s| s.split_once(" pointing to"))
    {
        (
            OperationKind::BookmarkMove,
            format!("Create bookmark '{rest}'"),
        )
    } else if lower.starts_with("delete bookmark ") {
        (
            OperationKind::BookmarkMove,
            format!(
                "Delete bookmark '{}'",
                description["delete bookmark ".len()..].trim()
            ),
        )
    } else if lower.contains("git push")
        || lower.starts_with("push ")
        || lower.starts_with("push bookmark")
    {
        (
            OperationKind::Push,
            "Push bookmarks to the Git remote".to_owned(),
        )
    } else if lower.contains("git fetch") || lower.contains("git import") {
        (OperationKind::Fetch, "Fetch from the Git remote".to_owned())
    } else if lower.contains("bookmark") {
        (OperationKind::BookmarkMove, capitalize(description))
    } else if lower.contains("split commit") || lower.contains("split ") {
        (OperationKind::Split, "Split a change into two".to_owned())
    } else if lower.contains("squash") {
        (
            OperationKind::Squash,
            "Squash changes into another change".to_owned(),
        )
    } else if lower.contains("absorb") {
        (
            OperationKind::Absorb,
            "Absorb changes into ancestor changes".to_owned(),
        )
    } else if lower.contains("rebase") {
        (OperationKind::Rebase, "Rebase changes".to_owned())
    } else if lower.contains("conflict") {
        (
            OperationKind::ConflictResolve,
            "Resolve a conflict".to_owned(),
        )
    } else if lower.contains("workspace") {
        (OperationKind::WorktreeAdd, "Update workspaces".to_owned())
    } else if description.is_empty() {
        (OperationKind::Commit, "Apply an operation".to_owned())
    } else {
        (OperationKind::Commit, capitalize(description.trim()))
    }
}

/// Map an [`OperationRow`] onto the normalized [`Operation`] domain type.
pub(crate) fn map_operation(row: OperationRow) -> Operation {
    let (kind, description) =
        plain_language_operation(&row.description, &row.attributes, row.snapshot);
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
        description,
        timestamp: row.timestamp.parse::<i64>().unwrap_or(0),
        author,
        affected: Vec::new(),
        parents: row.parents.into_iter().map(OperationId::new).collect(),
    }
}

impl JjBackend {
    /// Read the operation log formatted for plain-language undo, newest first.
    pub async fn undo_history(&self, repo: &RepoId, limit: usize) -> Result<Vec<UndoEntry>> {
        Ok(self
            .operations(repo, limit)
            .await?
            .into_iter()
            .map(|operation| {
                let restorable = !operation.id.as_str().bytes().all(|b| b == b'0');
                UndoEntry {
                    label: operation.description.clone(),
                    operation,
                    restorable,
                }
            })
            .collect())
    }

    /// Undo the most recent operation (`jj undo`), returning the new undo
    /// operation.
    pub async fn undo_last(&self, repo: &RepoId) -> Result<Operation> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        self.cli.write(&root, &["undo"])?;
        self.latest_operation(repo).await
    }

    /// Repeat [`Self::undo_last`] `steps` times, returning each undo operation
    /// newest first.
    pub async fn undo_operations(&self, repo: &RepoId, steps: usize) -> Result<Vec<Operation>> {
        let mut out = Vec::with_capacity(steps);
        for _ in 0..steps {
            out.push(self.undo_last(repo).await?);
        }
        Ok(out)
    }

    /// Redo the most recently undone operation (`jj redo`).
    pub async fn redo(&self, repo: &RepoId) -> Result<Operation> {
        self.require_version()?;
        let root = self.root_of(repo)?;
        self.cli.write(&root, &["redo"])?;
        self.latest_operation(repo).await
    }

    /// Restore the entire local repository state to an arbitrary past
    /// operation (`jj op restore`), effectively undoing every operation after
    /// it. The restore itself is recorded as a new operation in the op log.
    pub async fn restore_to_operation(&self, repo: &RepoId, op: &OperationId) -> Result<Operation> {
        self.require_version()?;
        let id = Self::check_rev(op.as_str())?.to_owned();
        let root = self.root_of(repo)?;
        self.cli.write(&root, &["op", "restore", &id])?;
        self.latest_operation(repo).await
    }

    async fn latest_operation(&self, repo: &RepoId) -> Result<Operation> {
        self.operations(repo, 1)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::Backend("jj did not create an operation".to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parses_jj_args_and_strips_quotes() {
        assert_eq!(
            parse_operation_args("args: jj bookmark create 'feature/x'"),
            vec!["bookmark", "create", "feature/x"]
        );
        assert_eq!(
            parse_operation_args("args: jj split -r @ -m 'only a' -- a.txt"),
            vec!["split", "-r", "@", "-m", "only a", "--", "a.txt"]
        );
    }

    #[test]
    fn global_flags_before_subcommand_are_skipped() {
        let (kind, text) = plain_language_operation(
            "push bookmark main to git remote origin",
            "args: jj '--color=never' --no-pager --quiet git push --remote origin --bookmark main",
            false,
        );
        assert_eq!(kind, OperationKind::Push);
        assert_eq!(text, "Push bookmarks to origin");
    }

    #[test]
    fn maps_common_operations_to_plain_language() {
        let (kind, text) = plain_language_operation(
            "create bookmark feature pointing to commit abc",
            "args: jj bookmark create feature",
            false,
        );
        assert_eq!(kind, OperationKind::BookmarkMove);
        assert_eq!(text, "Create bookmark 'feature'");

        let (kind, text) =
            plain_language_operation("undo: restore to operation 1234", "args: jj undo", false);
        assert_eq!(kind, OperationKind::Undo);
        assert_eq!(text, "Undo the last operation");

        let (kind, text) = plain_language_operation(
            "restore to operation 1234",
            "args: jj op restore 1234",
            false,
        );
        assert_eq!(kind, OperationKind::Restore);
        assert_eq!(text, "Restore the repository to an earlier operation");

        let (kind, text) =
            plain_language_operation("snapshot working copy", "args: jj status", true);
        assert_eq!(kind, OperationKind::Commit);
        assert_eq!(text, "Snapshot the working copy");

        let (kind, text) = plain_language_operation(
            "split commit 1234",
            "args: jj split -r @ -m 'first' -- a.txt",
            false,
        );
        assert_eq!(kind, OperationKind::Split);
        assert_eq!(text, "Split a change into two");
    }

    #[test]
    fn falls_back_to_jj_description_without_args() {
        let (kind, text) = plain_language_operation(
            "create bookmark main pointing to commit c6d85662",
            "",
            false,
        );
        assert_eq!(kind, OperationKind::BookmarkMove);
        assert_eq!(text, "Create bookmark 'main'");
        let (_, text) = plain_language_operation("new empty commit", "", false);
        assert_eq!(text, "New empty commit");
    }

    #[test]
    fn undo_entry_menu_label_matches_git_undo_style() {
        let op = Operation {
            id: OperationId::new("abc".to_owned()),
            kind: OperationKind::BookmarkMove,
            description: "Create bookmark 'feature'".to_owned(),
            timestamp: 1,
            author: None,
            affected: Vec::new(),
            parents: Vec::new(),
        };
        let entry = UndoEntry {
            label: op.description.clone(),
            operation: op,
            restorable: true,
        };
        assert_eq!(entry.menu_label(), "Undo: Create bookmark 'feature'");
    }

    proptest! {
        #[test]
        fn plain_language_never_returns_empty_or_control_characters(
            desc in ".{0,120}",
            attrs in ".{0,160}",
            snapshot in any::<bool>(),
        ) {
            let (_, text) = plain_language_operation(&desc, &attrs, snapshot);
            prop_assert!(!text.trim().is_empty());
            prop_assert!(text.chars().all(|c| !c.is_control()));
        }
    }
}
