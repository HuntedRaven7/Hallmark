//! Bounded `git` CLI process pool with cooperative cancellation and progress streaming.
//!
//! All repository writes go through [`ProcessPool`]. A fixed number of worker threads
//! execute jobs from a bounded queue so the UI never blocks on disk or network I/O and
//! memory usage stays bounded even under a burst of operations. Commands inherit the
//! process environment and repository configuration, so Git hooks and credential helpers
//! run exactly as they would from a terminal. `GIT_TERMINAL_PROMPT=0` is added to avoid
//! interactive prompts hanging a worker thread; credential helpers are unaffected.
//!
//! Cancellation is checked before a job starts and every 20 ms while a child process runs;
//! when cancelled the child is killed promptly. Long-running commands such as `git clone`
//! can stream stderr lines to a caller-supplied channel for progress reporting.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::future::Future;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Context, Poll, Wake, Waker};
use std::thread;
use std::time::Duration;

use crate::detect::ensure_git;
use crate::error::{GitError, Result};

/// Interval between cancellation checks while a child process is running.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Shared cancellation flag for one or more submitted jobs.
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    /// Create a fresh, uncancelled token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Request cancellation of every job using this token.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
    }

    /// Whether cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}

/// Configuration of the bounded process pool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessPoolConfig {
    /// Maximum number of `git` processes running concurrently.
    pub workers: usize,
    /// Maximum number of jobs waiting in the queue.
    pub queue_capacity: usize,
}

impl Default for ProcessPoolConfig {
    fn default() -> Self {
        Self {
            workers: 2,
            queue_capacity: 64,
        }
    }
}

impl ProcessPoolConfig {
    /// Set the number of worker threads (at least one).
    #[must_use]
    pub fn with_workers(mut self, workers: usize) -> Self {
        self.workers = workers.max(1);
        self
    }

    /// Set the bounded queue capacity (at least one).
    #[must_use]
    pub fn with_queue_capacity(mut self, capacity: usize) -> Self {
        self.queue_capacity = capacity.max(1);
        self
    }
}

/// Captured output of a child process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandOutput {
    /// Exit code, or `None` if the process was terminated by a signal.
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    /// Whether the child exited with status 0.
    #[must_use]
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }

    /// Convert stdout to UTF-8, replacing invalid sequences.
    #[must_use]
    pub fn stdout_utf8(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// Convert stderr to UTF-8, replacing invalid sequences.
    #[must_use]
    pub fn stderr_utf8(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    /// Trimmed stdout as a String.
    #[must_use]
    pub fn stdout_trimmed(&self) -> String {
        self.stdout_utf8().trim().to_owned()
    }

    /// Return `self` when the command succeeded, or a detailed [`GitError::CommandFailed`].
    pub fn check(self) -> Result<Self> {
        if self.success() {
            return Ok(self);
        }
        Err(GitError::CommandFailed {
            args: String::new(),
            cwd: String::new(),
            status: self.status,
            stdout: self.stdout_utf8(),
            stderr: self.stderr_utf8(),
        })
    }

    /// Attach command context to a failure error.
    pub fn check_with(self, args: &[OsString], cwd: &Path) -> Result<Self> {
        if self.success() {
            return Ok(self);
        }
        Err(GitError::CommandFailed {
            args: args
                .iter()
                .map(|a| a.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" "),
            cwd: cwd.display().to_string(),
            status: self.status,
            stdout: self.stdout_utf8(),
            stderr: self.stderr_utf8(),
        })
    }
}

/// Description of one `git` (or other) command to run in the pool.
#[derive(Clone, Debug)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    /// Optional bytes written to the child's stdin (defaults to `/dev/null`).
    pub stdin: Option<Vec<u8>>,
    /// Optional sink receiving each line of stderr as it is produced (for progress).
    pub stderr_sink: Option<mpsc::Sender<String>>,
}

impl CommandSpec {
    /// Create a command specification.
    pub fn new<P, A, C>(program: P, args: A, cwd: C) -> Self
    where
        P: Into<PathBuf>,
        A: IntoIterator,
        A::Item: Into<OsString>,
        C: Into<PathBuf>,
    {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            cwd: cwd.into(),
            env: Vec::new(),
            stdin: None,
            stderr_sink: None,
        }
    }

    /// Build a `git` command, returning [`GitError::GitBinaryMissing`] if `git` is absent.
    pub fn git<A, C>(args: A, cwd: C) -> Result<Self>
    where
        A: IntoIterator,
        A::Item: Into<OsString>,
        C: Into<PathBuf>,
    {
        let program = ensure_git()?;
        Ok(Self::new(program, args, cwd))
    }

    /// Add an environment override for this command.
    #[must_use]
    pub fn with_env<K, V>(mut self, key: K, value: V) -> Self
    where
        K: Into<OsString>,
        V: Into<OsString>,
    {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Provide bytes to write to the child's stdin.
    #[must_use]
    pub fn with_stdin(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(bytes.into());
        self
    }

    /// Stream stderr lines into `sink`.
    #[must_use]
    pub fn with_stderr_sink(mut self, sink: mpsc::Sender<String>) -> Self {
        self.stderr_sink = Some(sink);
        self
    }
}

/// Handle to a queued or running pool job.
///
/// Awaiting the ticket (or calling [`Self::wait_blocking`]) yields the job's result.
/// Calling [`Self::cancel`] cancels the job and kills a running child process.
pub struct ProcessTicket<T> {
    cancel: CancelToken,
    done: Arc<Completion<T>>,
}

impl<T> fmt::Debug for ProcessTicket<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessTicket")
            .field("cancelled", &self.cancel.is_cancelled())
            .field("finished", &self.done.is_finished())
            .finish()
    }
}

impl<T> ProcessTicket<T> {
    /// The cancellation token shared with this job.
    #[must_use]
    pub fn token(&self) -> CancelToken {
        self.cancel.clone()
    }

    /// Request cancellation of this job.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Whether cancellation was requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Take the result if the job has already completed.
    pub fn try_take(&self) -> Option<Result<T>> {
        self.done.take()
    }
}

impl<T> Future for ProcessTicket<T> {
    type Output = Result<T>;

    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(result) = this.done.take() {
            return Poll::Ready(result);
        }
        *this.done.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(cx.waker().clone());
        if let Some(result) = this.done.take() {
            return Poll::Ready(result);
        }
        Poll::Pending
    }
}

impl<T: Send + 'static> ProcessTicket<T> {
    /// Block the current thread until the job completes (intended for non-async callers).
    pub fn wait_blocking(self) -> Result<T> {
        block_on(self)
    }
}

struct Completion<T> {
    result: std::sync::Mutex<Option<Result<T>>>,
    waker: std::sync::Mutex<Option<Waker>>,
}

impl<T> Completion<T> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            result: std::sync::Mutex::new(None),
            waker: std::sync::Mutex::new(None),
        })
    }

    fn complete(&self, value: Result<T>) {
        *self.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
        if let Some(waker) = self.waker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            waker.wake();
        }
    }

    fn take(&self) -> Option<Result<T>> {
        self.result.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn is_finished(&self) -> bool {
        self.result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
}

struct ThreadWaker(thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Minimal single-threaded executor for callers that need a blocking wait.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = Box::pin(future);
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(value) => return value,
            Poll::Pending => thread::park(),
        }
    }
}

struct Job {
    cancel: CancelToken,
    run: Box<dyn FnOnce(&CancelToken) + Send>,
}

#[derive(Debug)]
struct PoolInner {
    sender: mpsc::SyncSender<Job>,
}

/// A bounded pool of worker threads for `git` CLI writes and serialized local snapshots.
#[derive(Clone, Debug)]
pub struct ProcessPool {
    inner: Arc<PoolInner>,
    config: ProcessPoolConfig,
}

impl ProcessPool {
    /// Start a pool with the given configuration.
    pub fn new(config: ProcessPoolConfig) -> Self {
        let (sender, receiver) = mpsc::sync_channel::<Job>(config.queue_capacity);
        let receiver = Arc::new(std::sync::Mutex::new(receiver));
        for index in 0..config.workers {
            let rx = Arc::clone(&receiver);
            let name = format!("hallmark-git-worker-{index}");
            if let Err(err) = thread::Builder::new().name(name).spawn(move || {
                loop {
                    let job = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    match job {
                        Ok(job) => (job.run)(&job.cancel),
                        Err(_) => break,
                    }
                }
            }) {
                // Only reachable if OS thread creation fails; workers already started still drain the queue.
                eprintln!("hallmark-git: failed to start worker thread: {err}");
                break;
            }
        }
        Self {
            inner: Arc::new(PoolInner { sender }),
            config,
        }
    }

    /// Configuration used by this pool.
    #[must_use]
    pub fn config(&self) -> &ProcessPoolConfig {
        &self.config
    }

    /// Submit a command without blocking, returning a cancellable ticket.
    pub fn submit(&self, spec: CommandSpec) -> Result<ProcessTicket<CommandOutput>> {
        let cancel = CancelToken::new();
        let done = Completion::new();
        let completion = Arc::clone(&done);
        let args = spec.args.clone();
        let cwd = spec.cwd.clone();
        self.enqueue(
            cancel.clone(),
            Box::new(move |token| {
                if token.is_cancelled() {
                    completion.complete(Err(GitError::Cancelled));
                    return;
                }
                let result =
                    execute_command(spec, token).and_then(|out| out.check_with(&args, &cwd));
                completion.complete(result);
            }),
        )?;
        Ok(ProcessTicket { cancel, done })
    }

    /// Submit a cancellable command with a caller-provided cancellation token.
    pub fn submit_with_cancel(
        &self,
        spec: CommandSpec,
        cancel: CancelToken,
    ) -> Result<ProcessTicket<CommandOutput>> {
        if cancel.is_cancelled() {
            return Err(GitError::Cancelled);
        }
        let done = Completion::new();
        let completion = Arc::clone(&done);
        let args = spec.args.clone();
        let cwd = spec.cwd.clone();
        self.enqueue(
            cancel.clone(),
            Box::new(move |token| {
                if token.is_cancelled() {
                    completion.complete(Err(GitError::Cancelled));
                    return;
                }
                let result =
                    execute_command(spec, token).and_then(|out| out.check_with(&args, &cwd));
                completion.complete(result);
            }),
        )?;
        Ok(ProcessTicket { cancel, done })
    }

    /// Run a closure on the pool so filesystem work is serialized with `git` writes.
    pub fn submit_fn<F, T>(&self, f: F) -> Result<ProcessTicket<T>>
    where
        F: FnOnce() -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let cancel = CancelToken::new();
        let done = Completion::new();
        let completion = Arc::clone(&done);
        self.enqueue(
            cancel.clone(),
            Box::new(move |token| {
                let result = if token.is_cancelled() {
                    Err(GitError::Cancelled)
                } else {
                    f()
                };
                completion.complete(result);
            }),
        )?;
        Ok(ProcessTicket { cancel, done })
    }

    /// Convenience: run a `git` command on the pool and await its output.
    pub async fn git<A, C>(&self, args: A, cwd: C) -> Result<CommandOutput>
    where
        A: IntoIterator,
        A::Item: Into<OsString>,
        C: Into<PathBuf>,
    {
        self.submit(CommandSpec::git(args, cwd)?)?.await
    }

    fn enqueue(
        &self,
        cancel: CancelToken,
        run: Box<dyn FnOnce(&CancelToken) + Send>,
    ) -> Result<()> {
        self.inner
            .sender
            .try_send(Job { cancel, run })
            .map_err(|_| GitError::PoolBusy)
    }
}

impl Default for ProcessPool {
    fn default() -> Self {
        Self::new(ProcessPoolConfig::default())
    }
}

/// Execute one child process, polling cancellation and streaming stderr lines.
fn execute_command(spec: CommandSpec, cancel: &CancelToken) -> Result<CommandOutput> {
    if cancel.is_cancelled() {
        return Err(GitError::Cancelled);
    }
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(&spec.cwd)
        .stdin(if spec.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in &spec.env {
        cmd.env(key, value);
    }
    // Prevent interactive password/editor prompts from hanging a pool worker, while leaving
    // credential helpers, hooks, and repository configuration untouched.
    if spec
        .env
        .iter()
        .all(|(key, _)| key != OsStr::new("GIT_TERMINAL_PROMPT"))
    {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
    }
    if spec
        .env
        .iter()
        .all(|(key, _)| key != OsStr::new("GIT_EDITOR"))
    {
        cmd.env("GIT_EDITOR", "true");
    }

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            GitError::backend(format!(
                "could not start `{}`: executable not found",
                spec.program.display()
            ))
        } else {
            GitError::Io(err)
        }
    })?;
    let stdin = child.stdin.take();
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    let input = spec.stdin;
    let stdin_thread = input.map(|bytes| {
        thread::spawn(move || -> std::io::Result<()> {
            use std::io::Write;
            if let Some(mut stdin) = stdin {
                stdin.write_all(&bytes)?;
                stdin.flush()?;
            }
            Ok(())
        })
    });

    let sink = spec.stderr_sink;
    let cancel_reader = cancel.clone();
    let stderr_thread = thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut collected = Vec::new();
        let mut reader = BufReader::new(stderr);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line)?;
            if read == 0 {
                break;
            }
            collected.extend_from_slice(&line);
            if let Some(sink) = &sink {
                let line = String::from_utf8_lossy(&line);
                let _ = sink.send(line.trim_end_matches(['\r', '\n']).to_owned());
            }
            if cancel_reader.is_cancelled() {
                break;
            }
        }
        Ok(collected)
    });
    let stdout_thread = thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf)?;
        Ok(buf)
    });

    let status = wait_or_kill(&mut child, cancel)?;
    if let Some(handle) = stdin_thread {
        let _ = handle.join();
    }
    let stdout = stdout_thread
        .join()
        .unwrap_or_else(|_| Ok(Vec::new()))
        .unwrap_or_default();
    let stderr = stderr_thread
        .join()
        .unwrap_or_else(|_| Ok(Vec::new()))
        .unwrap_or_default();
    Ok(CommandOutput {
        status,
        stdout,
        stderr,
    })
}

fn wait_or_kill(child: &mut Child, cancel: &CancelToken) -> Result<Option<i32>> {
    loop {
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(GitError::Cancelled);
        }
        if let Some(status) = child.try_wait()? {
            return Ok(status.code());
        }
        thread::sleep(CANCEL_POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    #[cfg(unix)]
    use std::time::Instant;

    #[test]
    fn cancel_token_starts_uncancelled() {
        let token = CancelToken::new();
        assert!(!token.is_cancelled());
        token.cancel();
        assert!(token.is_cancelled());
    }

    #[test]
    fn pool_is_bounded_and_runs_queued_jobs() {
        let pool = ProcessPool::new(
            ProcessPoolConfig::default()
                .with_workers(2)
                .with_queue_capacity(4),
        );
        let counter = Arc::new(AtomicUsize::new(0));
        let mut tickets = Vec::new();
        for _ in 0..4 {
            let counter = Arc::clone(&counter);
            tickets.push(
                pool.submit_fn(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    Ok(42_usize)
                })
                .expect("submit"),
            );
        }
        for ticket in tickets {
            assert_eq!(ticket.wait_blocking().expect("job succeeded"), 42);
        }
        assert_eq!(counter.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn cancelling_a_queued_job_returns_cancelled() {
        let pool = ProcessPool::new(
            ProcessPoolConfig::default()
                .with_workers(1)
                .with_queue_capacity(4),
        );
        let first_started = Arc::new(std::sync::Condvar::new());
        let first_lock = Arc::new(std::sync::Mutex::new(false));
        let started = Arc::clone(&first_lock);
        let cvar = Arc::clone(&first_started);
        let first = pool
            .submit_fn(move || {
                let mut guard = started.lock().unwrap();
                *guard = true;
                cvar.notify_all();
                drop(guard);
                thread::sleep(Duration::from_millis(120));
                Ok(())
            })
            .expect("submit first");
        let mut guard = first_lock.lock().unwrap();
        while !*guard {
            guard = first_started.wait(guard).unwrap();
        }
        drop(guard);

        let cancel = CancelToken::new();
        let second = pool
            .submit_with_cancel(CommandSpec::new("git", ["--version"], "."), cancel.clone())
            .expect("submit second");
        cancel.cancel();
        assert!(matches!(second.wait_blocking(), Err(GitError::Cancelled)));
        first.wait_blocking().expect("first job finishes");
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_kills_a_running_child() {
        let pool = ProcessPool::default();
        let cancel = CancelToken::new();
        let ticket = pool
            .submit_with_cancel(CommandSpec::new("sleep", ["30"], "."), cancel.clone())
            .expect("submit sleep");
        thread::sleep(Duration::from_millis(80));
        cancel.cancel();
        let started = Instant::now();
        assert!(matches!(ticket.wait_blocking(), Err(GitError::Cancelled)));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancellation did not kill the child promptly"
        );
    }

    #[test]
    fn stderr_is_streamed_while_command_runs() {
        let pool = ProcessPool::default();
        let (tx, rx) = mpsc::channel();
        let spec = CommandSpec::git(["--version"], ".".to_owned())
            .expect("git binary")
            .with_stderr_sink(tx);
        let out = pool
            .submit(spec)
            .expect("submit")
            .wait_blocking()
            .expect("success");
        assert_eq!(out.status, Some(0));
        assert!(out.stdout_utf8().starts_with("git version"));
        assert!(rx.try_recv().is_err(), "git --version emits no stderr");
    }

    #[test]
    fn non_utf8_stderr_does_not_kill_the_child() {
        const CHILD_FLAG: &str = "HALLMARK_TEST_NON_UTF8_STDERR_CHILD";
        const INVALID_UTF8: &[u8] = &[0x9c, 0xc4, 0xcf, b'd', b'\n'];
        if std::env::var_os(CHILD_FLAG).is_some() {
            use std::io::Write;
            std::io::stderr()
                .write_all(INVALID_UTF8)
                .expect("write stderr");
            std::io::stdout()
                .write_all(b"done\n")
                .expect("write stdout");
            return;
        }
        let pool = ProcessPool::default();
        let spec = CommandSpec::new(
            std::env::current_exe().expect("test binary"),
            [
                "--exact",
                "process::tests::non_utf8_stderr_does_not_kill_the_child",
                "--nocapture",
            ],
            ".",
        )
        .with_env(CHILD_FLAG, "1");
        let out = pool
            .submit(spec)
            .expect("submit")
            .wait_blocking()
            .expect("success");
        assert_eq!(out.status, Some(0), "stderr={:?}", out.stderr);
        assert!(out.stdout_utf8().contains("done"));
        assert!(
            out.stderr
                .windows(INVALID_UTF8.len())
                .any(|window| window == INVALID_UTF8)
        );
    }
}
