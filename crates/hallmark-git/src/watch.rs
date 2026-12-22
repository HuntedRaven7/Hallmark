//! Native filesystem watching with debounced `gix` status refreshes.
//!
//! Uses `rune-fs-watch` (inotify on Linux, FSEvents on macOS, ReadDirectoryChangesW
//! on Windows), watching both the worktree and the repository's git dir when they are
//! separate (linked worktrees). Events below ignored directories are delivered by the OS
//! and trigger a status recomputation, but `gix`'s exclude stack ensures ignored files
//! never appear in the resulting [`Status`].

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use hallmark_core::RepoId;
use rune_fs_watch::{RecursiveMode, Watcher as FsWatcher};

use crate::error::{GitError, Result};
use crate::process::CancelToken;
use crate::status::{STATUS_LATENCY_TARGET, Status, status_at};

/// Default debounce window for coalescing bursts of filesystem events.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(150);

/// Watcher configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchConfig {
    /// Coalesce events for this long before recomputing status.
    pub debounce: Duration,
    /// Target maximum time from an event to a published status snapshot.
    pub latency_target: Duration,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            debounce: DEFAULT_DEBOUNCE,
            latency_target: STATUS_LATENCY_TARGET,
        }
    }
}

/// A debounced status update published by a [`RepoWatcher`].
#[derive(Clone, Debug)]
pub struct WatchNotification {
    pub repo: RepoId,
    /// Recomputed status snapshot.
    pub status: Status,
    /// Paths seen in the coalesced event burst.
    pub paths: Vec<PathBuf>,
    /// Number of raw OS events coalesced into this update.
    pub event_count: usize,
    /// Wall-clock time from the last event in the burst to status publication.
    pub notification_latency: Duration,
}

#[derive(Debug)]
struct WatchShared {
    subscribers: Mutex<Vec<mpsc::Sender<WatchNotification>>>,
    stop: CancelToken,
}

/// Handle to a running native watcher for one repository.
#[derive(Clone, Debug)]
pub struct RepoWatcher {
    repo: RepoId,
    root: PathBuf,
    git_dir: PathBuf,
    watched_roots: Vec<PathBuf>,
    is_event_driven: bool,
    shared: Arc<WatchShared>,
}

impl RepoWatcher {
    /// Start watching `root` (and `git_dir` when it lies outside `root`).
    pub fn start(
        repo: RepoId,
        root: &Path,
        git_dir: &Path,
        config: WatchConfig,
    ) -> Result<Arc<Self>> {
        let root = crate::paths::canonical(root);
        let git_dir = crate::paths::canonical(git_dir);
        let (event_tx, event_rx) = mpsc::channel::<rune_fs_watch::WatchEvent>();
        let mut watcher = FsWatcher::new(move |event| {
            if let Ok(event) = event {
                let _ = event_tx.send(event);
            }
        })
        .map_err(|err| GitError::Watch(err.to_string()))?;
        let is_event_driven = watcher.is_event_driven();

        let mut watched_roots = vec![root.clone()];
        watcher
            .watch(&root, RecursiveMode::Recursive)
            .map_err(|err| GitError::Watch(err.to_string()))?;
        if !git_dir.starts_with(&root) {
            watched_roots.push(git_dir.clone());
            watcher
                .watch(&git_dir, RecursiveMode::Recursive)
                .map_err(|err| GitError::Watch(err.to_string()))?;
        }

        let shared = Arc::new(WatchShared {
            subscribers: Mutex::new(Vec::new()),
            stop: CancelToken::new(),
        });
        let thread_shared = Arc::clone(&shared);
        let thread_repo = repo.clone();
        let thread_root = root.clone();
        thread::Builder::new()
            .name(format!("hallmark-watch-{}", &repo.0[..repo.0.len().min(8)]))
            .spawn(move || {
                watch_loop(
                    watcher,
                    event_rx,
                    thread_shared,
                    thread_repo,
                    thread_root,
                    config,
                );
            })
            .map_err(|err| GitError::Watch(err.to_string()))?;

        Ok(Arc::new(Self {
            repo,
            root,
            git_dir,
            watched_roots,
            is_event_driven,
            shared,
        }))
    }

    /// Subscribe to debounced status updates for this repository.
    pub fn subscribe(&self) -> mpsc::Receiver<WatchNotification> {
        let (tx, rx) = mpsc::channel();
        self.shared
            .subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tx);
        rx
    }

    /// Whether the native OS backend (rather than a polling fallback) is active.
    #[must_use]
    pub fn is_event_driven(&self) -> bool {
        self.is_event_driven
    }

    /// Repo identifier being watched.
    #[must_use]
    pub fn repo(&self) -> &RepoId {
        &self.repo
    }

    /// Worktree root being watched.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Git directory associated with this watcher.
    #[must_use]
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// Root directories registered with the OS watcher.
    #[must_use]
    pub fn watched_roots(&self) -> &[PathBuf] {
        &self.watched_roots
    }

    /// Stop the background watcher thread.
    pub fn stop(&self) {
        self.shared.stop.cancel();
    }

    /// Whether the watcher has been stopped.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.shared.stop.is_cancelled()
    }
}

impl Drop for WatchShared {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn watch_loop(
    _watcher: FsWatcher,
    events: mpsc::Receiver<rune_fs_watch::WatchEvent>,
    shared: Arc<WatchShared>,
    repo: RepoId,
    root: PathBuf,
    config: WatchConfig,
) {
    let debounce = config.debounce.max(Duration::from_millis(10));
    let mut pending: Vec<PathBuf> = Vec::new();
    let mut event_count = 0_usize;
    let mut last_event: Option<Instant> = None;

    while !shared.stop.is_cancelled() {
        let timeout = match last_event {
            Some(at) => {
                let remaining = (at + debounce).saturating_duration_since(Instant::now());
                remaining.min(Duration::from_millis(50))
            }
            None => Duration::from_millis(50),
        };
        match events.recv_timeout(timeout) {
            Ok(event) => {
                event_count += 1;
                if event.need_rescan() || event.paths.is_empty() {
                    pending.clear();
                }
                pending.extend(event.paths);
                last_event = Some(Instant::now());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(at) = last_event {
                    if Instant::now() >= at + debounce {
                        let notification_latency = at.elapsed();
                        let status = status_at(&root).unwrap_or_else(|err| Status {
                            head: None,
                            is_bare: false,
                            error: Some(err.to_string()),
                            elapsed: Duration::ZERO,
                            entries: Vec::new(),
                        });
                        let notification = WatchNotification {
                            repo: repo.clone(),
                            status,
                            paths: std::mem::take(&mut pending),
                            event_count,
                            notification_latency,
                        };
                        publish(&shared, notification);
                        event_count = 0;
                        last_event = None;
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn publish(shared: &WatchShared, notification: WatchNotification) {
    let mut subscribers = shared.subscribers.lock().unwrap_or_else(|e| e.into_inner());
    subscribers.retain(|tx| tx.send(notification.clone()).is_ok());
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_test::git::GitFixture;

    #[test]
    fn watcher_observes_file_changes_and_ignores_ignored_files() {
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("watch").expect("init");
        repo.write_text(".gitignore", "build/\n")
            .expect("gitignore");
        repo.write_text("tracked.txt", "one\n").expect("write");
        repo.commit_all("initial").expect("commit");

        let detection = crate::detect::detect_git(repo.path())
            .expect("detect")
            .expect("found");
        let id = RepoId(crate::paths::repo_key(repo.path()));
        let watcher = RepoWatcher::start(
            id.clone(),
            repo.path(),
            detection.git_dir.as_deref().unwrap_or(repo.path()),
            WatchConfig {
                debounce: Duration::from_millis(40),
                ..WatchConfig::default()
            },
        )
        .expect("start watcher");
        let rx = watcher.subscribe();

        if cfg!(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "windows"
        )) {
            assert!(watcher.is_event_driven(), "expected native OS watcher");
        }

        // Ignored path: an event arrives, but status stays clean.
        repo.mkdir("build").expect("mkdir");
        repo.write_text("build/out.o", "ignored\n")
            .expect("write ignored");
        let first = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("ignored path event refresh");
        assert!(first.status.is_clean(), "ignored file appeared in status");

        // Tracked change: status must update promptly.
        repo.write_text("tracked.txt", "two\n").expect("modify");
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_modification = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(deadline - Instant::now()) {
                Ok(notification) => {
                    if notification.status.to_porcelain() == " M tracked.txt\n" {
                        saw_modification = true;
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        watcher.stop();
        assert!(saw_modification, "watcher did not refresh status");
    }
}
