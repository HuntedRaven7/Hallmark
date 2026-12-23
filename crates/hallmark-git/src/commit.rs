//! Committing staged changes, amending/reword, sign-off, signing, hooks and message templates.
//!
//! Every write runs through the bounded [`ProcessPool`] with the process environment intact,
//! so `commit.gpgsign`, `gpg.format` (GPG or SSH), `user.signingkey`, `commit.template` and
//! repository hooks behave exactly as they do from a terminal. Hook stdout/stderr is captured
//! on success as [`CommitOutcome::output`] and included in the error message when a hook
//! rejects the commit.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hallmark_core::{
    Author, Change, ChangeId, ChangeKind, ChangeStatus, CommitId, Diff, VcsCapability,
};

use crate::backend::GitBackend;
use crate::detect::require_git_capability;
use crate::error::{GitError, Result};
use crate::process::{CommandOutput, CommandSpec, ProcessPool};

/// Conventional commit prefixes offered as an optional message hint.
pub const CONVENTIONAL_COMMIT_TYPES: &[&str] = &[
    "feat", "fix", "docs", "style", "refactor", "perf", "test", "build", "ci", "chore", "revert",
];

/// How to handle commit signing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SigningMode {
    /// Respect `commit.gpgsign` (and `gpg.format` / `user.signingkey`) from git config.
    #[default]
    Auto,
    /// Always sign with `-S`, regardless of git config.
    Always,
    /// Never sign with `--no-gpg-sign`, even if `commit.gpgsign=true`.
    Never,
}

/// Options for [`GitBackend::commit_with`] and [`GitBackend::amend_commit`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitOptions {
    /// Append `Signed-off-by: Name <email>` using Git's configured identity (`-s`).
    pub sign_off: bool,
    /// GPG/SSH signing behaviour; [`SigningMode::Auto`] respects git config.
    pub signing: SigningMode,
    /// Allow committing with no staged changes.
    pub allow_empty: bool,
    /// Optional editor command (`GIT_EDITOR`), e.g. to open the commit message editor.
    /// When set, `git` opens the message editor instead of using `-m`.
    pub editor: Option<String>,
    /// Optional commit message template text shown to the editor / user.
    pub template: Option<String>,
}

impl CommitOptions {
    /// Enable `Signed-off-by` trailers.
    #[must_use]
    pub fn sign_off(mut self, enabled: bool) -> Self {
        self.sign_off = enabled;
        self
    }

    /// Select a signing mode.
    #[must_use]
    pub fn signing(mut self, mode: SigningMode) -> Self {
        self.signing = mode;
        self
    }

    /// Launch a custom commit message editor.
    #[must_use]
    pub fn editor(mut self, command: impl Into<String>) -> Self {
        self.editor = Some(command.into());
        self
    }
}

/// Result of a commit or amend, including hook and signing output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitOutcome {
    /// The created commit as a normalized domain [`Change`].
    pub change: Change,
    /// Captured stdout/stderr from Git, hooks and the message editor.
    pub output: String,
    /// Git's `%G?` signature status (`G`, `U`, `X`, `B`, `Y`, `N`), when available.
    pub signature: Option<String>,
}

/// Effective signing configuration read from git config.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SigningConfig {
    pub gpgsign: bool,
    /// `gpg` or `ssh` (when unset Git defaults to `gpg`).
    pub format: Option<String>,
    pub signingkey: Option<String>,
}

/// Commit operations backed by a bounded process pool.
#[derive(Clone, Debug)]
pub struct Commits {
    pool: Arc<ProcessPool>,
}

impl Commits {
    #[must_use]
    pub fn new(pool: Arc<ProcessPool>) -> Self {
        Self { pool }
    }

    /// Commit staged changes (or amend `HEAD`) with explicit options.
    pub async fn run(
        &self,
        root: &Path,
        message: Option<&str>,
        options: &CommitOptions,
        amend: bool,
    ) -> Result<CommitOutcome> {
        let mut spec = CommandSpec::git(commit_args(options, message, amend), root)?;
        if let Some(editor) = &options.editor {
            spec = spec.with_env("GIT_EDITOR", editor.clone());
        }
        let out = run_commit_command(&self.pool, spec).await?;
        let output = combine_output(&out.stdout_utf8(), &out.stderr_utf8());
        let (change, signature) = latest_commit(&self.pool, root, message.unwrap_or("")).await?;
        Ok(CommitOutcome {
            change,
            output,
            signature,
        })
    }

    /// Read the effective signing configuration (`commit.gpgsign`, `gpg.format`,
    /// `user.signingkey`) for a repository.
    pub async fn signing_config(&self, root: &Path) -> Result<SigningConfig> {
        Ok(SigningConfig {
            gpgsign: self
                .git_bool(root, "commit.gpgsign")
                .await?
                .unwrap_or(false),
            format: self.git_config(root, "gpg.format").await?,
            signingkey: self.git_config(root, "user.signingkey").await?,
        })
    }

    /// Read the configured `commit.template` path, if any.
    pub async fn template_path(&self, root: &Path) -> Result<Option<PathBuf>> {
        let path = self.git_config(root, "commit.template").await?;
        Ok(path.filter(|s| !s.is_empty()).map(PathBuf::from))
    }

    async fn git_config(&self, root: &Path, key: &str) -> Result<Option<String>> {
        let out = self
            .pool
            .git(["config", "--get", key], root)
            .await
            .map_err(|_| GitError::backend(format!("could not read git config {key}")))?;
        let value = out.stdout_trimmed();
        Ok((!value.is_empty()).then_some(value))
    }

    async fn git_bool(&self, root: &Path, key: &str) -> Result<Option<bool>> {
        match self
            .pool
            .git(["config", "--bool", "--get", key], root)
            .await
        {
            Ok(out) => match out.stdout_trimmed().to_ascii_lowercase().as_str() {
                "true" | "yes" | "1" | "on" => Ok(Some(true)),
                "false" | "no" | "0" | "off" => Ok(Some(false)),
                _ => Ok(None),
            },
            // Missing config key -> absent.
            Err(GitError::CommandFailed {
                status: Some(1), ..
            }) => Ok(None),
            Err(err) => Err(err),
        }
    }
}

impl GitBackend {
    /// Commit staged changes, returning the new commit and captured hook output.
    ///
    /// Hooks are always honoured; a hook's stdout/stderr appears in
    /// [`CommitOutcome::output`], or in the error message when the commit is rejected.
    pub async fn commit_with(
        &self,
        repo: &hallmark_core::RepoId,
        message: &str,
        options: CommitOptions,
    ) -> Result<CommitOutcome> {
        require_git_capability(VcsCapability::StagingIndex)?;
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        Commits::new(Arc::clone(self.pool()))
            .run(&root, Some(message), &options, false)
            .await
    }

    /// Amend the last commit. `Some(message)` rewords it; `None` keeps the existing
    /// message (`--no-edit`) unless [`CommitOptions::editor`] is set.
    pub async fn amend_commit(
        &self,
        repo: &hallmark_core::RepoId,
        message: Option<&str>,
        options: CommitOptions,
    ) -> Result<CommitOutcome> {
        require_git_capability(VcsCapability::StagingIndex)?;
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        Commits::new(Arc::clone(self.pool()))
            .run(&root, message, &options, true)
            .await
    }

    /// Read the full message of the current `HEAD` commit.
    pub async fn commit_message(&self, repo: &hallmark_core::RepoId) -> Result<String> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        let out = self.pool().git(["log", "-1", "--format=%B"], root).await?;
        Ok(out.stdout_utf8().trim_end().to_owned())
    }

    /// Read the effective GPG/SSH signing configuration for a repository.
    pub async fn signing_config(&self, repo: &hallmark_core::RepoId) -> Result<SigningConfig> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        Commits::new(Arc::clone(self.pool()))
            .signing_config(&root)
            .await
    }

    /// Read the message template configured via `commit.template`, if present.
    pub async fn commit_template(&self, repo: &hallmark_core::RepoId) -> Result<Option<String>> {
        let (root, _) = crate::backend_repo_paths(self, repo)?;
        let commits = Commits::new(Arc::clone(self.pool()));
        match commits.template_path(&root).await? {
            Some(path) => Ok(Some(load_commit_template(&path)?)),
            None => Ok(None),
        }
    }
}

/// Build the `git commit` argument vector for the given options.
fn commit_args(options: &CommitOptions, message: Option<&str>, amend: bool) -> Vec<String> {
    let mut args = vec!["commit".to_owned()];
    if amend {
        args.push("--amend".to_owned());
    }
    if options.sign_off {
        args.push("--signoff".to_owned());
    }
    match options.signing {
        SigningMode::Auto => {}
        SigningMode::Always => args.push("--gpg-sign".to_owned()),
        SigningMode::Never => args.push("--no-gpg-sign".to_owned()),
    }
    if options.allow_empty {
        args.push("--allow-empty".to_owned());
    }
    if options.editor.is_some() {
        // Git invokes the editor on COMMIT_EDITMSG with the template/old message prefilled.
    } else if let Some(message) = message {
        args.push("-m".to_owned());
        args.push(message.to_owned());
    } else {
        args.push("--no-edit".to_owned());
    }
    args
}

/// Combine captured stdout and stderr, dropping empty sections.
#[must_use]
pub fn combine_output(stdout: &str, stderr: &str) -> String {
    [stdout.trim(), stderr.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn run_commit_command(pool: &ProcessPool, spec: CommandSpec) -> Result<CommandOutput> {
    match pool.submit(spec)?.await {
        Ok(out) => Ok(out),
        Err(GitError::CommandFailed { stdout, stderr, .. }) => {
            let output = combine_output(&stdout, &stderr);
            Err(GitError::backend(format!(
                "commit rejected by git or a commit hook:\n{output}"
            )))
        }
        Err(err) => Err(err),
    }
}

/// NUL-separated format so multi-line messages and signatures parse unambiguously.
const COMMIT_META_FORMAT: &str = "%H%x00%P%x00%an%x00%ae%x00%ct%x00%G?%x00%s%x00%B";

async fn latest_commit(
    pool: &ProcessPool,
    root: &Path,
    fallback_message: &str,
) -> Result<(Change, Option<String>)> {
    let out = pool
        .git(
            ["log", "-1", format!("--format={COMMIT_META_FORMAT}")],
            root,
        )
        .await?;
    parse_commit_meta(&out.stdout_utf8(), fallback_message)
}

/// Parse output of [`COMMIT_META_FORMAT`] into a domain [`Change`] and signature status.
pub fn parse_commit_meta(raw: &str, fallback_message: &str) -> Result<(Change, Option<String>)> {
    let fields: Vec<&str> = raw.split('\0').collect();
    if fields.len() < 8 {
        return Err(GitError::backend("unexpected git commit metadata output"));
    }
    let oid = fields[0].trim().to_owned();
    let parents = fields[1]
        .split_whitespace()
        .map(|p| CommitId(p.to_owned()))
        .collect();
    let author = (!fields[2].is_empty() || !fields[3].is_empty()).then(|| Author {
        name: fields[2].to_owned(),
        email: fields[3].to_owned(),
    });
    let timestamp = fields[4].trim().parse::<i64>().ok();
    let signature = (!fields[5].trim().is_empty()).then(|| fields[5].trim().to_owned());
    let title = fields[6].trim().to_owned();
    let description = fields[7].trim_end_matches(['\r', '\n']).to_owned();
    let (title, description) = if title.is_empty() && description.is_empty() {
        (fallback_message.to_owned(), fallback_message.to_owned())
    } else {
        (title, description)
    };
    Ok((
        Change {
            id: ChangeId(oid.clone()),
            commit_id: Some(CommitId(oid)),
            parents,
            kind: ChangeKind::Commit,
            status: ChangeStatus::Clean,
            title,
            description,
            author,
            timestamp,
            bookmarks: Vec::new(),
            branches: Vec::new(),
            diff: Diff::default(),
            is_working_copy: false,
            has_conflicts: false,
        },
        signature,
    ))
}

/// Load a commit message template from disk, stripping trailing whitespace only.
pub fn load_commit_template(path: &Path) -> Result<String> {
    Ok(fs::read_to_string(path)?
        .trim_end_matches(['\r', '\n'])
        .to_owned())
}

/// Strip Git-style `#` comment lines from a commit message template.
#[must_use]
pub fn strip_template_comments(template: &str) -> String {
    template
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

/// Build a conventional-commit suggestion for optional message hints.
#[must_use]
pub fn conventional_commit_hint(kind: &str, scope: Option<&str>, breaking: bool) -> String {
    let mut hint = kind.to_owned();
    if let Some(scope) = scope.filter(|s| !s.trim().is_empty()) {
        hint.push_str(&format!("({})", scope.trim()));
    }
    if breaking {
        hint.push('!');
    }
    hint.push_str(": <short summary>");
    hint
}

/// Whether a commit message starts with a recognized conventional-commit type.
#[must_use]
pub fn is_conventional_commit(message: &str) -> bool {
    let head = message.lines().next().unwrap_or("");
    let Some((prefix, _)) = head.split_once(['(', ':']) else {
        return false;
    };
    let prefix = prefix.trim_end_matches('!');
    CONVENTIONAL_COMMIT_TYPES.contains(&prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_args_reflect_options_and_amend() {
        let defaults = CommitOptions::default();
        assert_eq!(
            commit_args(&defaults, Some("hello"), false),
            vec!["commit", "-m", "hello"]
        );
        assert_eq!(
            commit_args(&defaults, None, true),
            vec!["commit", "--amend", "--no-edit"]
        );

        let options = CommitOptions {
            sign_off: true,
            signing: SigningMode::Always,
            allow_empty: true,
            editor: None,
            template: None,
        };
        assert_eq!(
            commit_args(&options, Some("feat: x"), true),
            vec![
                "commit",
                "--amend",
                "--signoff",
                "--gpg-sign",
                "--allow-empty",
                "-m",
                "feat: x"
            ]
        );

        let never = CommitOptions {
            signing: SigningMode::Never,
            editor: Some("my-editor".to_owned()),
            ..CommitOptions::default()
        };
        assert_eq!(
            commit_args(&never, Some("ignored"), false),
            vec!["commit", "--no-gpg-sign"]
        );
    }

    #[test]
    fn parse_commit_meta_handles_multiline_body_and_signatures() {
        let raw = "abc123\ndef456 ghi789\nAda\nada@example.com\n1700000000\nG\nfeat: title\nfeat: title\n\nbody line\n";
        let (change, signature) = parse_commit_meta(raw, "fallback").expect("parse");
        assert_eq!(change.id.0, "abc123");
        assert_eq!(change.commit_id.as_ref().unwrap().0, "abc123");
        assert_eq!(change.parents.len(), 2);
        assert_eq!(change.title, "feat: title");
        assert_eq!(change.description, "feat: title\n\nbody line");
        assert_eq!(change.author.as_ref().unwrap().name, "Ada");
        assert_eq!(change.timestamp, Some(1_700_000_000));
        assert_eq!(signature.as_deref(), Some("G"));
    }

    #[test]
    fn combine_output_drops_empty_parts() {
        assert_eq!(combine_output("", "pre-commit: ok\n"), "pre-commit: ok");
        assert_eq!(combine_output("hook\n", "warn\n"), "hook\nwarn");
        assert_eq!(combine_output("\n", "  "), "");
    }

    #[test]
    fn template_and_conventional_hints() {
        let template = "# Please enter the commit message\nfeat: add thing\n# On branch main\n";
        assert_eq!(strip_template_comments(template), "feat: add thing");
        assert_eq!(
            conventional_commit_hint("fix", Some("git"), true),
            "fix(git)!: <short summary>"
        );
        assert!(is_conventional_commit("feat(git): auto stash"));
        assert!(is_conventional_commit("fix!: breaking"));
        assert!(!is_conventional_commit("wip thing"));
    }
}
