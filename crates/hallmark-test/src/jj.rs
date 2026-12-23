//! Optional `jj` fixture helpers for the M2 conformance suite.
//!
//! CI installs `jj` v0.48.0 on Linux, macOS and Windows, but local developer
//! machines may not have it. Tests using this module should gate on
//! [`is_available`] or pattern-match on [`JjFixture::new`] returning `Ok(None)`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{CommandOutput, Result};
use crate::git::GitFixture;
use crate::process;

/// Returns `true` when a `jj` binary is discoverable on `PATH`.
#[must_use]
pub fn is_available() -> bool {
    Command::new("jj")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// A colocated `jj` + `git` repository inside a temporary fixture directory.
#[derive(Clone, Debug)]
pub struct JjFixture {
    git: GitFixture,
    repo: PathBuf,
}

impl JjFixture {
    /// Creates a colocated jj repository, or returns `Ok(None)` when `jj` is not on `PATH`.
    pub fn new() -> Result<Option<Self>> {
        if !is_available() {
            return Ok(None);
        }
        let git = GitFixture::new()?;
        let path = git.root().join("jj-repo");
        fs::create_dir_all(&path)?;
        let env = Vec::<(OsString, OsString)>::new();
        let args = [
            OsString::from("git"),
            OsString::from("init"),
            OsString::from("--colocate"),
            OsString::from("jj-repo"),
        ];
        process::run("jj", git.root(), args, &env)?;
        Ok(Some(Self { git, repo: path }))
    }

    /// Root of the enclosing fixture directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        self.git.root()
    }

    /// Working copy root of the jj repository.
    #[must_use]
    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// Underlying git fixture (useful for conformance checks on the colocated git repo).
    #[must_use]
    pub fn git(&self) -> &GitFixture {
        &self.git
    }

    /// Runs `jj` in the repository, returning output even on a non-zero exit status.
    pub fn jj_raw<I, S>(&self, args: I) -> Result<CommandOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let env = Vec::<(OsString, OsString)>::new();
        process::output("jj", &self.repo, args, &env)
    }

    /// Runs `jj` in the repository, failing on a non-zero exit status.
    pub fn jj<I, S>(&self, args: I) -> Result<CommandOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let env = Vec::<(OsString, OsString)>::new();
        process::run("jj", &self.repo, args, &env)
    }

    /// Writes a UTF-8 file inside the jj working copy.
    pub fn write_text(&self, rel: &str, content: &str) -> Result<()> {
        let path = self.repo.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        Ok(())
    }

    /// Describes the current change.
    pub fn describe(&self, message: &str) -> Result<()> {
        self.jj(["describe", "-m", message])?;
        Ok(())
    }

    /// Creates a new empty change on top of the current one.
    pub fn new_change(&self) -> Result<()> {
        self.jj(["new"])?;
        Ok(())
    }

    /// Creates a bookmark at the current change.
    pub fn bookmark_create(&self, name: &str) -> Result<()> {
        self.jj(["bookmark", "create", name])?;
        Ok(())
    }

    /// Exports bookmarks to the colocated git repository.
    pub fn git_export(&self) -> Result<()> {
        self.jj(["git", "export"])?;
        Ok(())
    }

    /// Short one-line log of visible changes.
    pub fn log(&self) -> Result<Vec<String>> {
        Ok(self
            .jj([
                "log",
                "--no-graph",
                "-T",
                "change_id.short() ++ \" \" ++ description.first_line() ++ \"\\n\"",
            ])?
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }
}
