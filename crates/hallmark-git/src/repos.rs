//! First-class repository management API: detect, open, init, clone (with progress and
//! cancellation), add many, recent list, quick switcher, linked worktrees and bare repos.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use hallmark_core::{
    CoreError, RefName, Remote, Repo, RepoId, VcsKind, Worktree, WorktreeId, WorktreeStatus,
};
use serde::{Deserialize, Serialize};

use crate::detect::{VcsDetection, detect_vcs, ensure_git, forge_from_url, safe_name};
use crate::error::{GitError, Result};
use crate::paths::{repo_key, slash_string};
use crate::process::{CancelToken, CommandOutput, CommandSpec, ProcessPool};
use crate::watch::{RepoWatcher, WatchConfig};

/// Maximum number of recent repositories kept by default.
pub const DEFAULT_RECENT_LIMIT: usize = 20;

/// One entry in the recent-repositories list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentRepo {
    pub id: RepoId,
    pub name: String,
    /// `/`-separated canonical root path.
    pub root: String,
    pub kind: VcsKind,
    /// Unix seconds of the last successful open or switch.
    pub last_opened: i64,
}

/// Options for cloning a repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CloneOptions {
    /// Check out a specific branch instead of the remote HEAD.
    pub branch: Option<String>,
    /// Shallow clone depth.
    pub depth: Option<u32>,
    /// Create a bare repository instead of a working tree.
    pub bare: bool,
}

impl CloneOptions {
    #[must_use]
    pub fn branch(mut self, branch: impl Into<String>) -> Self {
        self.branch = Some(branch.into());
        self
    }

    #[must_use]
    pub fn depth(mut self, depth: u32) -> Self {
        self.depth = Some(depth);
        self
    }

    #[must_use]
    pub fn bare(mut self, bare: bool) -> Self {
        self.bare = bare;
        self
    }
}

/// Coarse phase of a `git clone` operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloneStage {
    Start,
    Objects,
    Deltas,
    Checkout,
    Done,
}

/// Progress update emitted during a clone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloneProgress {
    pub stage: CloneStage,
    pub percent: Option<u8>,
    pub message: String,
}

/// Outcome of opening one path in a [`RepoRegistry::add_many`] batch.
#[derive(Debug)]
pub struct AddOutcome {
    pub path: PathBuf,
    pub result: std::result::Result<Repo, GitError>,
}

/// Which field matched a quick-switcher query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchField {
    Name,
    Path,
    Branch,
}

/// Ranked match from the quick switcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoMatch {
    pub repo: Repo,
    pub score: u32,
    pub matched: MatchField,
}

/// A registered repository and its on-disk detection details.
#[derive(Clone, Debug)]
pub struct ManagedRepo {
    pub repo: Repo,
    pub detection: VcsDetection,
    pub watcher: Option<Arc<RepoWatcher>>,
}

struct RegistryState {
    repos: BTreeMap<RepoId, ManagedRepo>,
    recent: VecDeque<RecentRepo>,
    recent_file: Option<PathBuf>,
    recent_limit: usize,
    active: Option<RepoId>,
}

/// Repository registry backing open/clone/switch, recent list and quick switcher.
pub struct RepoRegistry {
    pool: Arc<ProcessPool>,
    watch_config: WatchConfig,
    state: Mutex<RegistryState>,
}

impl std::fmt::Debug for RepoRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.state.lock().map_or(0, |state| state.repos.len());
        f.debug_struct("RepoRegistry")
            .field("pool", &self.pool.config())
            .field("watch_config", &self.watch_config)
            .field("repo_count", &count)
            .finish()
    }
}

impl RepoRegistry {
    /// Create a registry using `pool` for all `git` invocations.
    #[must_use]
    pub fn new(pool: Arc<ProcessPool>) -> Self {
        Self::with_options(pool, None, DEFAULT_RECENT_LIMIT, WatchConfig::default())
    }

    /// Create a registry that persists its recent list as JSON at `recent_file`.
    #[must_use]
    pub fn with_recent_file(pool: Arc<ProcessPool>, recent_file: PathBuf) -> Self {
        Self::with_options(
            pool,
            Some(recent_file),
            DEFAULT_RECENT_LIMIT,
            WatchConfig::default(),
        )
    }

    /// Full configuration constructor.
    #[must_use]
    pub fn with_options(
        pool: Arc<ProcessPool>,
        recent_file: Option<PathBuf>,
        recent_limit: usize,
        watch_config: WatchConfig,
    ) -> Self {
        let recent = recent_file
            .as_deref()
            .and_then(|file| fs::read_to_string(file).ok())
            .and_then(|text| serde_json::from_str::<Vec<RecentRepo>>(&text).ok())
            .map(|list| list.into_iter().take(recent_limit.max(1)).collect())
            .unwrap_or_default();
        Self {
            pool,
            watch_config,
            state: Mutex::new(RegistryState {
                repos: BTreeMap::new(),
                recent,
                recent_file,
                recent_limit: recent_limit.max(1),
                active: None,
            }),
        }
    }

    /// Process pool used by this registry.
    #[must_use]
    pub fn pool(&self) -> &Arc<ProcessPool> {
        &self.pool
    }

    /// Detect the VCS at `path` (Git or jj, including worktrees and bare repos),
    /// and verify the corresponding CLI is installed.
    pub fn detect(&self, path: &Path) -> Result<Option<VcsDetection>> {
        let detection = detect_vcs(path)?;
        if let Some(found) = &detection {
            found.ensure_binary()?;
        }
        Ok(detection)
    }

    /// Detect and describe a Git repository at or above `path` without registering it
    /// or modifying anything on disk. Returns `None` for jj-only or non-repo paths.
    pub async fn repo_from_path(&self, path: &Path) -> Result<Option<Repo>> {
        let Some(detection) = self.detect(path)? else {
            return Ok(None);
        };
        if detection.kind == VcsKind::Jj {
            return Ok(None);
        }
        Ok(Some(self.build_repo(&detection).await?))
    }

    /// Open an existing Git repository at or above `path`, registering it as active
    /// and recording it in the recent list.
    pub async fn open(&self, path: &Path) -> Result<Repo> {
        let Some(detection) = self.detect(path)? else {
            return Err(GitError::backend(format!(
                "no Git or jj repository found at {}",
                path.display()
            )));
        };
        match detection.kind {
            VcsKind::Jj => {
                if detection.colocated {
                    return Err(GitError::backend(format!(
                        "{} is a jj repository colocated with Git; open it with the jj backend",
                        detection.root.display()
                    )));
                }
                return Err(GitError::backend(format!(
                    "{} is a jj repository; open it with the jj backend",
                    detection.root.display()
                )));
            }
            VcsKind::Git => {}
        }
        let repo = self.build_repo(&detection).await?;
        self.register(repo.clone());
        Ok(repo)
    }

    /// Initialize a new Git repository at `path` (explicit user consent required).
    pub async fn init(&self, path: &Path) -> Result<Repo> {
        ensure_git()?;
        fs::create_dir_all(path)?;
        let spec = CommandSpec::git(["init", "-q"], path.to_path_buf())?;
        self.pool.submit(spec)?.await?;
        self.open(path).await
    }

    /// Clone `url` into `dest`, cancelling via `cancel`.
    pub async fn clone(
        &self,
        url: &str,
        dest: &Path,
        options: CloneOptions,
        cancel: CancelToken,
    ) -> Result<Repo> {
        self.clone_with_progress(url, dest, options, None, cancel)
            .await
    }

    /// Clone `url` into `dest` with progress updates and cooperative cancellation.
    pub async fn clone_with_progress(
        &self,
        url: &str,
        dest: &Path,
        options: CloneOptions,
        progress: Option<std::sync::mpsc::Sender<CloneProgress>>,
        cancel: CancelToken,
    ) -> Result<Repo> {
        ensure_git()?;
        if cancel.is_cancelled() {
            return Err(GitError::Cancelled);
        }
        if dest.exists() {
            return Err(GitError::backend(format!(
                "clone destination already exists: {}",
                dest.display()
            )));
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let dest_str = dest
            .to_str()
            .ok_or_else(|| GitError::backend("clone destination is not valid UTF-8"))?;
        let mut args: Vec<String> = vec!["clone".to_owned(), "--progress".to_owned()];
        if let Some(branch) = &options.branch {
            args.push("--branch".to_owned());
            args.push(safe_name(branch)?.to_owned());
        }
        if let Some(depth) = options.depth {
            args.push("--depth".to_owned());
            args.push(depth.to_string());
        }
        if options.bare {
            args.push("--bare".to_owned());
        }
        args.push("--".to_owned());
        args.push(url.to_owned());
        args.push(dest_str.to_owned());
        if let Some(tx) = &progress {
            let _ = tx.send(CloneProgress {
                stage: CloneStage::Start,
                percent: None,
                message: format!("Cloning {url}"),
            });
        }

        let (line_tx, line_rx) = std::sync::mpsc::channel::<String>();
        let parser_progress = progress.clone();
        let parser = std::thread::Builder::new()
            .name("hallmark-clone-progress".to_owned())
            .spawn(move || {
                for line in line_rx {
                    if let (Some(update), Some(tx)) =
                        (parse_clone_progress(&line), &parser_progress)
                    {
                        let _ = tx.send(update);
                    }
                }
            });

        let parent = dest.parent().unwrap_or_else(|| Path::new("."));
        let spec = CommandSpec::new(ensure_git()?, args.clone(), parent).with_stderr_sink(line_tx);
        let result = match self.pool.submit_with_cancel(spec, cancel.clone()) {
            Ok(ticket) => ticket.await,
            Err(err) => Err(err),
        };
        if let Ok(parser) = parser {
            let _ = parser.join();
        }
        match result {
            Ok(_) => {
                if let Some(tx) = &progress {
                    let _ = tx.send(CloneProgress {
                        stage: CloneStage::Done,
                        percent: Some(100),
                        message: "clone complete".to_owned(),
                    });
                }
                self.open(dest).await
            }
            Err(err) => {
                // Remove the partial checkout so a cancelled clone is atomic from the UI's view.
                if dest.exists() {
                    let _ = fs::remove_dir_all(dest);
                }
                Err(err)
            }
        }
    }

    /// Open many paths in one batch, collecting per-path failures without aborting the batch.
    pub async fn add_many(&self, paths: &[PathBuf]) -> Vec<AddOutcome> {
        let mut outcomes = Vec::with_capacity(paths.len());
        for path in paths {
            outcomes.push(AddOutcome {
                path: path.clone(),
                result: self.open(path).await,
            });
        }
        outcomes
    }

    /// Recent repositories, most recently opened first.
    #[must_use]
    pub fn recent(&self) -> Vec<RecentRepo> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.recent.iter().cloned().collect()
    }

    /// All currently registered repositories.
    #[must_use]
    pub fn repos(&self) -> Vec<Repo> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.repos.values().map(|m| m.repo.clone()).collect()
    }

    /// Look up a registered repository by id.
    #[must_use]
    pub fn get(&self, id: &RepoId) -> Option<Repo> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.repos.get(id).map(|m| m.repo.clone())
    }

    /// Look up full managed metadata (repo, detection, watcher) by id.
    #[must_use]
    pub fn managed(&self, id: &RepoId) -> Option<ManagedRepo> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.repos.get(id).cloned()
    }

    /// Currently active repository id, if any.
    #[must_use]
    pub fn active(&self) -> Option<RepoId> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active.clone()
    }

    /// Switch the active repository and refresh its recent-repos entry.
    pub fn switch(&self, id: &RepoId) -> Result<Repo> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let repo =
            state
                .repos
                .get(id)
                .map(|m| m.repo.clone())
                .ok_or_else(|| CoreError::NotFound {
                    kind: "repository",
                    id: id.0.clone(),
                })?;
        state.active = Some(id.clone());
        touch_recent(&mut state, &repo);
        save_recent(&state);
        Ok(repo)
    }

    /// Remove a repository from the in-memory registry (does not delete files on disk).
    pub fn remove(&self, id: &RepoId) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let removed = state.repos.remove(id).is_some();
        if state.active.as_ref() == Some(id) {
            state.active = None;
        }
        removed
    }

    /// Ranked quick-switcher results for `query` across registered and recent repos.
    /// An empty query returns all known repos in recency order.
    #[must_use]
    pub fn quick_switcher(&self, query: &str) -> Vec<RepoMatch> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let needle = query.trim().to_ascii_lowercase();
        let mut matches: Vec<RepoMatch> = Vec::new();
        for managed in state.repos.values() {
            if let Some((score, matched)) = score_repo(&managed.repo, &needle) {
                matches.push(RepoMatch {
                    repo: managed.repo.clone(),
                    score,
                    matched,
                });
            }
        }
        // Include recent repos that are not currently open in this process.
        for recent in &state.recent {
            if state.repos.contains_key(&recent.id) {
                continue;
            }
            let synthetic = Repo {
                id: recent.id.clone(),
                name: recent.name.clone(),
                root: recent.root.clone(),
                kind: recent.kind,
                remotes: Vec::new(),
                head: None,
                colocated: false,
                worktree: None,
            };
            if let Some((score, matched)) = score_repo(&synthetic, &needle) {
                matches.push(RepoMatch {
                    repo: synthetic,
                    score: score.saturating_sub(20),
                    matched,
                });
            }
        }
        let recency: Vec<&RepoId> = state.recent.iter().map(|r| &r.id).collect();
        matches.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| {
                    let a_pos = recency
                        .iter()
                        .position(|id| *id == &a.repo.id)
                        .unwrap_or(usize::MAX);
                    let b_pos = recency
                        .iter()
                        .position(|id| *id == &b.repo.id)
                        .unwrap_or(usize::MAX);
                    a_pos.cmp(&b_pos)
                })
                .then_with(|| a.repo.name.cmp(&b.repo.name))
        });
        matches
    }

    /// Start (or reuse) the filesystem watcher for a registered repository.
    pub fn watcher(&self, id: &RepoId) -> Result<Arc<RepoWatcher>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let managed = state.repos.get_mut(id).ok_or_else(|| CoreError::NotFound {
            kind: "repository",
            id: id.0.clone(),
        })?;
        if let Some(watcher) = &managed.watcher {
            return Ok(Arc::clone(watcher));
        }
        let root = PathBuf::from(&managed.repo.root);
        let git_dir = managed
            .detection
            .git_dir
            .clone()
            .unwrap_or_else(|| root.join(".git"));
        let watcher = RepoWatcher::start(id.clone(), &root, &git_dir, self.watch_config.clone())?;
        managed.watcher = Some(Arc::clone(&watcher));
        Ok(watcher)
    }

    /// List all linked worktrees (including the main worktree) for a repository.
    pub async fn worktrees(&self, id: &RepoId) -> Result<Vec<Worktree>> {
        let (root, git_dir) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let managed = state.repos.get(id).ok_or_else(|| CoreError::NotFound {
                kind: "repository",
                id: id.0.clone(),
            })?;
            let root = PathBuf::from(&managed.repo.root);
            let git_dir = managed
                .detection
                .git_dir
                .clone()
                .unwrap_or_else(|| root.join(".git"));
            (root, git_dir)
        };
        let out = self
            .pool
            .submit(CommandSpec::git(["worktree", "list", "--porcelain"], root)?)?
            .await?;
        Ok(parse_worktree_list(&out, &git_dir))
    }

    async fn build_repo(&self, detection: &VcsDetection) -> Result<Repo> {
        let root = &detection.root;
        let head = head_ref(&self.pool, root).await?;
        let remotes = remotes(&self.pool, root).await?;
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| slash_string(root));
        let key = repo_key(root);
        Ok(Repo {
            id: RepoId(key.clone()),
            name,
            root: slash_string(root),
            kind: VcsKind::Git,
            remotes,
            head,
            colocated: detection.colocated,
            worktree: Some(WorktreeId(key)),
        })
    }

    fn register(&self, repo: Repo) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = repo.id.clone();
        let recent_entry = repo.clone();
        let detection = detect_vcs(Path::new(&repo.root))
            .ok()
            .flatten()
            .unwrap_or(VcsDetection {
                kind: VcsKind::Git,
                root: PathBuf::from(&repo.root),
                git_dir: Some(PathBuf::from(&repo.root).join(".git")),
                colocated: false,
                bare: false,
                linked_worktree: false,
                jj_root: None,
            });
        let watcher = state
            .repos
            .get(&id)
            .and_then(|managed| managed.watcher.clone());
        state.repos.insert(
            id.clone(),
            ManagedRepo {
                repo,
                detection,
                watcher,
            },
        );
        state.active = Some(id);
        touch_recent(&mut state, &recent_entry);
        save_recent(&state);
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn touch_recent(state: &mut RegistryState, repo: &Repo) {
    let entry = RecentRepo {
        id: repo.id.clone(),
        name: repo.name.clone(),
        root: repo.root.clone(),
        kind: repo.kind,
        last_opened: now_unix(),
    };
    state.recent.retain(|r| r.id != repo.id);
    state.recent.push_front(entry);
    while state.recent.len() > state.recent_limit {
        state.recent.pop_back();
    }
}

fn save_recent(state: &RegistryState) {
    let Some(file) = &state.recent_file else {
        return;
    };
    if let Ok(json) = serde_json::to_string_pretty(&state.recent) {
        let _ = fs::write(file, json);
    }
}

async fn head_ref(pool: &ProcessPool, root: &Path) -> Result<Option<RefName>> {
    match pool
        .git(["symbolic-ref", "--short", "-q", "HEAD"], root)
        .await
    {
        Ok(out) => {
            let name = out.stdout_trimmed();
            Ok((!name.is_empty()).then_some(RefName(format!("refs/heads/{name}"))))
        }
        // Detached HEAD (as used by edit mode): resolve the short OID instead.
        Err(GitError::CommandFailed {
            status: Some(1), ..
        }) => {
            let out = pool.git(["rev-parse", "--short", "HEAD"], root).await?;
            Ok(out.success().then_some(RefName("HEAD".to_owned())))
        }
        Err(err) => Err(err),
    }
}

async fn remotes(pool: &ProcessPool, root: &Path) -> Result<Vec<Remote>> {
    let out = pool
        .submit(CommandSpec::git(["remote", "-v"], root.to_path_buf())?)?
        .await?;
    Ok(parse_remote_list(&out))
}

/// Parse `git remote -v` output, keeping one fetch URL per remote name.
pub fn parse_remote_list(out: &CommandOutput) -> Vec<Remote> {
    let mut remotes: BTreeMap<String, Remote> = BTreeMap::new();
    for line in out.stdout_utf8().lines() {
        if !line.contains("(fetch)") {
            continue;
        }
        let Some((name, rest)) = line.split_once('\t') else {
            continue;
        };
        let url = rest
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .trim_end_matches("(fetch)")
            .trim();
        if !name.is_empty() && !url.is_empty() {
            remotes.insert(
                name.to_owned(),
                Remote {
                    name: name.to_owned(),
                    url: url.to_owned(),
                    forge: forge_from_url(url),
                },
            );
        }
    }
    remotes.into_values().collect()
}

/// Parse `git worktree list --porcelain` output into domain [`Worktree`] values.
pub fn parse_worktree_list(out: &CommandOutput, git_dir: &Path) -> Vec<Worktree> {
    let mut worktrees = Vec::new();
    let mut path: Option<String> = None;
    let mut head: Option<RefName> = None;
    let mut locked = false;
    let mut prunable = false;

    let flush = |path: &mut Option<String>,
                 head: &mut Option<RefName>,
                 locked: &mut bool,
                 prunable: &mut bool,
                 worktrees: &mut Vec<Worktree>| {
        if let Some(path) = path.take() {
            let root = PathBuf::from(&path);
            let status = if *locked {
                WorktreeStatus::Locked
            } else if *prunable {
                WorktreeStatus::Prunable
            } else if !root.exists() {
                WorktreeStatus::Missing
            } else {
                WorktreeStatus::Active
            };
            let key = repo_key(&root);
            worktrees.push(Worktree {
                id: WorktreeId(key),
                path: slash_string(&root),
                head: head.take(),
                working_copy: None,
                status,
                is_main: worktrees.is_empty(),
            });
        }
        *locked = false;
        *prunable = false;
    };

    for line in out.stdout_utf8().lines() {
        if line.is_empty() {
            flush(
                &mut path,
                &mut head,
                &mut locked,
                &mut prunable,
                &mut worktrees,
            );
            continue;
        }
        if let Some(value) = line.strip_prefix("worktree ") {
            path = Some(value.trim().to_owned());
        } else if let Some(value) = line.strip_prefix("branch ") {
            head = Some(RefName(value.trim().to_owned()));
        } else if line.starts_with("detached") {
            head = Some(RefName("HEAD".to_owned()));
        } else if line.starts_with("locked") {
            locked = true;
        } else if line.starts_with("prunable") {
            prunable = true;
        }
    }
    flush(
        &mut path,
        &mut head,
        &mut locked,
        &mut prunable,
        &mut worktrees,
    );
    if worktrees.is_empty() {
        // Bare repository: git worktree list emits no worktree lines.
        let key = repo_key(git_dir);
        worktrees.push(Worktree {
            id: WorktreeId(key),
            path: slash_string(git_dir),
            head: None,
            working_copy: None,
            status: WorktreeStatus::Active,
            is_main: true,
        });
    }
    worktrees
}

/// Score a repository against a quick-switcher query. `None` means no match.
pub fn score_repo(repo: &Repo, needle: &str) -> Option<(u32, MatchField)> {
    if needle.is_empty() {
        return Some((100, MatchField::Name));
    }
    let name = repo.name.to_ascii_lowercase();
    let root = repo.root.to_ascii_lowercase();
    let branch = repo
        .head
        .as_ref()
        .map_or("", |h| h.0.as_str())
        .to_ascii_lowercase();
    if name == needle {
        return Some((1000, MatchField::Name));
    }
    if root == needle {
        return Some((900, MatchField::Path));
    }
    if name.starts_with(needle) {
        return Some((700, MatchField::Name));
    }
    if root.contains(needle) {
        return Some((500, MatchField::Path));
    }
    if name.contains(needle) {
        return Some((400, MatchField::Name));
    }
    if !needle.is_empty() && branch.contains(needle) {
        return Some((250, MatchField::Branch));
    }
    None
}

/// Parse one `git clone --progress` stderr line into a [`CloneProgress`] update.
#[must_use]
pub fn parse_clone_progress(line: &str) -> Option<CloneProgress> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    if let Some(rest) = line.strip_prefix("Receiving objects:") {
        return Some(CloneProgress {
            stage: CloneStage::Objects,
            percent: percent_in(rest),
            message: line.to_owned(),
        });
    }
    if let Some(rest) = line.strip_prefix("Resolving deltas:") {
        return Some(CloneProgress {
            stage: CloneStage::Deltas,
            percent: percent_in(rest),
            message: line.to_owned(),
        });
    }
    if let Some(rest) = line.strip_prefix("Checking out files:") {
        return Some(CloneProgress {
            stage: CloneStage::Checkout,
            percent: percent_in(rest),
            message: line.to_owned(),
        });
    }
    if line.starts_with("Cloning into") || line.starts_with("remote:") {
        return Some(CloneProgress {
            stage: CloneStage::Start,
            percent: None,
            message: line.to_owned(),
        });
    }
    None
}

fn percent_in(text: &str) -> Option<u8> {
    let rest = text.trim_start();
    let digits = rest.split('%').next()?.trim();
    digits.parse::<u8>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_clone_progress_lines() {
        let p = parse_clone_progress("Receiving objects:  42% (420/1000), 12.00 KiB | 1.00 MiB/s")
            .unwrap();
        assert_eq!(p.stage, CloneStage::Objects);
        assert_eq!(p.percent, Some(42));
        assert_eq!(
            parse_clone_progress("Resolving deltas: 100% (10/10), done.")
                .unwrap()
                .stage,
            CloneStage::Deltas
        );
        assert_eq!(
            parse_clone_progress("remote: Enumerating objects: 3")
                .unwrap()
                .stage,
            CloneStage::Start
        );
        assert!(parse_clone_progress("   ").is_none());
    }

    #[test]
    fn quick_switcher_ranks_exact_name_highest() {
        let repo = Repo {
            id: RepoId("git:1".to_owned()),
            name: "hallmark".to_owned(),
            root: "/work/hallmark".to_owned(),
            kind: VcsKind::Git,
            remotes: Vec::new(),
            head: Some(RefName("refs/heads/main".to_owned())),
            colocated: false,
            worktree: None,
        };
        assert_eq!(score_repo(&repo, "hallmark").unwrap().0, 1000);
        assert_eq!(score_repo(&repo, "/work/hallmark").unwrap().0, 900);
        assert_eq!(score_repo(&repo, "main").unwrap().1, MatchField::Branch);
        assert!(score_repo(&repo, "zzz").is_none());
    }

    #[test]
    fn parses_worktree_porcelain() {
        let out = CommandOutput {
            status: Some(0),
            stdout: b"worktree /repo/main\nHEAD abc\nbranch refs/heads/main\n\nworktree /repo/feature\nHEAD def\nbranch refs/heads/feature\nlocked\n".to_vec(),
            stderr: Vec::new(),
        };
        let trees = parse_worktree_list(&out, Path::new("/repo/main/.git"));
        assert_eq!(trees.len(), 2);
        assert!(trees[0].is_main);
        assert_eq!(trees[0].head.as_ref().unwrap().0, "refs/heads/main");
        assert_eq!(trees[1].status, WorktreeStatus::Locked);
    }
}
