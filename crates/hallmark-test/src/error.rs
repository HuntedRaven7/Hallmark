//! Error type shared by the fixture, strategy and headless helpers.

use std::fmt;
use std::path::PathBuf;
use std::process::ExitStatus;

/// Result alias used throughout `hallmark-test`.
pub type Result<T> = std::result::Result<T, TestError>;

/// Detailed context of a failed `git`, `jj` or `hallmark-app` invocation.
#[derive(Debug)]
pub struct CommandFailure {
    /// Executable name (`git`, `jj` or `hallmark-app`).
    pub program: String,
    /// Arguments passed to the executable.
    pub args: Vec<String>,
    /// Working directory of the process.
    pub cwd: PathBuf,
    /// Exit status, if the process started.
    pub status: Option<ExitStatus>,
    /// Captured standard output (lossily decoded).
    pub stdout: String,
    /// Captured standard error (lossily decoded).
    pub stderr: String,
}

/// Failure of a test-harness operation, with enough context to diagnose CI runs.
#[derive(Debug)]
pub enum TestError {
    /// A filesystem or process-spawn error.
    Io(std::io::Error),
    /// A JSON encode/decode error.
    Json(serde_json::Error),
    /// A required external executable (`git`, `jj`, `hallmark-app`) was not found.
    MissingTool(String),
    /// A path was unsafe or malformed for a fixture (absolute, `..`, `.git`, ...).
    InvalidPath(String),
    /// A `git`, `jj` or app invocation exited unsuccessfully (boxed to keep `Result` small).
    Command(Box<CommandFailure>),
    /// A rendered PNG or baseline snapshot could not be parsed or matched.
    Snapshot(String),
    /// An element-tree assertion failed.
    Tree(String),
}

impl fmt::Display for TestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Json(e) => write!(f, "JSON error: {e}"),
            Self::MissingTool(tool) => write!(f, "required tool not found: {tool}"),
            Self::InvalidPath(p) => write!(f, "invalid fixture path: {p}"),
            Self::Command(failure) => {
                write!(
                    f,
                    "`{}` failed in {}:",
                    failure.program,
                    failure.cwd.display()
                )?;
                for arg in &failure.args {
                    write!(f, " {arg}")?;
                }
                if let Some(status) = failure.status {
                    write!(f, " (exit {status})")?;
                }
                if !failure.stdout.is_empty() {
                    write!(f, "\nstdout: {}", failure.stdout.trim())?;
                }
                if !failure.stderr.is_empty() {
                    write!(f, "\nstderr: {}", failure.stderr.trim())?;
                }
                Ok(())
            }
            Self::Snapshot(msg) => write!(f, "snapshot error: {msg}"),
            Self::Tree(msg) => write!(f, "element tree error: {msg}"),
        }
    }
}

impl std::error::Error for TestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Json(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for TestError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for TestError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

/// Captured output of an external process.
#[derive(Clone, Debug)]
pub struct CommandOutput {
    /// Process exit status.
    pub status: ExitStatus,
    /// Captured standard output, lossily decoded as UTF-8.
    pub stdout: String,
    /// Captured standard error, lossily decoded as UTF-8.
    pub stderr: String,
}

impl CommandOutput {
    /// Returns `true` when the process exited successfully.
    #[must_use]
    pub fn success(&self) -> bool {
        self.status.success()
    }

    /// Returns the trimmed stdout.
    #[must_use]
    pub fn stdout_trimmed(&self) -> &str {
        self.stdout.trim()
    }
}
