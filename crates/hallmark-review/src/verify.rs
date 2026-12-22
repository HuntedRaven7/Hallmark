//! Verification runner: per-repo configured test commands, streaming output,
//! cancellation and results recorded against the exact commit or diff that ran.
//!
//! Commands are executed with an explicit argument vector (never a shell) in a
//! worker thread; stdout and stderr are streamed line by line to an optional
//! [`OutputSink`] while a [`CancelToken`] / [`VerificationHandle`] can terminate
//! the child process at any time.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hallmark_core::Diff;
use serde::{Deserialize, Serialize};

use crate::{Result, ReviewError};

/// One configured test/check command for a repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyCommand {
    /// Display name, e.g. `"cargo test"`.
    pub name: String,
    /// Executable on `PATH` (or an absolute path), e.g. `"cargo"`.
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Repo-relative working directory, if not the repo root.
    pub cwd: Option<String>,
    /// Extra environment variables for this command.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional timeout in seconds.
    pub timeout_secs: Option<u64>,
}

impl VerifyCommand {
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        program: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            name: name.into(),
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            cwd: None,
            env: BTreeMap::new(),
            timeout_secs: None,
        }
    }

    fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() || self.program.trim().is_empty() {
            return Err(ReviewError::InvalidConfig(
                "verify command requires non-empty name and program".to_owned(),
            ));
        }
        if self.program.contains('\0') || self.args.iter().any(|arg| arg.contains('\0')) {
            return Err(ReviewError::InvalidConfig(
                "verify command contains NUL byte".to_owned(),
            ));
        }
        if let Some(cwd) = &self.cwd {
            if cwd.is_empty() || Path::new(cwd).is_absolute() || cwd.starts_with(['/', '\\']) {
                return Err(ReviewError::InvalidConfig(format!(
                    "verify command cwd must be repo-relative: {cwd}"
                )));
            }
            let mut parts = cwd.split(['/', '\\']);
            if parts.any(|part| part == ".." || part.contains(':')) {
                return Err(ReviewError::InvalidConfig(format!(
                    "verify command cwd escapes repo root: {cwd}"
                )));
            }
        }
        Ok(())
    }
}

/// Per-repo verification configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VerifyConfig {
    pub commands: Vec<VerifyCommand>,
    /// Stop after the first command that does not pass.
    pub stop_on_failure: bool,
}

impl VerifyConfig {
    #[must_use]
    pub fn for_command(command: VerifyCommand) -> Self {
        Self {
            commands: vec![command],
            stop_on_failure: true,
        }
    }

    /// Conservative auto-detection based on manifest files present in `root`.
    #[must_use]
    pub fn detect(root: &Path) -> Self {
        let mut commands = Vec::new();
        if root.join("Cargo.toml").is_file() {
            commands.push(VerifyCommand::new(
                "cargo test",
                "cargo",
                ["test", "--locked"],
            ));
        }
        if root.join("package.json").is_file() {
            commands.push(VerifyCommand::new("npm test", "npm", ["test"]));
        }
        if root.join("go.mod").is_file() {
            commands.push(VerifyCommand::new("go test", "go", ["test", "./..."]));
        }
        Self {
            commands,
            stop_on_failure: true,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.commands.is_empty() {
            return Err(ReviewError::InvalidConfig(
                "no verify commands configured".to_owned(),
            ));
        }
        for command in &self.commands {
            command.validate()?;
        }
        Ok(())
    }
}

/// Stable, deterministic digest of a [`Diff`], used to identify exactly what ran.
///
/// Uses two FNV-1a passes over the canonical JSON encoding of the diff. This is
/// a content identifier for staleness detection, not a cryptographic signature.
#[must_use]
pub fn diff_digest(diff: &Diff) -> String {
    let bytes = serde_json::to_vec(diff).unwrap_or_default();
    let mut h1 = 0xcbf29ce484222325_u64;
    let mut h2 = 0x9e3779b97f4a7c15_u64;
    for &byte in &bytes {
        h1 = (h1 ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    }
    for &byte in bytes.iter().rev() {
        h2 = (h2 ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    }
    format!("{h1:016x}{h2:016x}")
}

/// The exact commit or diff snapshot a verification ran against.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyTarget {
    Commit { commit_id: String },
    Diff { digest: String },
}

impl VerifyTarget {
    #[must_use]
    pub fn from_commit(commit_id: impl Into<String>) -> Self {
        Self::Commit {
            commit_id: commit_id.into(),
        }
    }

    #[must_use]
    pub fn from_diff(diff: &Diff) -> Self {
        Self::Diff {
            digest: diff_digest(diff),
        }
    }
}

/// Which stream an output line came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    Stdout,
    Stderr,
    /// Runner-generated progress line (e.g. command start/cancel).
    System,
}

/// One streamed line of verification output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputEvent {
    pub run_id: String,
    pub command: String,
    pub stream: OutputStream,
    pub line: String,
}

/// Callback receiving streamed output as it is produced.
pub type OutputSink = Arc<dyn Fn(OutputEvent) + Send + Sync>;

/// Outcome of a single configured command.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOutcome {
    #[default]
    Passed,
    Failed,
    Cancelled,
    Error,
}

/// Recorded result of a single configured command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResult {
    pub command_name: String,
    pub program: String,
    pub args: Vec<String>,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub outcome: CommandOutcome,
    pub started_at: i64,
    pub finished_at: i64,
}

impl CommandResult {
    #[must_use]
    pub fn passed(&self) -> bool {
        self.outcome == CommandOutcome::Passed
    }
}

/// Overall status of a verification run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    #[default]
    Passed,
    Failed,
    Cancelled,
    Error,
}

/// A complete verification result recorded against an exact [`VerifyTarget`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    pub id: String,
    pub target: VerifyTarget,
    /// Repo-relative/forward-slash root path of the working tree.
    pub root: String,
    pub results: Vec<CommandResult>,
    pub status: VerificationStatus,
    /// Unix seconds.
    pub started_at: i64,
    /// Unix seconds.
    pub finished_at: i64,
    /// True when the diff/commit changed since this run (or it was explicitly invalidated).
    pub stale: bool,
}

impl Verification {
    /// True when this result does not apply to `current` (or was marked stale).
    #[must_use]
    pub fn is_stale_for(&self, current: &VerifyTarget) -> bool {
        self.stale || &self.target != current
    }

    /// Mark this result stale.
    pub fn mark_stale(&mut self) {
        self.stale = true;
    }

    /// Human-readable combined output for display next to the diff.
    #[must_use]
    pub fn combined_output(&self) -> String {
        let mut out = String::new();
        for result in &self.results {
            out.push_str(&format!("$ {} {:?}\n", result.command_name, result.args));
            if !result.stdout.is_empty() {
                out.push_str(&result.stdout);
                if !result.stdout.ends_with('\n') {
                    out.push('\n');
                }
            }
            if !result.stderr.is_empty() {
                out.push_str(&result.stderr);
                if !result.stderr.ends_with('\n') {
                    out.push('\n');
                }
            }
            out.push_str(&format!("exit: {:?}\n", result.outcome));
        }
        out
    }
}

/// Shared cancellation flag for a verification run or handle.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Inputs for a verification run.
#[derive(Clone, Debug)]
pub struct VerifyRequest {
    pub root: std::path::PathBuf,
    pub config: VerifyConfig,
    pub target: VerifyTarget,
    /// Extra environment variables applied to every command.
    pub env: BTreeMap<String, String>,
}

impl VerifyRequest {
    #[must_use]
    pub fn new(
        root: impl Into<std::path::PathBuf>,
        config: VerifyConfig,
        target: VerifyTarget,
    ) -> Self {
        Self {
            root: root.into(),
            config,
            target,
            env: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = env;
        self
    }
}

/// Handle to a verification running on a background thread.
#[derive(Debug)]
pub struct VerificationHandle {
    cancel: CancelToken,
    join: JoinHandle<Result<Verification>>,
}

impl VerificationHandle {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Wait for the background run and return its recorded verification.
    pub fn wait(self) -> Result<Verification> {
        self.join
            .join()
            .map_err(|_| ReviewError::Command("verification thread panicked".to_owned()))?
    }
}

/// Runs configured verification commands, streaming output and recording results.
#[derive(Clone, Default)]
pub struct VerifyRunner {
    sink: Option<OutputSink>,
    next_id: Arc<AtomicU64>,
}

impl fmt::Debug for VerifyRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifyRunner")
            .field("has_sink", &self.sink.is_some())
            .finish()
    }
}

impl VerifyRunner {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach a sink that receives every streamed output line in real time.
    #[must_use]
    pub fn with_sink(sink: OutputSink) -> Self {
        Self {
            sink: Some(sink),
            next_id: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Run all configured commands synchronously.
    pub fn run(&self, request: VerifyRequest) -> Result<Verification> {
        self.run_with_cancel(request, CancelToken::new())
    }

    /// Run with a token that can be cancelled from another thread.
    pub fn run_with_cancel(
        &self,
        request: VerifyRequest,
        cancel: CancelToken,
    ) -> Result<Verification> {
        request.config.validate()?;
        let run_id = format!("verify-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let started_at = now_secs();
        let mut results = Vec::new();

        for command in &request.config.commands {
            if cancel.is_cancelled() {
                emit(
                    &self.sink,
                    OutputEvent {
                        run_id: run_id.clone(),
                        command: command.name.clone(),
                        stream: OutputStream::System,
                        line: "cancelled before start".to_owned(),
                    },
                );
                results.push(cancelled_result(command, started_at));
                break;
            }
            emit(
                &self.sink,
                OutputEvent {
                    run_id: run_id.clone(),
                    command: command.name.clone(),
                    stream: OutputStream::System,
                    line: format!("running {}", command.program),
                },
            );
            let result = self.execute(&run_id, command, &request, &cancel);
            let stop =
                (request.config.stop_on_failure && !result.passed()) || cancel.is_cancelled();
            results.push(result);
            if stop {
                break;
            }
        }

        let status = aggregate_status(&results);
        Ok(Verification {
            id: run_id,
            target: request.target,
            root: request.root.to_string_lossy().replace('\\', "/"),
            results,
            status,
            started_at,
            finished_at: now_secs(),
            stale: false,
        })
    }

    /// Spawn the verification on a background thread; returns a handle supporting
    /// cancellation and waiting.
    #[must_use]
    pub fn start(&self, request: VerifyRequest) -> VerificationHandle {
        let cancel = CancelToken::new();
        let runner = self.clone();
        let token = cancel.clone();
        let join = thread::spawn(move || runner.run_with_cancel(request, token));
        VerificationHandle { cancel, join }
    }

    fn execute(
        &self,
        run_id: &str,
        command: &VerifyCommand,
        request: &VerifyRequest,
        cancel: &CancelToken,
    ) -> CommandResult {
        let started_at = now_secs();
        let started_instant = Instant::now();
        let cwd = match &command.cwd {
            Some(rel) => request.root.join(rel),
            None => request.root.clone(),
        };
        let mut process = Command::new(&command.program);
        process
            .args(&command.args)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in &request.env {
            process.env(key, value);
        }
        for (key, value) in &command.env {
            process.env(key, value);
        }

        let mut child = match process.spawn() {
            Ok(child) => child,
            Err(err) => {
                emit(
                    &self.sink,
                    OutputEvent {
                        run_id: run_id.to_owned(),
                        command: command.name.clone(),
                        stream: OutputStream::System,
                        line: format!("failed to start {}: {err}", command.program),
                    },
                );
                return CommandResult {
                    command_name: command.name.clone(),
                    program: command.program.clone(),
                    args: command.args.clone(),
                    exit_code: None,
                    stdout: String::new(),
                    stderr: err.to_string(),
                    outcome: CommandOutcome::Error,
                    started_at,
                    finished_at: now_secs(),
                };
            }
        };

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (tx, rx) = mpsc::channel::<OutputEvent>();
        let stdout_thread = spawn_reader(
            OutputStream::Stdout,
            run_id.to_owned(),
            command.name.clone(),
            stdout,
            tx.clone(),
        );
        let stderr_thread = spawn_reader(
            OutputStream::Stderr,
            run_id.to_owned(),
            command.name.clone(),
            stderr,
            tx,
        );
        let (control_tx, control_rx) = mpsc::channel::<Control>();

        let worker = thread::spawn(move || {
            let mut signaled = None;
            loop {
                match control_rx.try_recv() {
                    Ok(Control::Cancel) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    Ok(Control::Stop) | Err(mpsc::TryRecvError::Disconnected) => {
                        let _ = child.wait();
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                }
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => thread::sleep(Duration::from_millis(10)),
                    Err(err) => {
                        signaled = Some(err.to_string());
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
            let exit_code = child.wait().ok().and_then(|status| status.code());
            (
                signaled,
                exit_code,
                stdout_thread.join().unwrap_or_default(),
                stderr_thread.join().unwrap_or_default(),
            )
        });

        let timeout = command
            .timeout_secs
            .map(|secs| started_instant + Duration::from_secs(secs));
        let mut timed_out = false;
        let mut cancelled = false;
        let mut stop_signal = Control::Stop;
        loop {
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(event) => emit(&self.sink, event),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if cancel.is_cancelled() {
                        cancelled = true;
                        stop_signal = Control::Cancel;
                        break;
                    }
                    if timeout.is_some_and(|deadline| Instant::now() >= deadline) {
                        timed_out = true;
                        stop_signal = Control::Cancel;
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let _ = control_tx.send(stop_signal);
        let (signaled, exit_code, stdout, stderr) =
            worker
                .join()
                .unwrap_or((None, None, String::new(), String::new()));
        // Drain any tail events produced before the reader threads exited.
        while let Ok(event) = rx.try_recv() {
            emit(&self.sink, event);
        }

        let mut stderr = stderr;
        if timed_out {
            emit(
                &self.sink,
                OutputEvent {
                    run_id: run_id.to_owned(),
                    command: command.name.clone(),
                    stream: OutputStream::System,
                    line: "verification timed out".to_owned(),
                },
            );
            if let Some(secs) = command.timeout_secs {
                stderr.push_str(&format!("verification timed out after {secs}s\n"));
            }
        } else if cancelled {
            emit(
                &self.sink,
                OutputEvent {
                    run_id: run_id.to_owned(),
                    command: command.name.clone(),
                    stream: OutputStream::System,
                    line: "verification cancelled".to_owned(),
                },
            );
        }

        let outcome = if timed_out || cancelled || stop_signal == Control::Cancel {
            CommandOutcome::Cancelled
        } else if let Some(message) = signaled {
            if !stderr.contains(&message) {
                stderr.push_str(&message);
                stderr.push('\n');
            }
            CommandOutcome::Error
        } else if exit_code.unwrap_or(1) != 0 {
            CommandOutcome::Failed
        } else {
            CommandOutcome::Passed
        };

        CommandResult {
            command_name: command.name.clone(),
            program: command.program.clone(),
            args: command.args.clone(),
            exit_code,
            stdout,
            stderr,
            outcome,
            started_at,
            finished_at: now_secs(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Control {
    Cancel,
    Stop,
}

fn spawn_reader<R: std::io::Read + Send + 'static>(
    stream: OutputStream,
    run_id: String,
    command: String,
    reader: Option<R>,
    tx: mpsc::Sender<OutputEvent>,
) -> JoinHandle<String> {
    thread::spawn(move || {
        let mut collected = String::new();
        let Some(reader) = reader else {
            return collected;
        };
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { break };
            collected.push_str(&line);
            collected.push('\n');
            let _ = tx.send(OutputEvent {
                run_id: run_id.clone(),
                command: command.clone(),
                stream,
                line,
            });
        }
        collected
    })
}

fn emit(sink: &Option<OutputSink>, event: OutputEvent) {
    if let Some(sink) = sink {
        // A misbehaving UI sink must not abort the verification runner.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(event)));
    }
}

fn cancelled_result(command: &VerifyCommand, at: i64) -> CommandResult {
    CommandResult {
        command_name: command.name.clone(),
        program: command.program.clone(),
        args: command.args.clone(),
        exit_code: None,
        stdout: String::new(),
        stderr: String::new(),
        outcome: CommandOutcome::Cancelled,
        started_at: at,
        finished_at: now_secs(),
    }
}

fn aggregate_status(results: &[CommandResult]) -> VerificationStatus {
    if results.iter().any(|r| r.outcome == CommandOutcome::Error) {
        return VerificationStatus::Error;
    }
    if results
        .iter()
        .any(|r| r.outcome == CommandOutcome::Cancelled)
    {
        return VerificationStatus::Cancelled;
    }
    if results.iter().any(|r| r.outcome == CommandOutcome::Failed) {
        return VerificationStatus::Failed;
    }
    VerificationStatus::Passed
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// History of verification results with staleness tracking against the current
/// commit or diff.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VerificationStore {
    pub verifications: Vec<Verification>,
}

impl VerificationStore {
    pub fn record(&mut self, verification: Verification) {
        let target = verification.target.clone();
        for existing in &mut self.verifications {
            if existing.target != target {
                existing.stale = true;
            }
        }
        self.verifications.push(verification);
    }

    /// Mark any results that do not match `current` as stale. Returns `true` when
    /// the latest result is stale for `current`.
    pub fn sync_target(&mut self, current: &VerifyTarget) -> bool {
        for verification in &mut self.verifications {
            if &verification.target != current {
                verification.stale = true;
            }
        }
        self.latest().is_some_and(|v| v.is_stale_for(current))
    }

    /// Convenience wrapper for mutable diffs: staleness keyed by the diff digest.
    pub fn invalidate_if_diff_changed(&mut self, diff: &Diff) -> bool {
        self.sync_target(&VerifyTarget::from_diff(diff))
    }

    #[must_use]
    pub fn latest(&self) -> Option<&Verification> {
        self.verifications.last()
    }

    #[must_use]
    pub fn latest_fresh(&self) -> Option<&Verification> {
        self.verifications.iter().rev().find(|v| !v.stale)
    }

    #[must_use]
    pub fn for_target(&self, target: &VerifyTarget) -> Option<&Verification> {
        self.verifications
            .iter()
            .rev()
            .find(|v| &v.target == target && !v.stale)
    }

    pub fn clear(&mut self) {
        self.verifications.clear();
    }
}
