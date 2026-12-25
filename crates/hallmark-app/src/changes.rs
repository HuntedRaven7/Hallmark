//! Changes view: staged and unstaged sections, file status badges, and a shared diff pane.
//!
//! Repository reads and writes never happen in a frame: [`load_snapshot`] and [`perform`] run on
//! a Rune task thread (or synchronously once at startup / in headless E2E), and their results
//! arrive as [`RepoEvent`]s consumed by [`crate::State::handle_event`]. The diff pane reuses
//! [`crate::diff_view`] instead of duplicating diff rendering, and both the file list and the diff
//! rows are virtualized per `docs/adr/0001-rune-platform.md`.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hallmark_core::{
    BinaryDiff, CapabilitySet, Diff, FileDiff, FileStatus, HunkSelection, OperationId, RepoId,
    VcsBackend,
};
use hallmark_git::process::block_on;
use hallmark_git::status::{StageStatus, Status, StatusEntry};
use hallmark_git::{
    DiscardApproval, ForcePushApproval, GitBackend, PushOptions, SyncStatus, UndoSnapshot,
};
use hallmark_review::risk::{RepoState, RiskConfig, RiskEngine, RiskReport};
use hallmark_review::verify::{
    Verification, VerificationStore, VerifyConfig, VerifyRequest, VerifyRunner, VerifyTarget,
};
use rune::tok::{space, type_};
use rune::{
    Chord, ChordKey, ChordMod, Color, Cx, El, GrowthSpec, ScrollSpec, Tx, col, el, row, text,
};

use crate::State;
use crate::command::Command;
use crate::diff_view::{self, DiffViewerState, LineAnchor};
use crate::pre_push::{self, CommitSummary};

/// Row height of the virtualized file/section list.
pub const LIST_ROW_HEIGHT: f32 = 22.0;

/// Maximum number of diff lines shown before a file is collapsed behind an explicit load action.
pub const DEFAULT_LARGE_FILE_LINES: usize = 2_000;

/// Maximum diff text size (bytes) shown before a file is collapsed behind an explicit load action.
pub const DEFAULT_LARGE_FILE_BYTES: usize = 128 * 1024;

/// Which side of the index a file entry belongs to.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum ChangeSection {
    Staged,
    #[default]
    Unstaged,
}

impl ChangeSection {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Staged => "Staged",
            Self::Unstaged => "Unstaged",
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Unstaged => "unstaged",
        }
    }
}

/// One changed file in one section of the Changes view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeEntry {
    pub path: String,
    pub section: ChangeSection,
    pub status: FileStatus,
    pub staged: StageStatus,
    pub unstaged: StageStatus,
    pub binary: bool,
    pub conflicted: bool,
    pub rename_from: Option<String>,
    pub additions: u64,
    pub deletions: u64,
    /// Number of diff hunks for this file, surfaced on unassigned cards (#117).
    pub hunks: usize,
    pub lines: usize,
    pub bytes: usize,
    pub too_large: bool,
}

impl ChangeEntry {
    /// Short, accessible status word rendered next to the path.
    #[must_use]
    pub fn status_label(&self) -> &'static str {
        if self.conflicted {
            return "conflicted";
        }
        match self.status {
            FileStatus::Added => "added",
            FileStatus::Modified => "modified",
            FileStatus::Deleted => "deleted",
            FileStatus::Renamed => "renamed",
            FileStatus::Copied => "copied",
            FileStatus::TypeChange => "type changed",
            FileStatus::Untracked => "untracked",
            FileStatus::Conflicted => "conflicted",
        }
    }

    /// Reason shown when the diff pane replaces a file's content with a graceful notice.
    #[must_use]
    pub fn notice(&self, loaded_large: bool) -> Option<&'static str> {
        if self.conflicted {
            Some("Conflicted file — resolve markers before reviewing hunks")
        } else if self.binary {
            Some("Binary file — text diff unavailable")
        } else if self.too_large && !loaded_large {
            Some("Large file — press alt+o to load the full diff")
        } else {
            None
        }
    }
}

/// One row of the virtualized section/file list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeListRow {
    Section(ChangeSection, usize),
    File(usize),
}

/// UI state of the Changes view.
#[derive(Clone, Debug)]
pub struct ChangesState {
    pub loaded: bool,
    pub repo_root: Option<PathBuf>,
    pub status: Status,
    pub staged_diff: Diff,
    pub unstaged_diff: Diff,
    /// Risk flags from `RiskEngine` on the working-tree diff, for unassigned cards (#117).
    pub risk_report: RiskReport,
    /// Flat list of section headers and file entries, in render order.
    pub display_rows: Vec<ChangeListRow>,
    pub entries: Vec<ChangeEntry>,
    /// Index into [`Self::entries`].
    pub selected: usize,
    pub active_section: ChangeSection,
    /// Hunk/line focus selected in the shared diff viewer.
    pub selected_line: Option<LineAnchor>,
    /// Path awaiting explicit discard confirmation.
    pub pending_discard: Option<String>,
    /// Recoverable discard snapshots created during this session.
    pub undo_stack: Vec<UndoSnapshot>,
    pub last_error: Option<String>,
    /// Files for which the user explicitly opted into loading a full large diff.
    pub loaded_large_files: HashSet<String>,
    pub large_file_lines: usize,
    pub large_file_bytes: usize,
    /// Explicit backend capabilities; the staging UI reads these rather than guessing the backend
    /// (see #33 for the jj working-copy adaptation).
    pub capabilities: Option<CapabilitySet>,
}

impl Default for ChangesState {
    fn default() -> Self {
        Self::new()
    }
}

impl ChangesState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            loaded: false,
            repo_root: None,
            status: Status::default(),
            staged_diff: Diff::default(),
            unstaged_diff: Diff::default(),
            risk_report: RiskReport::default(),
            display_rows: Vec::new(),
            entries: Vec::new(),
            selected: 0,
            active_section: ChangeSection::Unstaged,
            selected_line: None,
            pending_discard: None,
            undo_stack: Vec::new(),
            last_error: None,
            loaded_large_files: HashSet::new(),
            large_file_lines: DEFAULT_LARGE_FILE_LINES,
            large_file_bytes: DEFAULT_LARGE_FILE_BYTES,
            capabilities: None,
        }
    }

    /// Replace the working-tree snapshot and recompute the file list.
    pub fn apply_snapshot(&mut self, snapshot: &RepoSnapshot) {
        self.loaded = true;
        self.status = snapshot.status.clone();
        self.staged_diff = snapshot.staged_diff.clone();
        self.unstaged_diff = snapshot.unstaged_diff.clone();
        self.risk_report = snapshot.working_risk_report.clone();
        self.refresh_entries();
        if self
            .pending_discard
            .as_ref()
            .is_some_and(|path| !self.entries.iter().any(|e| &e.path == path))
        {
            self.pending_discard = None;
        }
    }

    /// Recompute [`Self::entries`] and [`Self::display_rows`] from status and diffs.
    pub fn refresh_entries(&mut self) {
        // Follow the selected path when it moves between Staged and Unstaged after a stage or
        // unstage action, so repeated key actions apply to the file the user just acted on.
        let previous_path = self.selected_entry().map(|e| e.path.clone());
        let mut entries = Vec::new();
        for item in &self.status.entries {
            if item.staged != StageStatus::Unmodified
                && item.staged != StageStatus::Unmerged
                && item.staged != StageStatus::Ignored
            {
                entries.push(self.entry_for(item, ChangeSection::Staged));
            }
            if item.unstaged != StageStatus::Unmodified && item.unstaged != StageStatus::Ignored {
                entries.push(self.entry_for(item, ChangeSection::Unstaged));
            }
        }
        apply_renames(&mut entries, &self.staged_diff);
        apply_renames(&mut entries, &self.unstaged_diff);

        if self.entries.is_empty()
            && let Some(first) = entries.first()
        {
            self.active_section = first.section;
        }
        let mut display_rows = Vec::new();
        for section in [ChangeSection::Staged, ChangeSection::Unstaged] {
            let count = entries.iter().filter(|e| e.section == section).count();
            display_rows.push(ChangeListRow::Section(section, count));
            for (index, entry) in entries.iter().enumerate() {
                if entry.section == section {
                    display_rows.push(ChangeListRow::File(index));
                }
            }
        }
        self.selected = previous_path
            .as_deref()
            .and_then(|path| entries.iter().position(|e| e.path == path))
            .or_else(|| {
                entries
                    .iter()
                    .position(|e| e.section == self.active_section)
            })
            .unwrap_or(0)
            .min(entries.len().saturating_sub(1));
        if let Some(entry) = self.selected_entry() {
            self.active_section = entry.section;
        }
        self.entries = entries;
        self.display_rows = display_rows;
    }

    fn entry_for(&self, item: &StatusEntry, section: ChangeSection) -> ChangeEntry {
        let code = match section {
            ChangeSection::Staged => item.staged,
            ChangeSection::Unstaged => item.unstaged,
        };
        let conflicted =
            item.staged == StageStatus::Unmerged || item.unstaged == StageStatus::Unmerged;
        let status = if conflicted {
            FileStatus::Conflicted
        } else if section == ChangeSection::Unstaged && code == StageStatus::Untracked {
            FileStatus::Untracked
        } else {
            match code {
                StageStatus::Added => FileStatus::Added,
                StageStatus::Deleted => FileStatus::Deleted,
                StageStatus::Renamed => FileStatus::Renamed,
                StageStatus::Copied => FileStatus::Copied,
                StageStatus::TypeChange => FileStatus::TypeChange,
                StageStatus::Untracked => FileStatus::Added,
                _ => FileStatus::Modified,
            }
        };
        let diff = match section {
            ChangeSection::Staged => &self.staged_diff,
            ChangeSection::Unstaged => &self.unstaged_diff,
        };
        let file = diff.file(&item.path);
        let mut additions = 0;
        let mut deletions = 0;
        let mut hunks = 0;
        let mut lines = 0;
        let mut bytes = 0;
        if let Some(file) = file {
            hunks = file.hunks.len();
            for hunk in &file.hunks {
                additions += hunk.additions();
                deletions += hunk.deletions();
                lines += hunk.lines.len();
                for line in &hunk.lines {
                    bytes += line.text.len();
                }
            }
        }
        let binary = file.and_then(|f| f.binary.as_ref()).is_some();
        let too_large = lines > self.large_file_lines || bytes > self.large_file_bytes;
        ChangeEntry {
            path: item.path.clone(),
            section,
            status,
            staged: item.staged,
            unstaged: item.unstaged,
            binary,
            conflicted,
            rename_from: None,
            additions,
            deletions,
            hunks,
            lines,
            bytes,
            too_large,
        }
    }

    #[must_use]
    pub fn selected_entry(&self) -> Option<&ChangeEntry> {
        self.entries.get(self.selected)
    }

    #[must_use]
    pub fn entries_in(&self, section: ChangeSection) -> Vec<&ChangeEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.section == section)
            .collect()
    }

    /// Active `RiskEngine` flags anchored to `path` (#117).
    #[must_use]
    pub fn risk_flags_for_path(&self, path: &str) -> Vec<&hallmark_review::risk::RiskFlag> {
        self.risk_report
            .active()
            .filter(|flag| flag.anchors.iter().any(|anchor| anchor.path == path))
            .collect()
    }

    /// Diff file for `path` in `section`, used to construct hunk/line cards (#117).
    #[must_use]
    pub fn file_diff(&self, path: &str, section: ChangeSection) -> Option<&FileDiff> {
        let diff = match section {
            ChangeSection::Staged => &self.staged_diff,
            ChangeSection::Unstaged => &self.unstaged_diff,
        };
        diff.file(path)
    }

    pub fn select_index(&mut self, index: usize) {
        if !self.entries.is_empty() {
            self.selected = index.min(self.entries.len() - 1);
            self.active_section = self.entries[self.selected].section;
            self.selected_line = None;
        }
    }

    pub fn select_next(&mut self) {
        self.select_index(self.selected.saturating_add(1));
    }

    pub fn select_previous(&mut self) {
        self.select_index(self.selected.saturating_sub(1));
    }

    /// Switches the diff pane to `section`, selecting its first file when needed.
    pub fn select_section(&mut self, section: ChangeSection) {
        self.active_section = section;
        self.selected_line = None;
        if self
            .selected_entry()
            .is_none_or(|entry| entry.section != section)
            && let Some(index) = self.entries.iter().position(|e| e.section == section)
        {
            self.selected = index;
        }
    }

    /// Diff passed to the shared viewer for the current section/selection.
    ///
    /// Binary, conflicted and large files are represented by a single header row with no hunks so
    /// a huge or non-text file never floods the viewer.
    #[must_use]
    pub fn diff_for_active(&self) -> Diff {
        let base = match self.active_section {
            ChangeSection::Staged => &self.staged_diff,
            ChangeSection::Unstaged => &self.unstaged_diff,
        };
        let Some(entry) = self
            .selected_entry()
            .filter(|e| e.section == self.active_section)
        else {
            return base.clone();
        };
        let Some(file) = base.file(&entry.path) else {
            return Diff {
                files: vec![placeholder_file(entry)],
                truncated: base.truncated,
            };
        };
        let notice = entry.notice(self.loaded_large_files.contains(&entry.path));
        if notice.is_some() {
            let mut small = file.clone();
            small.hunks.clear();
            small.mode_change_only = true;
            return Diff {
                files: vec![small],
                truncated: base.truncated,
            };
        }
        Diff {
            files: vec![file.clone()],
            truncated: base.truncated,
        }
    }

    /// Hunk/line selection built from the active file and the shared viewer's cursor.
    #[must_use]
    pub fn hunk_selection(&self, state: &State, whole_hunk: bool) -> Option<HunkSelection> {
        let entry = self
            .selected_entry()
            .filter(|e| e.section == self.active_section && !e.binary && !e.conflicted)?;
        let hunk_index = state.diff_view.selected_hunk();
        let line_indices = if whole_hunk {
            None
        } else {
            state
                .diff_view
                .selected_anchor()
                .filter(|a| a.path == entry.path && a.hunk_index == hunk_index)
                .map(|a| vec![a.line_index])
        };
        Some(HunkSelection {
            path: entry.path.clone(),
            hunk_index,
            line_indices,
        })
    }

    /// Notice text for the current selection, if the diff pane shows a placeholder.
    #[must_use]
    pub fn active_notice(&self) -> Option<&'static str> {
        self.selected_entry()
            .filter(|e| e.section == self.active_section)
            .and_then(|e| e.notice(self.loaded_large_files.contains(&e.path)))
    }
}

fn placeholder_file(entry: &ChangeEntry) -> FileDiff {
    FileDiff {
        path: entry.path.clone(),
        status: entry.status,
        old_mode: None,
        new_mode: None,
        rename: None,
        binary: entry.binary.then_some(BinaryDiff {
            old_size: None,
            new_size: None,
            content_differs: true,
        }),
        hunks: Vec::new(),
        mode_change_only: true,
    }
}

fn apply_renames(entries: &mut [ChangeEntry], diff: &Diff) {
    for move_ in diff_view::detect_moves(diff) {
        if let Some(entry) = entries
            .iter_mut()
            .find(|e| e.path == move_.to && !e.binary && !e.conflicted)
        {
            entry.status = FileStatus::Renamed;
            entry.rename_from = Some(move_.from.clone());
        }
    }
}

/// Complete snapshot of an open repository, shared by the Changes and Pre-push views.
#[derive(Clone, Debug)]
pub struct RepoSnapshot {
    pub status: Status,
    pub staged_diff: Diff,
    pub unstaged_diff: Diff,
    pub sync: Option<SyncStatus>,
    pub outgoing_commits: Vec<CommitSummary>,
    pub outgoing_diff: Diff,
    pub risk_report: RiskReport,
    /// `RiskEngine` flags computed on the combined staged + unstaged working-tree diff (#117).
    pub working_risk_report: RiskReport,
    pub repo_state: RepoState,
    pub verify_config: Option<VerifyConfig>,
    pub verify_store: VerificationStore,
}

/// Off-thread repository operation requested by the UI.
#[derive(Clone, Debug)]
pub enum RepoAction {
    Refresh,
    StageFile(String),
    UnstageFile(String),
    StageAll,
    DiscardFile(String),
    UndoDiscard,
    StageHunks(Vec<HunkSelection>),
    UnstageHunks(Vec<HunkSelection>),
    LoadLargeFile(String),
    RunVerify,
    Push {
        force: bool,
    },
    /// Commit staged changes with a message from the lane commit editor (#118).
    Commit {
        message: String,
    },
}

/// Result of an off-thread repository operation, drained on the UI thread.
#[derive(Clone, Debug)]
pub enum RepoEvent {
    /// A fresh repository snapshot; the UI applies it to both views.
    Loaded(Box<RepoSnapshot>),
    /// A mutation succeeded; the UI refreshes and shows the plain-language status.
    Action(String),
    /// A discard succeeded and produced a recoverable undo snapshot.
    Discard(UndoSnapshot),
    Verified(Verification),
    Error(String),
}

/// Compute a full [`RepoSnapshot`] from a registered Git repository.
///
/// Call off the UI frame loop (a task thread at startup or on refresh).
pub fn load_snapshot(
    backend: &GitBackend,
    repo: &RepoId,
    risk_config: &RiskConfig,
) -> Result<RepoSnapshot, String> {
    block_on(load_snapshot_async(backend, repo, risk_config))
}

async fn load_snapshot_async(
    backend: &GitBackend,
    repo: &RepoId,
    risk_config: &RiskConfig,
) -> Result<RepoSnapshot, String> {
    let managed = backend
        .registry()
        .managed(repo)
        .ok_or_else(|| "repository is no longer registered".to_owned())?;
    let meta = managed.repo;
    let root = PathBuf::from(&meta.root);
    let status = backend.status(repo).await.map_err(|e| e.to_string())?;
    let staging = backend.partial_staging();
    let staged_diff = staging
        .staged_diff(&root)
        .await
        .map_err(|e| e.to_string())?;
    let unstaged_diff = staging
        .unstaged_diff(&root)
        .await
        .map_err(|e| e.to_string())?;
    let sync = backend.ahead_behind(repo, None).await.ok();

    let mut outgoing_commits = Vec::new();
    let mut outgoing_diff = Diff::default();
    if let Some(sync_status) = &sync
        && sync_status.ahead > 0
        && let Some(upstream) = &sync_status.upstream
    {
        let range = format!("{upstream}..HEAD");
        if let Ok(out) = backend
            .pool()
            .git(["log", "--format=%h %s", &range], &root)
            .await
        {
            for line in out.stdout_utf8().lines() {
                if let Some((short_id, subject)) = line.split_once(' ') {
                    outgoing_commits.push(CommitSummary {
                        short_id: short_id.to_owned(),
                        subject: subject.to_owned(),
                    });
                }
            }
        }
        outgoing_diff = staging
            .diff_range(&root, upstream, "HEAD")
            .await
            .unwrap_or_default();
    }

    let mut repo_state = RepoState {
        repo: Some(meta),
        ..RepoState::default()
    };
    if let Some(upstream) = sync.as_ref().and_then(|s| s.upstream.as_deref())
        && let Ok(out) = backend.pool().git(["rev-parse", upstream], &root).await
    {
        repo_state
            .published_refs
            .insert(format!("refs/remotes/{upstream}"), out.stdout_trimmed());
    }
    let engine = RiskEngine::default();
    let risk_report = engine.analyze(&outgoing_diff, &repo_state, risk_config);
    let mut working_diff = staged_diff.clone();
    working_diff
        .files
        .extend(unstaged_diff.files.iter().cloned());
    working_diff.truncated |= unstaged_diff.truncated;
    let working_risk_report = engine.analyze(&working_diff, &repo_state, risk_config);

    let verify_config = pre_push::load_verify_config(&root);
    let mut verify_store = VerificationStore::default();
    if let Some(config) = &verify_config {
        let target = VerifyTarget::from_diff(&outgoing_diff);
        let request = VerifyRequest::new(&root, config.clone(), target);
        if let Ok(verification) = VerifyRunner::new().run(request) {
            verify_store.record(verification);
        }
    }
    Ok(RepoSnapshot {
        status,
        staged_diff,
        unstaged_diff,
        sync,
        outgoing_commits,
        outgoing_diff,
        risk_report,
        working_risk_report,
        repo_state,
        verify_config,
        verify_store,
    })
}

/// Execute `action` on a task thread and return a single UI event.
#[must_use]
pub fn perform(
    backend: Option<&Arc<GitBackend>>,
    repo: Option<&RepoId>,
    risk_config: &RiskConfig,
    action: RepoAction,
) -> RepoEvent {
    let (Some(backend), Some(repo)) = (backend, repo) else {
        return RepoEvent::Error("No repository open".to_owned());
    };
    match action {
        RepoAction::Refresh => match load_snapshot(backend, repo, risk_config) {
            Ok(snapshot) => RepoEvent::Loaded(Box::new(snapshot)),
            Err(err) => RepoEvent::Error(err),
        },
        RepoAction::StageFile(path) => {
            simple_event(block_on(backend.stage_file(repo, &path)), "Staged", &path)
        }
        RepoAction::UnstageFile(path) => simple_event(
            block_on(backend.unstage_file(repo, &path)),
            "Unstaged",
            &path,
        ),
        RepoAction::StageAll => {
            simple_event(block_on(backend.stage_all(repo)), "Staged all changes", "")
        }
        RepoAction::DiscardFile(path) => {
            match block_on(backend.discard_file(repo, &path, DiscardApproval::Confirmed)) {
                Ok(snapshot) => RepoEvent::Discard(snapshot),
                Err(err) => RepoEvent::Error(err.to_string()),
            }
        }
        RepoAction::UndoDiscard => match block_on(backend.undo_discard(repo, None)) {
            Ok(snapshot) => RepoEvent::Action(format!("Undo: {}", snapshot.description)),
            Err(err) => RepoEvent::Error(err.to_string()),
        },
        RepoAction::StageHunks(selections) => {
            let count = selections.len();
            simple_event(
                block_on(backend.stage_hunks(repo, &selections)),
                &format!("Staged {count} hunk selection(s)"),
                "",
            )
        }
        RepoAction::UnstageHunks(selections) => {
            let count = selections.len();
            simple_event(
                block_on(backend.unstage_hunks(repo, &selections)),
                &format!("Unstaged {count} hunk selection(s)"),
                "",
            )
        }
        RepoAction::LoadLargeFile(path) => {
            RepoEvent::Action(format!("Loaded full diff for {path}"))
        }
        RepoAction::RunVerify => run_verify_event(backend, repo, risk_config),
        RepoAction::Push { force } => push_event(backend, repo, force),
        RepoAction::Commit { message } => match block_on(backend.commit(repo, &message)) {
            Ok(change) => RepoEvent::Action(format!("Committed {} {}", change.id, change.title)),
            Err(err) => RepoEvent::Error(err.to_string()),
        },
    }
}

fn simple_event<T>(result: Result<T, impl std::fmt::Display>, verb: &str, path: &str) -> RepoEvent {
    match result {
        Ok(_) => RepoEvent::Action(if path.is_empty() {
            verb.to_owned()
        } else {
            format!("{verb} {path}")
        }),
        Err(err) => RepoEvent::Error(err.to_string()),
    }
}

fn run_verify_event(backend: &GitBackend, repo: &RepoId, risk_config: &RiskConfig) -> RepoEvent {
    let Some(root) = backend
        .registry()
        .managed(repo)
        .map(|m| PathBuf::from(m.repo.root))
    else {
        return RepoEvent::Error("Repository root unavailable".to_owned());
    };
    let Some(config) = pre_push::load_verify_config(&root) else {
        return RepoEvent::Error("No verify command configured for this repository".to_owned());
    };
    let outgoing_diff = match load_snapshot(backend, repo, risk_config) {
        Ok(snapshot) => snapshot.outgoing_diff,
        Err(err) => return RepoEvent::Error(err),
    };
    let target = VerifyTarget::from_diff(&outgoing_diff);
    let request = VerifyRequest::new(root, config, target);
    match VerifyRunner::new().run(request) {
        Ok(verification) => RepoEvent::Verified(verification),
        Err(err) => RepoEvent::Error(err.to_string()),
    }
}

fn push_event(backend: &GitBackend, repo: &RepoId, force: bool) -> RepoEvent {
    let status = match block_on(backend.ahead_behind(repo, None)) {
        Ok(status) => status,
        Err(err) => return RepoEvent::Error(err.to_string()),
    };
    let branch = status.branch.clone();
    if branch.is_empty() {
        return RepoEvent::Error("No branch checked out".to_owned());
    }
    let remote = status
        .upstream
        .as_deref()
        .and_then(|up| up.split('/').next())
        .unwrap_or("origin")
        .to_owned();
    let mut options = PushOptions {
        set_upstream: status.upstream.is_none(),
        ..PushOptions::default()
    };
    if force {
        options = options.force(ForcePushApproval::Confirmed);
    }
    match block_on(backend.push_branch(repo, &remote, &branch, options)) {
        Ok(report) => RepoEvent::Action(format!(
            "Pushed {} to {}{}",
            report.branch.unwrap_or(branch),
            remote,
            if force { " (forced)" } else { "" }
        )),
        Err(err) => RepoEvent::Error(err.to_string()),
    }
}

/// Latest recoverable discard snapshot for a repository's git dir, for #27's undo list.
#[must_use]
pub fn latest_undo_snapshot(git_dir: &Path) -> Option<UndoSnapshot> {
    let entries = std::fs::read_dir(git_dir.join("hallmark-undo")).ok()?;
    let mut snapshots: Vec<UndoSnapshot> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let text = std::fs::read_to_string(e.path().join("meta.json")).ok()?;
            let snap: UndoSnapshot = serde_json::from_str(&text).ok()?;
            (!snap.consumed).then_some(snap)
        })
        .collect();
    snapshots.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| b.id.cmp(&a.id)));
    snapshots.into_iter().next()
}

/// Plain-language description of the latest undoable operation, for #27.
#[must_use]
pub fn latest_undo_description(git_dir: &Path) -> Option<String> {
    latest_undo_snapshot(git_dir).map(|s| format!("Undo: {}", s.description))
}

/// Undo operation id of the latest discard snapshot, for #27.
#[must_use]
pub fn latest_undo_id(git_dir: &Path) -> Option<OperationId> {
    latest_undo_snapshot(git_dir).map(|snapshot| snapshot.operation_id())
}

/// Sync [`crate::State::diff_view`] with the active Changes section and selection.
pub fn sync_view(state: &mut State) {
    if !state.changes.loaded {
        return;
    }
    let diff = state.changes.diff_for_active();
    let options = state.diff_view.options.clone();
    let mut viewer = DiffViewerState::new(diff);
    viewer.options = options;
    viewer.select_hunk(state.selected_hunk);
    state.diff_view = viewer;
    state.hunk_lines = (0..state.diff_view.hunks().len()).collect();
    state.selected_hunk = state.diff_view.selected_hunk();
    state.changes.selected_line = state.diff_view.selected_anchor().cloned();
}

const fn primary_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Primary)
}

const fn alt_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Alt)
}

/// Commands registered in the shell's [`crate::command::CommandRegistry`].
pub fn commands() -> Vec<Command> {
    vec![
        Command {
            id: "changes.staged_section",
            title: "Select staged changes",
            category: "Changes",
            chord: alt_key(ChordKey::Char('1')),
            run: select_staged,
        },
        Command {
            id: "changes.unstaged_section",
            title: "Select unstaged changes",
            category: "Changes",
            chord: alt_key(ChordKey::Char('2')),
            run: select_unstaged,
        },
        Command {
            id: "changes.next_file",
            title: "Next changed file",
            category: "Changes",
            chord: alt_key(ChordKey::Char('j')),
            run: next_file,
        },
        Command {
            id: "changes.previous_file",
            title: "Previous changed file",
            category: "Changes",
            chord: alt_key(ChordKey::Char('k')),
            run: previous_file,
        },
        Command {
            id: "changes.stage_file",
            title: "Stage file",
            category: "Changes",
            chord: alt_key(ChordKey::Char('s')),
            run: stage_file,
        },
        Command {
            id: "changes.unstage_file",
            title: "Unstage file",
            category: "Changes",
            chord: alt_key(ChordKey::Char('u')),
            run: unstage_file,
        },
        Command {
            id: "changes.stage_all",
            title: "Stage all changes",
            category: "Changes",
            chord: primary_key(ChordKey::Char('a')).with(ChordMod::Shift),
            run: stage_all,
        },
        Command {
            id: "changes.discard_file",
            title: "Discard file changes",
            category: "Changes",
            chord: alt_key(ChordKey::Char('d')),
            run: discard_file,
        },
        Command {
            id: "changes.confirm_discard",
            title: "Confirm discard",
            category: "Changes",
            chord: alt_key(ChordKey::Char('y')),
            run: confirm_discard,
        },
        Command {
            id: "changes.cancel_discard",
            title: "Cancel discard",
            category: "Changes",
            chord: alt_key(ChordKey::Char('n')),
            run: cancel_discard,
        },
        Command {
            id: "changes.undo_discard",
            title: "Undo last discard",
            category: "Changes",
            chord: alt_key(ChordKey::Char('z')),
            run: undo_discard,
        },
        Command {
            id: "changes.stage_hunk",
            title: "Stage selected hunk",
            category: "Changes",
            chord: alt_key(ChordKey::Char('h')),
            run: stage_hunk,
        },
        Command {
            id: "changes.unstage_hunk",
            title: "Unstage selected hunk",
            category: "Changes",
            chord: alt_key(ChordKey::Char('r')),
            run: unstage_hunk,
        },
        Command {
            id: "changes.stage_line",
            title: "Stage selected line",
            category: "Changes",
            chord: alt_key(ChordKey::Char('l')),
            run: stage_line,
        },
        Command {
            id: "changes.unstage_line",
            title: "Unstage selected line",
            category: "Changes",
            chord: alt_key(ChordKey::Char('l')).with(ChordMod::Shift),
            run: unstage_line,
        },
        Command {
            id: "changes.load_large_file",
            title: "Load full large file diff",
            category: "Changes",
            chord: alt_key(ChordKey::Char('o')),
            run: load_large_file,
        },
    ]
}

pub fn select_staged(s: &mut State, _: &mut Tx) {
    s.changes.select_section(ChangeSection::Staged);
    sync_view(s);
    s.set_status("Staged section");
}

pub fn select_unstaged(s: &mut State, _: &mut Tx) {
    s.changes.select_section(ChangeSection::Unstaged);
    sync_view(s);
    s.set_status("Unstaged section");
}

pub fn next_file(s: &mut State, _: &mut Tx) {
    s.changes.select_next();
    sync_view(s);
    if let Some(entry) = s.changes.selected_entry() {
        s.set_status(format!("{}: {}", entry.status_label(), entry.path));
    }
}

pub fn previous_file(s: &mut State, _: &mut Tx) {
    s.changes.select_previous();
    sync_view(s);
    if let Some(entry) = s.changes.selected_entry() {
        s.set_status(format!("{}: {}", entry.status_label(), entry.path));
    }
}

pub fn on_select_row(s: &mut State, row: ChangeListRow) {
    match row {
        ChangeListRow::Section(section, _) => {
            s.changes.select_section(section);
            s.set_status(format!("{} section", section.label()));
        }
        ChangeListRow::File(index) => {
            s.changes.select_index(index);
            if let Some(entry) = s.changes.selected_entry() {
                s.set_status(format!("{}: {}", entry.status_label(), entry.path));
            }
        }
    }
    sync_view(s);
}

pub fn stage_file(s: &mut State, _: &mut Tx) {
    if let Some(entry) = s.changes.selected_entry() {
        let path = entry.path.clone();
        s.pending_status = Some(format!("Staged {path}"));
        s.dispatch(RepoAction::StageFile(path));
    }
}

pub fn unstage_file(s: &mut State, _: &mut Tx) {
    if let Some(entry) = s.changes.selected_entry() {
        let path = entry.path.clone();
        s.pending_status = Some(format!("Unstaged {path}"));
        s.dispatch(RepoAction::UnstageFile(path));
    }
}

pub fn stage_all(s: &mut State, _: &mut Tx) {
    s.pending_status = Some("Staged all changes".to_owned());
    s.dispatch(RepoAction::StageAll);
}

pub fn discard_file(s: &mut State, _: &mut Tx) {
    let Some(entry) = s.changes.selected_entry() else {
        return;
    };
    if entry.conflicted {
        s.set_status("Resolve the conflict before discarding".to_owned());
        return;
    }
    let path = entry.path.clone();
    if s.changes.pending_discard.as_deref() == Some(path.as_str()) {
        s.changes.pending_discard = None;
        s.pending_status = Some(format!("Discarding {path}"));
        s.dispatch(RepoAction::DiscardFile(path));
    } else {
        s.changes.pending_discard = Some(path.clone());
        s.set_status(format!(
            "Confirm discard {path} (alt+y to confirm, alt+n to cancel)"
        ));
    }
}

pub fn confirm_discard(s: &mut State, _: &mut Tx) {
    if let Some(path) = s.changes.pending_discard.take() {
        s.pending_status = Some(format!("Discarding {path}"));
        s.dispatch(RepoAction::DiscardFile(path));
    }
}

pub fn cancel_discard(s: &mut State, _: &mut Tx) {
    if s.changes.pending_discard.take().is_some() {
        s.set_status("Discard cancelled".to_owned());
    }
}

pub fn undo_discard(s: &mut State, _: &mut Tx) {
    s.pending_status = Some("Restoring discarded changes".to_owned());
    s.dispatch(RepoAction::UndoDiscard);
}

fn stage_selection(s: &mut State, whole_hunk: bool, verb: &str) {
    if let Some(selection) = s.changes.hunk_selection(s, whole_hunk) {
        let label = selection.path.clone();
        s.pending_status = Some(format!("{verb} {label}"));
        let action = if verb == "Staged" {
            RepoAction::StageHunks(vec![selection])
        } else {
            RepoAction::UnstageHunks(vec![selection])
        };
        s.dispatch(action);
    }
}

pub fn stage_hunk(s: &mut State, _: &mut Tx) {
    stage_selection(s, true, "Staged");
}

pub fn unstage_hunk(s: &mut State, _: &mut Tx) {
    stage_selection(s, true, "Unstaged");
}

pub fn stage_line(s: &mut State, _: &mut Tx) {
    stage_selection(s, false, "Staged");
}

pub fn unstage_line(s: &mut State, _: &mut Tx) {
    stage_selection(s, false, "Unstaged");
}

pub fn load_large_file(s: &mut State, _: &mut Tx) {
    if let Some(entry) = s.changes.selected_entry() {
        let path = entry.path.clone();
        s.changes.loaded_large_files.insert(path.clone());
        sync_view(s);
        s.pending_status = Some(format!("Loaded full diff for {path}"));
    }
}

/// Renders the Changes view with staged/unstaged sections and the shared diff pane.
///
/// Without an open repository it falls back to [`diff_view::view`] so the M0 shell/smoke checks
/// keep their exact presentation.
pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    if !s.changes.loaded {
        return diff_view::view(s, cx);
    }
    let p = s.theme.paint();

    let button = |key: &'static str, label: &'static str, run: fn(&mut State, &mut Tx)| -> El {
        row()
            .key(key)
            .role("button")
            .label(label)
            .h(22.0)
            .px(space::S2)
            .center_y()
            .radius(p.radius_sm)
            .fill(p.control)
            .hover_fill(p.control_hover)
            .press_fill(p.control_press)
            .border(1.0, p.card_border)
            .child(text(label).font(type_::MONO_CAPTION).color(p.text))
            .on_press(run)
    };

    let controls = row()
        .key("changes-controls")
        .role("toolbar")
        .label("Changes actions")
        .w_full()
        .h(28.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(button("changes-stage-file", "Stage", stage_file))
        .child(button("changes-unstage-file", "Unstage", unstage_file))
        .child(button("changes-stage-all", "Stage all", stage_all))
        .child(button("changes-discard", "Discard", discard_file))
        .child(button("changes-undo", "Undo discard", undo_discard))
        .child(el().grow(1.0))
        .child(
            text(format!(
                "{} staged · {} unstaged",
                s.changes.entries_in(ChangeSection::Staged).len(),
                s.changes.entries_in(ChangeSection::Unstaged).len()
            ))
            .key("changes-counts")
            .font(type_::MONO_CAPTION)
            .color(p.text_secondary),
        );

    let list = col()
        .key("changes-sections")
        .role("listbox")
        .label("Changed files")
        .w_full()
        .h(196.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .key("changes-rows")
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_rows(
                    s.changes.display_rows.len(),
                    LIST_ROW_HEIGHT,
                    |_s: &State, i| Cow::Owned(format!("changes-row-{i}")),
                    |s: &State, i| render_list_row(s, i),
                ),
        );

    let notice_text = s
        .changes
        .active_notice()
        .map(str::to_owned)
        .or_else(|| s.changes.last_error.clone())
        .unwrap_or_else(|| {
            s.changes
                .selected_entry()
                .map(|e| {
                    format!(
                        "{} {} (+{} -{}{})",
                        e.status_label(),
                        e.path,
                        e.additions,
                        e.deletions,
                        e.rename_from
                            .as_deref()
                            .map(|from| format!(", renamed from {from}"))
                            .unwrap_or_default()
                    )
                })
                .unwrap_or_else(|| "No changes".to_owned())
        });
    let notice_color = if s.changes.active_notice().is_some() || s.changes.last_error.is_some() {
        p.warning
    } else {
        p.text_secondary
    };
    let notice = row()
        .key("changes-notice")
        .w_full()
        .h(22.0)
        .px(space::S2)
        .items_center()
        .fill(p.card)
        .border(1.0, p.separator)
        .child(
            text(notice_text.as_str())
                .key("changes-notice-text")
                .font(type_::MONO_CAPTION)
                .color(notice_color)
                .truncate_fade(),
        )
        .child(el().grow(1.0).min_w(0.0))
        .child(
            text(if s.changes.pending_discard.is_some() {
                "Confirm: alt+y / alt+n"
            } else {
                "alt+s stage · alt+u unstage · alt+d discard"
            })
            .font(type_::MONO_CAPTION)
            .color(p.accent),
        );

    let diff_pane = diff_view::view(s, cx);
    col()
        .key("changes-view")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(controls)
        .child(list)
        .child(notice)
        .child(diff_pane)
}

fn render_list_row(s: &State, i: usize) -> El {
    let p = s.theme.paint();
    let Some(row_spec) = s.changes.display_rows.get(i).copied() else {
        return row().h(LIST_ROW_HEIGHT);
    };
    match row_spec {
        ChangeListRow::Section(section, count) => row()
            .role("row")
            .label(format!("{} ({count})", section.label()))
            .h(LIST_ROW_HEIGHT)
            .w_full()
            .px(space::S2)
            .gap(space::S2)
            .items_center()
            .fill(p.control)
            .border(1.0, p.separator)
            .child(
                text(section.label())
                    .key(format!("changes-section-{}", section.key()))
                    .font(type_::LABEL)
                    .color(if s.changes.active_section == section {
                        p.text
                    } else {
                        p.text_secondary
                    }),
            )
            .child(
                text(format!("{count} file(s)"))
                    .font(type_::MONO_CAPTION)
                    .color(p.accent),
            ),
        ChangeListRow::File(entry_index) => {
            let Some(entry) = s.changes.entries.get(entry_index) else {
                return row().h(LIST_ROW_HEIGHT);
            };
            let selected = s.changes.selected == entry_index;
            let badge_color = match entry.status {
                FileStatus::Added | FileStatus::Copied => p.success,
                FileStatus::Deleted | FileStatus::Conflicted => p.danger,
                FileStatus::Renamed | FileStatus::Untracked => p.warning,
                _ => p.accent,
            };
            let label = format!("{} {}", entry.status_label(), entry.path);
            let mut r = row()
                .role("option")
                .label(label)
                .checked(selected)
                .h(LIST_ROW_HEIGHT)
                .w_full()
                .px(space::S2)
                .gap(space::S2)
                .items_center()
                .fill(if selected {
                    p.accent_selection_bg
                } else {
                    Color::TRANSPARENT
                })
                .border(
                    1.0,
                    if selected {
                        p.accent_selection_border
                    } else {
                        Color::TRANSPARENT
                    },
                )
                .on_press(move |st: &mut State, _: &mut Tx| {
                    on_select_row(st, ChangeListRow::File(entry_index));
                })
                .child(
                    text(entry.status_label())
                        .key(format!(
                            "changes-status-{entry_index}-{}",
                            entry.status_label()
                        ))
                        .font(type_::MONO_CAPTION)
                        .color(badge_color),
                )
                .child(
                    text(entry.path.as_str())
                        .key(format!(
                            "changes-file-{}-{}",
                            entry.section.key(),
                            entry_index
                        ))
                        .font(type_::BODY)
                        .color(p.text)
                        .truncate_fade(),
                );
            if let Some(from) = &entry.rename_from {
                r = r.child(
                    text(format!("← {from}"))
                        .key(format!("changes-rename-{entry_index}"))
                        .font(type_::MONO_CAPTION)
                        .color(p.accent),
                );
            }
            if entry.binary {
                r = r.child(
                    text("binary")
                        .key(format!("changes-binary-{entry_index}"))
                        .font(type_::MONO_CAPTION)
                        .color(p.warning),
                );
            } else if entry.too_large {
                r = r.child(
                    text("large")
                        .key(format!("changes-large-{entry_index}"))
                        .font(type_::MONO_CAPTION)
                        .color(p.warning),
                );
            }
            r.child(el().grow(1.0)).child(
                text(format!("+{} -{}", entry.additions, entry.deletions))
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_core::{DiffLine, LineKind, LineRange, Rename};
    use hallmark_git::status::StatusEntry;

    fn file(path: &str, status: FileStatus, lines: usize) -> FileDiff {
        let is_deleted = status == FileStatus::Deleted;
        let is_added = matches!(status, FileStatus::Added | FileStatus::Untracked);
        let kind = if is_deleted {
            LineKind::Removed
        } else if is_added {
            LineKind::Added
        } else {
            LineKind::Context
        };
        let diff_lines: Vec<DiffLine> = (0..lines)
            .map(|i| DiffLine {
                kind,
                text: format!("line {i}\n"),
                old_line: if is_added { None } else { Some(i as u64 + 1) },
                new_line: if is_deleted { None } else { Some(i as u64 + 1) },
            })
            .collect();
        FileDiff {
            path: path.to_owned(),
            status,
            old_mode: None,
            new_mode: None,
            rename: None,
            binary: None,
            hunks: if lines == 0 {
                Vec::new()
            } else {
                vec![hallmark_core::Hunk {
                    old_range: LineRange::new(1, if is_added { 0 } else { lines as u64 }),
                    new_range: LineRange::new(1, if is_deleted { 0 } else { lines as u64 }),
                    header: None,
                    lines: diff_lines,
                }]
            },
            mode_change_only: false,
        }
    }

    fn status_entry(path: &str, staged: StageStatus, unstaged: StageStatus) -> StatusEntry {
        StatusEntry {
            path: path.to_owned(),
            staged,
            unstaged,
        }
    }

    #[test]
    fn status_badges_cover_all_changed_file_kinds() {
        let mut changes = ChangesState::new();
        changes.status = Status {
            entries: vec![
                status_entry("added.txt", StageStatus::Added, StageStatus::Unmodified),
                status_entry("modified.txt", StageStatus::Modified, StageStatus::Modified),
                status_entry("deleted.txt", StageStatus::Unmodified, StageStatus::Deleted),
                status_entry(
                    "untracked.txt",
                    StageStatus::Unmodified,
                    StageStatus::Untracked,
                ),
                status_entry("conflict.txt", StageStatus::Unmerged, StageStatus::Unmerged),
                status_entry(
                    "staged-new.txt",
                    StageStatus::Added,
                    StageStatus::Unmodified,
                ),
            ],
            ..Status::default()
        };
        changes.staged_diff = Diff {
            files: vec![
                file("added.txt", FileStatus::Added, 2),
                file("staged-new.txt", FileStatus::Added, 1),
            ],
            truncated: false,
        };
        changes.unstaged_diff = Diff {
            files: vec![
                file("modified.txt", FileStatus::Modified, 3),
                file("deleted.txt", FileStatus::Deleted, 1),
            ],
            truncated: false,
        };
        changes.refresh_entries();
        let labels: Vec<&str> = changes
            .entries
            .iter()
            .map(ChangeEntry::status_label)
            .collect();
        for expected in ["added", "modified", "deleted", "untracked", "conflicted"] {
            assert!(labels.contains(&expected), "missing {expected}: {labels:?}");
        }
        assert_eq!(changes.entries_in(ChangeSection::Staged).len(), 3);
        assert_eq!(changes.entries_in(ChangeSection::Unstaged).len(), 4);
        assert!(
            changes
                .display_rows
                .contains(&ChangeListRow::Section(ChangeSection::Staged, 3))
        );
        assert!(
            changes
                .display_rows
                .contains(&ChangeListRow::Section(ChangeSection::Unstaged, 4))
        );
    }

    #[test]
    fn detects_renames_and_handles_binary_and_large_files() {
        let mut changes = ChangesState::new();
        changes.large_file_lines = 4;
        changes.status = Status {
            entries: vec![
                status_entry("old.rs", StageStatus::Deleted, StageStatus::Unmodified),
                status_entry("new.rs", StageStatus::Added, StageStatus::Unmodified),
                status_entry("blob.bin", StageStatus::Unmodified, StageStatus::Modified),
                status_entry("huge.rs", StageStatus::Unmodified, StageStatus::Modified),
            ],
            ..Status::default()
        };
        let mut binary = file("blob.bin", FileStatus::Modified, 0);
        binary.binary = Some(BinaryDiff {
            old_size: Some(2),
            new_size: Some(4),
            content_differs: true,
        });
        changes.unstaged_diff = Diff {
            files: vec![
                file("old.rs", FileStatus::Deleted, 5),
                file("new.rs", FileStatus::Added, 5),
                binary,
                file("huge.rs", FileStatus::Modified, 10),
            ],
            truncated: false,
        };
        changes.refresh_entries();
        let renamed = changes
            .entries
            .iter()
            .find(|e| e.path == "new.rs")
            .expect("new.rs");
        assert_eq!(renamed.status, FileStatus::Renamed);
        assert_eq!(renamed.rename_from.as_deref(), Some("old.rs"));
        let binary = changes
            .entries
            .iter()
            .find(|e| e.path == "blob.bin")
            .expect("blob.bin");
        assert!(binary.binary);
        assert_eq!(
            binary.notice(false),
            Some("Binary file — text diff unavailable")
        );
        let huge = changes
            .entries
            .iter()
            .find(|e| e.path == "huge.rs")
            .expect("huge.rs");
        assert!(huge.too_large);
        assert!(huge.notice(false).unwrap().contains("Large file"));

        changes.select_section(ChangeSection::Unstaged);
        changes.select_index(
            changes
                .entries
                .iter()
                .position(|e| e.path == "huge.rs")
                .unwrap(),
        );
        assert_eq!(changes.diff_for_active().files.len(), 1);
        assert!(changes.diff_for_active().files[0].hunks.is_empty());
        changes.loaded_large_files.insert("huge.rs".to_owned());
        assert_eq!(changes.diff_for_active().files[0].hunks.len(), 1);
    }

    #[test]
    fn detects_git_rename_metadata() {
        let mut changes = ChangesState::new();
        changes.status = Status {
            entries: vec![status_entry(
                "dest.rs",
                StageStatus::Renamed,
                StageStatus::Unmodified,
            )],
            ..Status::default()
        };
        let mut moved = file("dest.rs", FileStatus::Renamed, 1);
        moved.rename = Some(Rename {
            from: "src.rs".to_owned(),
            to: "dest.rs".to_owned(),
            similarity: Some(100),
        });
        changes.staged_diff = Diff {
            files: vec![moved],
            truncated: false,
        };
        changes.refresh_entries();
        assert_eq!(changes.entries[0].status, FileStatus::Renamed);
        assert_eq!(changes.entries[0].rename_from.as_deref(), Some("src.rs"));
    }

    #[test]
    fn registered_commands_have_unique_ids() {
        let ids: HashSet<&str> = commands().into_iter().map(|c| c.id).collect();
        assert_eq!(ids.len(), 16);
        assert!(ids.contains("changes.stage_hunk"));
        assert!(ids.contains("changes.undo_discard"));
    }
}
