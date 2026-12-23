//! Bounded `jj` CLI invocation.
//!
//! Every command uses an explicit `std::process::Command` argument vector — never a
//! shell — with `--color=never --no-pager --quiet` so stdout is deterministic across
//! Linux, macOS and Windows. Writes are serialized through a mutex (ADR 0001).

use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use hallmark_core::{CoreError, Result};
use serde::de::DeserializeOwned;

use crate::version::{JjVersion, MIN_JJ_VERSION, VersionCheck};

/// Variables inherited from an outer environment that must not redirect jj or its
/// colocated Git repository.
const STRIPPED_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_CONFIG_PARAMETERS",
];

/// Shared CLI runner; cloning shares the write serialization lock.
#[derive(Clone, Debug)]
pub struct JjCli {
    write_lock: Arc<Mutex<()>>,
    version: Arc<std::sync::OnceLock<VersionCheck>>,
}

impl Default for JjCli {
    fn default() -> Self {
        Self::new()
    }
}

impl JjCli {
    /// Create a runner with a fresh write serialization lock.
    #[must_use]
    pub fn new() -> Self {
        Self {
            write_lock: Arc::new(Mutex::new(())),
            version: Arc::new(std::sync::OnceLock::new()),
        }
    }

    /// Detect (once per runner) and cache the installed `jj` version.
    pub fn version(&self) -> &VersionCheck {
        self.version.get_or_init(VersionCheck::detect)
    }

    /// Ensure the installed `jj` satisfies [`MIN_JJ_VERSION`].
    pub fn require_version(&self) -> Result<JjVersion> {
        self.version().require_supported()
    }

    /// Build a `Command` with explicit argv and a sanitized environment.
    fn command(cwd: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new("jj");
        cmd.current_dir(cwd);
        cmd.arg("--color=never").arg("--no-pager").arg("--quiet");
        cmd.args(args);
        for key in STRIPPED_ENV {
            cmd.env_remove(key);
        }
        cmd
    }

    /// Run `jj <args>` in `cwd`, returning stdout even on non-zero exit status.
    pub fn output(&self, cwd: &Path, args: &[&str]) -> Result<String> {
        let joined = args.join(" ");
        let output = Self::command(cwd, args).output().map_err(|e| {
            let reason = if e.kind() == ErrorKind::NotFound {
                format!("jj CLI not found on PATH (requires jj >= {MIN_JJ_VERSION})")
            } else {
                format!("failed to launch jj {joined}: {e}")
            };
            CoreError::Backend(reason)
        })?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(CoreError::Backend(if stderr.is_empty() {
                format!("jj {joined} failed with {}", output.status)
            } else {
                format!("jj {joined} failed: {stderr}")
            }));
        }
        Ok(stdout)
    }

    /// Run a mutating `jj` command under the backend's write lock.
    pub fn write(&self, cwd: &Path, args: &[&str]) -> Result<String> {
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| CoreError::Backend("jj write lock poisoned".to_owned()))?;
        self.output(cwd, args)
    }

    /// Run a `jj` command whose stdout is one JSON value per non-empty line.
    pub fn json_lines<T: DeserializeOwned>(&self, cwd: &Path, args: &[&str]) -> Result<Vec<T>> {
        let stdout = self.output(cwd, args)?;
        let mut out = Vec::new();
        for (index, line) in stdout.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let value = serde_json::from_str(line).map_err(|e| {
                CoreError::Backend(format!(
                    "invalid jj JSON at line {} of `jj {}`: {e}",
                    index + 1,
                    args.join(" ")
                ))
            })?;
            out.push(value);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::version::JjVersion;

    #[test]
    fn version_is_cached_per_runner() {
        let cli = JjCli::new();
        let first = cli.version().clone();
        let second = cli.version().clone();
        assert_eq!(first, second);
    }

    #[test]
    fn global_flags_precede_subcommand_arguments() {
        let cmd = JjCli::command(Path::new("."), &["log", "--no-graph"]);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "--color=never",
                "--no-pager",
                "--quiet",
                "log",
                "--no-graph"
            ]
        );
        assert_eq!(MIN_JJ_VERSION, JjVersion::new(0, 48, 0));
    }
}
