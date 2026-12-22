//! Real on-disk git fixture repositories for Hallmark's unit, PBT and E2E suites.
//!
//! Every operation invokes the `git` CLI with an explicit argument vector — never a shell —
//! and with a sanitized, deterministic environment (fixed identity, monotonic commit
//! timestamps, no inherited `GIT_DIR`, no user/system config). This keeps generated
//! repositories reproducible and portable across Linux, macOS and Windows.
//!
//! ```no_run
//! use hallmark_test::git::GitFixture;
//!
//! let fixture = GitFixture::new()?;
//! let repo = fixture.init("work")?;
//! repo.write_text("README.md", "hello\n")?;
//! repo.commit_all("initial commit")?;
//! let conflict = fixture.conflict_fixture("conflict")?;
//! assert_eq!(conflict.conflicted, vec!["shared.txt"]);
//! # Ok::<(), hallmark_test::TestError>(())
//! ```

use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tempfile::TempDir;

use crate::error::{CommandOutput, Result, TestError};
use crate::process;
use crate::strategy::HistorySpec;

/// Base Unix timestamp used for deterministic commit dates (`+0000`).
const BASE_TIMESTAMP: u64 = 1_700_000_000;

/// Config overrides applied to every git invocation so global config cannot affect fixtures.
const GIT_CONFIG: &[&str] = &[
    "init.defaultBranch=main",
    "core.autocrlf=false",
    "core.safecrlf=false",
    "core.quotepath=false",
    "commit.gpgsign=false",
    "tag.gpgSign=false",
    "protocol.file.allow=always",
    "advice.detachedHead=false",
];

/// Shared fixture environment: temp directory ownership, empty global config and commit clock.
#[derive(Clone, Debug)]
pub(crate) struct GitEnv {
    root: Arc<TempDir>,
    global_config: PathBuf,
    clock: Arc<AtomicU64>,
}

impl GitEnv {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let global_config = root.path().join("empty-gitconfig");
        fs::write(&global_config, b"")?;
        Ok(Self {
            root: Arc::new(root),
            global_config,
            clock: Arc::new(AtomicU64::new(BASE_TIMESTAMP)),
        })
    }

    /// Deterministic author/committer date, advancing one second per call.
    fn date(&self) -> String {
        let ts = self.clock.fetch_add(1, Ordering::Relaxed);
        format!("{ts} +0000")
    }

    fn env(&self) -> Vec<(OsString, OsString)> {
        let date = OsString::from(self.date());
        vec![
            (
                OsString::from("GIT_CONFIG_GLOBAL"),
                self.global_config.as_os_str().to_os_string(),
            ),
            (
                OsString::from("GIT_AUTHOR_NAME"),
                OsString::from("Hallmark Test"),
            ),
            (
                OsString::from("GIT_AUTHOR_EMAIL"),
                OsString::from("test@hallmark.invalid"),
            ),
            (OsString::from("GIT_AUTHOR_DATE"), date.clone()),
            (
                OsString::from("GIT_COMMITTER_NAME"),
                OsString::from("Hallmark Test"),
            ),
            (
                OsString::from("GIT_COMMITTER_EMAIL"),
                OsString::from("test@hallmark.invalid"),
            ),
            (OsString::from("GIT_COMMITTER_DATE"), date),
        ]
    }

    fn git_args<I, S>(&self, args: I) -> Vec<OsString>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut out: Vec<OsString> = Vec::with_capacity(GIT_CONFIG.len() * 2 + 8);
        for cfg in GIT_CONFIG {
            out.push(OsString::from("-c"));
            out.push(OsString::from(cfg));
        }
        out.extend(args.into_iter().map(|a| a.as_ref().to_os_string()));
        out
    }

    fn git_output<I, S>(&self, cwd: &Path, args: I) -> Result<CommandOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let env = self.env();
        process::output("git", cwd, self.git_args(args), &env)
    }

    fn git<I, S>(&self, cwd: &Path, args: I) -> Result<CommandOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let env = self.env();
        process::run("git", cwd, self.git_args(args), &env)
    }

    fn configure_local(&self, repo_dir: &Path) -> Result<()> {
        self.git(
            repo_dir,
            ["config", "--local", "user.name", "Hallmark Test"],
        )?;
        self.git(
            repo_dir,
            ["config", "--local", "user.email", "test@hallmark.invalid"],
        )?;
        self.git(repo_dir, ["config", "--local", "core.autocrlf", "false"])?;
        Ok(())
    }
}

/// Validates a fixture-relative path and renders it with `/` separators for git CLI arguments.
fn safe_rel_path(path: &Path) -> Result<String> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(TestError::InvalidPath(path.display().to_string()));
    }
    let mut parts = Vec::new();
    for component in path.components() {
        let Component::Normal(segment) = component else {
            return Err(TestError::InvalidPath(path.display().to_string()));
        };
        let Some(segment) = segment.to_str() else {
            return Err(TestError::InvalidPath(path.display().to_string()));
        };
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment == ".git"
            || segment.starts_with('-')
            || segment.contains('/')
            || segment.contains('\\')
        {
            return Err(TestError::InvalidPath(path.display().to_string()));
        }
        parts.push(segment);
    }
    if parts.is_empty() {
        return Err(TestError::InvalidPath(path.display().to_string()));
    }
    Ok(parts.join("/"))
}

/// Validates a single directory/ref name used inside a fixture root.
fn safe_name(name: &str) -> Result<&str> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name == ".git"
        || name.starts_with('-')
        || name.chars().any(|c| {
            matches!(
                c,
                '/' | '\\' | '\0' | ' ' | '~' | '^' | ':' | '?' | '*' | '['
            )
        })
    {
        return Err(TestError::InvalidPath(name.to_owned()));
    }
    Ok(name)
}

/// Owns a temporary directory containing one or more scripted git repositories and bare remotes.
///
/// Cloning this value shares the same underlying temp directory; dropping the fixture and all
/// repositories removes the directory.
#[derive(Clone, Debug)]
pub struct GitFixture {
    env: GitEnv,
}

impl GitFixture {
    /// Creates a fresh isolated fixture root with deterministic git settings.
    pub fn new() -> Result<Self> {
        Ok(Self {
            env: GitEnv::new()?,
        })
    }

    /// Root directory of this fixture.
    #[must_use]
    pub fn root(&self) -> &Path {
        self.env.root.path()
    }

    /// Runs `git` in the fixture root with the harness' deterministic environment.
    pub fn git<I, S>(&self, args: I) -> Result<CommandOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.env.git(self.root(), args)
    }

    /// Creates a new non-bare git repository at `<root>/<name>` on branch `main`.
    pub fn init(&self, name: &str) -> Result<GitRepo> {
        let name = safe_name(name)?;
        let path = self.root().join(name);
        fs::create_dir_all(&path)?;
        self.env.git(&path, ["init", "-q", "-b", "main"])?;
        self.env.configure_local(&path)?;
        Ok(GitRepo {
            path,
            env: self.env.clone(),
        })
    }

    /// Creates a bare remote repository at `<root>/<name>` with `HEAD` pointing to `main`.
    pub fn bare_remote(&self, name: &str) -> Result<PathBuf> {
        let name = safe_name(name)?;
        let path = self.root().join(name);
        fs::create_dir_all(&path)?;
        self.env
            .git(&path, ["init", "-q", "--bare", "-b", "main"])?;
        self.env
            .git(&path, ["symbolic-ref", "HEAD", "refs/heads/main"])?;
        Ok(path)
    }

    /// Clones `remote` into `<root>/<name>` and returns the working repository.
    pub fn clone_remote(&self, remote: &Path, name: &str) -> Result<GitRepo> {
        let name = safe_name(name)?;
        let args = [
            OsString::from("clone"),
            OsString::from("-q"),
            remote.as_os_str().to_os_string(),
            OsString::from(name),
        ];
        self.env.git(self.root(), args)?;
        let path = self.root().join(name);
        self.env.configure_local(&path)?;
        Ok(GitRepo {
            path,
            env: self.env.clone(),
        })
    }

    /// Materializes a generated [`HistorySpec`] into a new repository at `<root>/<name>`.
    pub fn scripted_history(&self, name: &str, spec: &HistorySpec) -> Result<GitRepo> {
        let repo = self.init(name)?;
        spec.materialize(&repo)?;
        Ok(repo)
    }

    /// Creates a repository with a real merge conflict on `shared.txt` between `main` and `other`.
    ///
    /// The merge is left unresolved so tests can inspect `git status`, index stages or attempt
    /// conflict resolution. Call [`GitRepo::merge_abort`] or [`GitRepo::resolve_conflict`] to finish.
    pub fn conflict_fixture(&self, name: &str) -> Result<ConflictFixture> {
        let repo = self.init(name)?;
        repo.write_text("shared.txt", "line 1\nline 2\nline 3\n")?;
        repo.commit_all("base: shared.txt")?;

        repo.create_branch("other")?;
        repo.checkout("other")?;
        repo.write_text("shared.txt", "line 1\nother change\nline 3\n")?;
        repo.commit_all("other: edit shared.txt")?;

        repo.checkout("main")?;
        repo.write_text("shared.txt", "line 1\nmain change\nline 3\n")?;
        repo.commit_all("main: edit shared.txt")?;

        let MergeOutcome::Conflict(conflicted) = repo.merge("other")? else {
            return Err(TestError::Snapshot(
                "expected a merge conflict on shared.txt".to_owned(),
            ));
        };
        Ok(ConflictFixture {
            repo,
            branch: "other".to_owned(),
            conflicted,
        })
    }

    /// Creates a clean repo whose latest commit contains CRLF, no-newline-at-EOF, binary and
    /// renamed files — the edge cases Hallmark's diff engine must handle.
    pub fn edge_case_repo(&self, name: &str) -> Result<GitRepo> {
        let repo = self.init(name)?;
        repo.write_crlf("crlf.txt", &["alpha", "beta"])?;
        repo.write_no_newline_eof("no-eof.txt", "no trailing newline")?;
        repo.write_binary("blob.bin", &[0x00, 0x01, 0xff, 0xfe, b'A'])?;
        repo.write_text("original.txt", "rename me\n")?;
        repo.commit_all("base: edge cases")?;

        repo.write_crlf("crlf.txt", &["alpha", "beta", "gamma"])?;
        repo.write_no_newline_eof("no-eof.txt", "still no trailing newline")?;
        repo.write_binary("blob.bin", &[0x00, 0x01, 0xff, 0x00, b'B'])?;
        repo.rename("original.txt", "renamed.txt")?;
        repo.commit_all("edit edge cases")?;
        Ok(repo)
    }
}

impl Default for GitFixture {
    fn default() -> Self {
        Self::new().expect("create git fixture")
    }
}

/// Outcome of [`GitRepo::merge`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeOutcome {
    /// Merge completed cleanly; contains the new merge commit OID.
    Clean(String),
    /// Merge stopped with unmerged paths; contains the conflicted paths.
    Conflict(Vec<String>),
}

/// A scripted repository with an unresolved merge conflict.
#[derive(Clone, Debug)]
pub struct ConflictFixture {
    /// Working repository (merge in progress).
    pub repo: GitRepo,
    /// Branch merged into `main`.
    pub branch: String,
    /// Unmerged pathspecs reported by git.
    pub conflicted: Vec<String>,
}

/// Handle to a real git repository inside a [`GitFixture`].
#[derive(Clone, Debug)]
pub struct GitRepo {
    path: PathBuf,
    env: GitEnv,
}

impl GitRepo {
    /// Working-tree root.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Runs `git` in this repository, failing on a non-zero exit status.
    pub fn git<I, S>(&self, args: I) -> Result<CommandOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.env.git(&self.path, args)
    }

    /// Runs `git` in this repository and returns the output even on a non-zero exit status.
    pub fn git_raw<I, S>(&self, args: I) -> Result<CommandOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.env.git_output(&self.path, args)
    }

    /// Absolute path of this repository's `.git` directory.
    pub fn git_dir(&self) -> Result<PathBuf> {
        let out = self.git(["rev-parse", "--absolute-git-dir"])?;
        Ok(PathBuf::from(out.stdout_trimmed()))
    }

    /// Creates parent directories for `rel` inside the working tree.
    pub fn mkdir(&self, rel: impl AsRef<Path>) -> Result<()> {
        let rel = safe_rel_path(rel.as_ref())?;
        fs::create_dir_all(self.path.join(rel))?;
        Ok(())
    }

    fn file_path(&self, rel: impl AsRef<Path>) -> Result<(PathBuf, String)> {
        let rel = safe_rel_path(rel.as_ref())?;
        let full = self.path.join(&rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok((full, rel))
    }

    /// Writes raw bytes (including NULs) to a file relative to the working tree.
    pub fn write_file(&self, rel: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> Result<()> {
        let (full, _) = self.file_path(rel)?;
        fs::write(full, bytes)?;
        Ok(())
    }

    /// Writes UTF-8 text verbatim to a file relative to the working tree.
    pub fn write_text(&self, rel: impl AsRef<Path>, text: &str) -> Result<()> {
        self.write_file(rel, text.as_bytes())
    }

    /// Writes lines joined and terminated with CRLF (`\r\n`) to exercise Windows line endings.
    pub fn write_crlf(&self, rel: impl AsRef<Path>, lines: &[&str]) -> Result<()> {
        let mut content = String::new();
        for line in lines {
            content.push_str(line);
            content.push_str("\r\n");
        }
        self.write_text(rel, &content)
    }

    /// Writes text guaranteed not to end with `\n` or `\r` (no newline at EOF).
    pub fn write_no_newline_eof(&self, rel: impl AsRef<Path>, text: &str) -> Result<()> {
        self.write_text(rel, text.trim_end_matches(['\n', '\r']))
    }

    /// Writes binary bytes to a file relative to the working tree.
    pub fn write_binary(&self, rel: impl AsRef<Path>, bytes: &[u8]) -> Result<()> {
        self.write_file(rel, bytes)
    }

    /// Appends bytes to a file (creating it if needed).
    pub fn append_file(&self, rel: impl AsRef<Path>, bytes: &[u8]) -> Result<()> {
        let (full, _) = self.file_path(rel)?;
        let mut file = OpenOptions::new().create(true).append(true).open(full)?;
        file.write_all(bytes)?;
        Ok(())
    }

    /// Deletes a tracked or untracked file from the working tree.
    pub fn delete_file(&self, rel: impl AsRef<Path>) -> Result<()> {
        let rel = safe_rel_path(rel.as_ref())?;
        fs::remove_file(self.path.join(rel))?;
        Ok(())
    }

    /// Renames a file in the working tree and index using `git mv` (portable across OSes).
    pub fn rename(&self, from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<()> {
        let from = safe_rel_path(from.as_ref())?;
        let to = safe_rel_path(to.as_ref())?;
        if let Some(parent) = self.path.join(&to).parent() {
            fs::create_dir_all(parent)?;
        }
        self.git(["mv", "-f", "--", &from, &to])?;
        Ok(())
    }

    /// Stages a single pathspec (`git add -- <pathspec>`).
    pub fn stage(&self, pathspec: &str) -> Result<()> {
        self.git(["add", "--", pathspec])?;
        Ok(())
    }

    /// Stages all working-tree changes (`git add -A`).
    pub fn stage_all(&self) -> Result<()> {
        self.git(["add", "-A"])?;
        Ok(())
    }

    /// Unstages everything in the index (`git reset -q`); requires an existing `HEAD`.
    pub fn unstage_all(&self) -> Result<()> {
        self.git(["reset", "-q"])?;
        Ok(())
    }

    /// Commits the staged tree with deterministic metadata; allows empty commits.
    pub fn commit(&self, message: &str) -> Result<String> {
        self.git(["commit", "-q", "--allow-empty", "-m", message])?;
        self.head()
    }

    /// Stages all changes and commits them; returns the new commit OID.
    pub fn commit_all(&self, message: &str) -> Result<String> {
        self.stage_all()?;
        self.commit(message)
    }

    /// Current `HEAD` commit OID.
    pub fn head(&self) -> Result<String> {
        Ok(self.git(["rev-parse", "HEAD"])?.stdout_trimmed().to_owned())
    }

    /// Short name of the currently checked-out branch.
    pub fn branch(&self) -> Result<String> {
        Ok(self
            .git(["symbolic-ref", "--short", "HEAD"])?
            .stdout_trimmed()
            .to_owned())
    }

    /// Creates a branch at the current `HEAD` without switching to it.
    pub fn create_branch(&self, name: &str) -> Result<()> {
        self.git(["branch", safe_name(name)?])?;
        Ok(())
    }

    /// Checks out an existing branch, tag or commit.
    pub fn checkout(&self, target: &str) -> Result<()> {
        self.git(["checkout", "-q", target])?;
        Ok(())
    }

    /// Creates and checks out a new branch.
    pub fn checkout_new(&self, name: &str) -> Result<()> {
        self.git(["checkout", "-q", "-b", safe_name(name)?])?;
        Ok(())
    }

    /// Creates a lightweight tag at `HEAD`.
    pub fn tag(&self, name: &str) -> Result<()> {
        self.git(["tag", safe_name(name)?])?;
        Ok(())
    }

    /// Resets `HEAD` (and working tree) to `rev` with `git reset --hard`.
    pub fn reset_hard(&self, rev: &str) -> Result<()> {
        self.git(["reset", "-q", "--hard", rev])?;
        Ok(())
    }

    /// Merges `branch` into `HEAD` with `--no-ff --no-edit`, reporting conflicts as data.
    pub fn merge(&self, branch: &str) -> Result<MergeOutcome> {
        let result = self.git_raw(["merge", "--no-ff", "--no-edit", branch])?;
        if result.success() {
            return Ok(MergeOutcome::Clean(self.head()?));
        }
        let conflicted = self.conflicting_files()?;
        if conflicted.is_empty() {
            return Err(TestError::Command(Box::new(crate::error::CommandFailure {
                program: "git".to_owned(),
                args: vec![
                    "merge".to_owned(),
                    "--no-ff".to_owned(),
                    "--no-edit".to_owned(),
                    branch.to_owned(),
                ],
                cwd: self.path.clone(),
                status: Some(result.status),
                stdout: result.stdout,
                stderr: result.stderr,
            })));
        }
        Ok(MergeOutcome::Conflict(conflicted))
    }

    /// Aborts an in-progress merge.
    pub fn merge_abort(&self) -> Result<()> {
        self.git(["merge", "--abort"])?;
        Ok(())
    }

    /// Lists unmerged paths in the index.
    pub fn conflicting_files(&self) -> Result<Vec<String>> {
        let out = self.git(["diff", "--name-only", "--diff-filter=U"])?;
        Ok(lines(&out.stdout))
    }

    /// Resolves a conflicted path by writing `content` and staging it.
    pub fn resolve_conflict(&self, rel: impl AsRef<Path>, content: &[u8]) -> Result<()> {
        let rel = safe_rel_path(rel.as_ref())?;
        self.write_file(&rel, content)?;
        self.git(["add", "--", &rel])?;
        Ok(())
    }

    /// Adds a named remote pointing to `url`.
    pub fn add_remote(&self, name: &str, url: &Path) -> Result<()> {
        let args = [
            OsString::from("remote"),
            OsString::from("add"),
            OsString::from(safe_name(name)?),
            url.as_os_str().to_os_string(),
        ];
        self.git(args)?;
        Ok(())
    }

    /// Pushes `refspec` to the named remote.
    pub fn push(&self, remote: &str, refspec: &str) -> Result<()> {
        self.git(["push", "-q", remote, refspec])?;
        Ok(())
    }

    /// Fetches all refs from the named remote.
    pub fn fetch(&self, remote: &str) -> Result<()> {
        self.git(["fetch", "-q", remote])?;
        Ok(())
    }

    /// Sets the upstream tracking branch for a local branch.
    pub fn set_upstream(&self, local_branch: &str, remote: &str) -> Result<()> {
        self.git([
            "branch",
            "--set-upstream-to",
            &format!("{remote}/{local_branch}"),
            local_branch,
        ])?;
        Ok(())
    }

    /// Returns `(ahead, behind)` relative to the configured upstream of `HEAD`.
    pub fn ahead_behind(&self) -> Result<(usize, usize)> {
        let out = self.git(["rev-list", "--left-right", "--count", "HEAD...@{upstream}"])?;
        let mut counts = out.stdout_trimmed().split_whitespace();
        let ahead = counts
            .next()
            .ok_or_else(|| TestError::Snapshot("missing ahead count".to_owned()))?
            .parse()
            .map_err(|_| TestError::Snapshot("invalid ahead count".to_owned()))?;
        let behind = counts
            .next()
            .ok_or_else(|| TestError::Snapshot("missing behind count".to_owned()))?
            .parse()
            .map_err(|_| TestError::Snapshot("invalid behind count".to_owned()))?;
        Ok((ahead, behind))
    }

    /// Porcelain v1 status output.
    pub fn status(&self) -> Result<String> {
        Ok(self.git(["status", "--porcelain"])?.stdout)
    }

    /// Commit subjects from oldest to newest (`%h %s`).
    pub fn log(&self) -> Result<Vec<String>> {
        Ok(lines(&self.git(["log", "--format=%h %s"])?.stdout))
    }

    /// Commit OIDs from oldest to newest.
    pub fn commit_oids(&self) -> Result<Vec<String>> {
        Ok(lines(&self.git(["rev-list", "--reverse", "HEAD"])?.stdout))
    }
}

fn lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}
