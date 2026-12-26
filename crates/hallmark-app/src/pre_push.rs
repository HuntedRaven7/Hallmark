//! Pre-push review view: outgoing commit summary, combined diff with hunk navigation and reviewed
//! marks, risk flags anchored to diff lines, verification results and guarded push.
//!
//! The combined diff is rendered with the shared [`crate::diff_view`]; risk flags from
//! `hallmark_review::risk::RiskEngine` become [`AnnotationKind::Flag`] annotations on stable
//! [`LineAnchor`]s so they appear in the gutter of the same diff rows.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use hallmark_core::Diff;
use hallmark_review::risk::{Anchor as RiskAnchor, RepoState, RiskConfig, RiskReport, Severity};
use hallmark_review::verify::{
    CommandOutcome, Verification, VerificationStatus, VerificationStore, VerifyConfig, VerifyTarget,
};
use rune::tok::{space, type_};
use rune::{Chord, ChordKey, ChordMod, Color, Cx, El, Tx, col, el, row, text};

use crate::State;
use crate::changes::{RepoAction, RepoSnapshot};
use crate::command::Command;
use crate::diff_view::{self, Annotation, AnnotationKind, DiffRow, DiffViewerState, LineAnchor};
use crate::shell::ViewId;
use crate::theme;

/// One outgoing commit shown in the pre-push summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitSummary {
    pub short_id: String,
    pub subject: String,
}

/// How strongly the push button is guarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushDecisionKind {
    Allowed,
    Warned,
    Blocked,
}

impl PushDecisionKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Allowed => "Push",
            Self::Warned => "Push (confirm)",
            Self::Blocked => "Push blocked",
        }
    }
}

/// Result of evaluating risk flags, verification and sync state before pushing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushDecision {
    pub kind: PushDecisionKind,
    pub reasons: Vec<String>,
}

/// UI state of the pre-push review view.
#[derive(Clone, Debug)]
pub struct PrePushState {
    pub loaded: bool,
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u64,
    pub behind: u64,
    pub outgoing_commits: Vec<CommitSummary>,
    pub diff: Diff,
    /// `(path, hunk_index)` pairs reviewed during this session.
    pub reviewed: BTreeSet<(String, usize)>,
    /// Index into [`Self::hunks`], kept in sync with [`crate::State::diff_view`].
    pub selected_hunk: usize,
    pub risk_config: RiskConfig,
    pub risk_report: RiskReport,
    pub repo_state: RepoState,
    pub verify_config: Option<VerifyConfig>,
    pub verify_store: VerificationStore,
    /// Set after a warned push press; a second press performs the push.
    pub push_confirmation: bool,
    /// Whether this session's pre-push review drawer is open (M7, issue #126).
    pub drawer_open: bool,
    pub last_error: Option<String>,
    /// Current combined diff digest, used to clear stale reviewed marks when the diff changes.
    digest: String,
    /// True when expensive diff/risk/verification models were evicted for an inactive tab (#135).
    pub diff_evicted: bool,
}

impl Default for PrePushState {
    fn default() -> Self {
        Self::new()
    }
}

impl PrePushState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            loaded: false,
            branch: None,
            upstream: None,
            ahead: 0,
            behind: 0,
            outgoing_commits: Vec::new(),
            diff: Diff::default(),
            reviewed: BTreeSet::new(),
            selected_hunk: 0,
            risk_config: RiskConfig::default(),
            risk_report: RiskReport::default(),
            repo_state: RepoState::default(),
            verify_config: None,
            verify_store: VerificationStore::default(),
            push_confirmation: false,
            drawer_open: false,
            last_error: None,
            digest: String::new(),
            diff_evicted: false,
        }
    }

    /// Evicts expensive diff/risk/verification models for an inactive tab while preserving
    /// lightweight selection, reviewed marks, digest and badge-relevant metadata (#135).
    pub fn evict_expensive(&mut self) {
        self.diff = Diff::default();
        self.outgoing_commits.clear();
        self.risk_report = RiskReport::default();
        self.repo_state = RepoState::default();
        self.verify_config = None;
        self.verify_store = VerificationStore::default();
        self.push_confirmation = false;
        self.last_error = None;
        self.diff_evicted = true;
    }

    /// Approximate heap bytes held by the expensive cached diff models (#135).
    #[must_use]
    pub fn cached_diff_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>();
        for file in &self.diff.files {
            bytes += file.path.len();
            for hunk in &file.hunks {
                bytes += hunk.header.as_ref().map_or(0, String::len);
                bytes += hunk.lines.len() * std::mem::size_of::<hallmark_core::DiffLine>();
                for line in &hunk.lines {
                    bytes += line.text.len();
                }
            }
        }
        for commit in &self.outgoing_commits {
            bytes += commit.short_id.len() + commit.subject.len();
        }
        bytes
    }

    /// Apply a fresh repository snapshot, dropping reviewed marks if the diff changed.
    pub fn apply_snapshot(&mut self, snapshot: &RepoSnapshot) {
        self.loaded = true;
        self.diff_evicted = false;
        if let Some(sync) = &snapshot.sync {
            self.branch = Some(sync.branch.clone());
            self.upstream = sync.upstream.clone();
            self.ahead = sync.ahead;
            self.behind = sync.behind;
        }
        self.outgoing_commits = snapshot.outgoing_commits.clone();
        self.diff = snapshot.outgoing_diff.clone();
        self.risk_report = snapshot.risk_report.clone();
        self.repo_state = snapshot.repo_state.clone();
        self.verify_config = snapshot.verify_config.clone();
        self.verify_store = snapshot.verify_store.clone();
        self.push_confirmation = false;
        let digest = hallmark_review::verify::diff_digest(&self.diff);
        if digest != self.digest {
            self.reviewed.clear();
            self.selected_hunk = 0;
            self.digest = digest;
        }
        self.verify_store
            .sync_target(&VerifyTarget::from_diff(&self.diff));
        let count = self.hunk_count();
        self.selected_hunk = self.selected_hunk.min(count.saturating_sub(1));
    }

    /// All hunks of the combined diff in document order: `(path, hunk_index, header)`.
    #[must_use]
    pub fn hunks(&self) -> Vec<(String, usize, Option<String>)> {
        let mut out = Vec::new();
        for file in &self.diff.files {
            for (index, hunk) in file.hunks.iter().enumerate() {
                out.push((file.path.clone(), index, hunk.header.clone()));
            }
        }
        out
    }

    #[must_use]
    pub fn hunk_count(&self) -> usize {
        self.diff.files.iter().map(|file| file.hunks.len()).sum()
    }

    #[must_use]
    pub fn is_reviewed(&self, path: &str, hunk_index: usize) -> bool {
        self.reviewed.contains(&(path.to_owned(), hunk_index))
    }

    #[must_use]
    pub fn reviewed_count(&self) -> usize {
        let hunks = self.hunks();
        hunks
            .iter()
            .filter(|(path, index, _)| self.is_reviewed(path, *index))
            .count()
    }

    pub fn mark_reviewed(&mut self, path: &str, hunk_index: usize) {
        self.reviewed.insert((path.to_owned(), hunk_index));
    }

    pub fn mark_all_reviewed(&mut self) {
        for (path, index, _) in self.hunks() {
            self.reviewed.insert((path, index));
        }
    }

    pub fn clear_reviewed(&mut self) {
        self.reviewed.clear();
    }

    pub fn select_hunk(&mut self, index: usize) {
        let count = self.hunk_count();
        if count > 0 {
            self.selected_hunk = index.min(count - 1);
        }
    }

    pub fn select_next_hunk(&mut self) {
        let count = self.hunk_count();
        if count > 0 {
            self.selected_hunk = (self.selected_hunk + 1).min(count - 1);
        }
    }

    pub fn select_previous_hunk(&mut self) {
        self.selected_hunk = self.selected_hunk.saturating_sub(1);
    }

    /// Currently selected hunk of the combined diff, if any.
    #[must_use]
    pub fn selected_hunk_id(&self) -> Option<(String, usize)> {
        self.hunks()
            .get(self.selected_hunk)
            .map(|(path, index, _)| (path.clone(), *index))
    }

    #[must_use]
    pub fn active_flags(&self) -> Vec<&hallmark_review::risk::RiskFlag> {
        self.risk_report.active().collect()
    }

    /// Flags attached to a specific hunk's file.
    #[must_use]
    pub fn flags_for_path(&self, path: &str) -> Vec<&hallmark_review::risk::RiskFlag> {
        self.risk_report
            .active()
            .filter(|flag| flag.anchors.iter().any(|anchor| anchor.path == path))
            .collect()
    }

    #[must_use]
    pub fn verify_status(&self) -> String {
        let target = VerifyTarget::from_diff(&self.diff);
        match self.verify_store.for_target(&target) {
            None if self.verify_store.latest().is_some() => "Verify: stale".to_owned(),
            None => "Verify: not run".to_owned(),
            Some(v) => match v.status {
                VerificationStatus::Passed => format!(
                    "Verify: passed ({}/{})",
                    v.results.iter().filter(|r| r.passed()).count(),
                    v.results.len()
                ),
                VerificationStatus::Failed => {
                    let failure = v
                        .results
                        .iter()
                        .find(|r| r.outcome == CommandOutcome::Failed)
                        .map(|r| format!("exit {:?}", r.exit_code))
                        .unwrap_or_else(|| "failed".to_owned());
                    format!("Verify: FAILED ({failure})")
                }
                VerificationStatus::Cancelled => "Verify: cancelled".to_owned(),
                VerificationStatus::Error => "Verify: error".to_owned(),
            },
        }
    }

    /// Short, bounded verification output for the status strip.
    #[must_use]
    pub fn verify_output(&self) -> String {
        let target = VerifyTarget::from_diff(&self.diff);
        let Some(v) = self.verify_store.for_target(&target) else {
            return "No verification output".to_owned();
        };
        let output = v.combined_output();
        let line = output
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("No verification output");
        truncate(line, 96)
    }

    /// Push gate: blocks on high-severity risks, failed verification, divergence or nothing to
    /// push; warns on remaining risk flags, unreviewed hunks or missing verification.
    #[must_use]
    pub fn push_decision(&self) -> PushDecision {
        let mut reasons = Vec::new();
        let mut blocked = false;
        if self.ahead == 0 {
            blocked = true;
            reasons.push("nothing to push".to_owned());
        }
        if self.behind > 0 {
            blocked = true;
            reasons.push(format!("{} commit(s) behind upstream", self.behind));
        }
        let active = self.active_flags();
        let high = active
            .iter()
            .filter(|flag| flag.severity == Severity::High)
            .count();
        if high > 0 {
            blocked = true;
            reasons.push(format!("{high} high-severity risk flag(s) unresolved"));
        } else if !active.is_empty() {
            reasons.push(format!("{} risk flag(s) need review", active.len()));
        }
        let target = VerifyTarget::from_diff(&self.diff);
        match self.verify_store.for_target(&target) {
            None if self.verify_store.latest().is_some() => {
                reasons.push("verify result stale for this diff".to_owned());
            }
            None => reasons.push("verify not run for this diff".to_owned()),
            Some(v) if v.status != VerificationStatus::Passed => {
                blocked = true;
                reasons.push(format!("verify step {}", verify_status_label(v.status)));
            }
            Some(_) => {}
        }
        let unreviewed = self.hunk_count().saturating_sub(self.reviewed_count());
        if unreviewed > 0 {
            reasons.push(format!("{unreviewed} hunk(s) not reviewed"));
        }
        let kind = if blocked {
            PushDecisionKind::Blocked
        } else if reasons.is_empty() {
            PushDecisionKind::Allowed
        } else {
            PushDecisionKind::Warned
        };
        PushDecision { kind, reasons }
    }

    /// Suppress the first active risk flag with a recorded reason, updating the push gate.
    pub fn suppress_first_flag(&mut self, reason: impl Into<String>) -> Option<String> {
        let flag = self.risk_report.active().next()?.clone();
        let count = self
            .risk_report
            .suppress_matching(&flag.rule, flag.primary_path(), reason);
        (count > 0).then_some(flag.message)
    }

    /// Number of risk flags suppressed with a recorded reason.
    #[must_use]
    pub fn suppressed_count(&self) -> usize {
        self.risk_report.suppressed().count()
    }

    /// Most recent recorded suppression reason, for display in the review status strip.
    #[must_use]
    pub fn suppression_summary(&self) -> Option<String> {
        self.risk_report
            .suppressed()
            .filter_map(|flag| flag.suppression.as_ref())
            .last()
            .map(|suppression| {
                truncate(
                    &format!(
                        "{} suppressed ({})",
                        self.suppressed_count(),
                        suppression.reason
                    ),
                    48,
                )
            })
    }

    /// Index of the next hunk whose file carries an active risk flag, wrapping around.
    #[must_use]
    pub fn next_flagged_hunk(&self) -> Option<usize> {
        let hunks = self.hunks();
        if hunks.is_empty() {
            return None;
        }
        let start = self.selected_hunk + 1;
        (0..hunks.len())
            .map(|offset| (start + offset) % hunks.len())
            .find(|&index| !self.flags_for_path(&hunks[index].0).is_empty())
    }

    /// Replace flag annotations in `viewer`, keeping review comments intact.
    pub fn refresh_annotations(&self, viewer: &mut DiffViewerState) {
        viewer
            .annotations
            .retain(|a| a.kind != AnnotationKind::Flag);
        for flag in self.risk_report.active() {
            for target in &flag.anchors {
                let anchor = anchor_for_risk(viewer, target);
                viewer.annotate(Annotation {
                    anchor,
                    kind: AnnotationKind::Flag,
                    label: flag.message.clone(),
                });
            }
        }
    }
}

fn verify_status_label(status: VerificationStatus) -> &'static str {
    match status {
        VerificationStatus::Passed => "passed",
        VerificationStatus::Failed => "failed",
        VerificationStatus::Cancelled => "cancelled",
        VerificationStatus::Error => "error",
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn anchor_for_risk(viewer: &DiffViewerState, target: &RiskAnchor) -> LineAnchor {
    let mut fallback: Option<LineAnchor> = None;
    for index in 0..viewer.row_count() {
        let Some(row) = viewer.row(index) else {
            continue;
        };
        let anchor = row.anchor();
        if anchor.path != target.path {
            continue;
        }
        if fallback.is_none() {
            fallback = Some(anchor.clone());
        }
        let file_level = target.old_line.is_none() && target.new_line.is_none();
        if (file_level && matches!(row, DiffRow::FileHeader { .. }))
            || (anchor.old_line == target.old_line && anchor.new_line == target.new_line)
        {
            return anchor.clone();
        }
    }
    fallback.unwrap_or(LineAnchor {
        path: target.path.clone(),
        side: if target.new_line.is_some() {
            diff_view::DiffSide::New
        } else {
            diff_view::DiffSide::Old
        },
        old_line: target.old_line,
        new_line: target.new_line,
        hunk_index: 0,
        line_index: 0,
    })
}

/// Load a repo's verification config from `.hallmark/verify.json`, falling back to auto-detection.
#[must_use]
pub fn load_verify_config(root: &Path) -> Option<VerifyConfig> {
    if let Ok(text) = fs::read_to_string(root.join(".hallmark").join("verify.json"))
        && let Ok(config) = serde_json::from_str::<VerifyConfig>(&text)
        && config.validate().is_ok()
    {
        return Some(config);
    }
    let detected = VerifyConfig::detect(root);
    (!detected.commands.is_empty() && detected.validate().is_ok()).then_some(detected)
}

/// Sync [`crate::State::diff_view`] with the combined outgoing diff and its risk annotations.
pub fn sync_view(state: &mut State) {
    crate::tabs::ensure_active_diff(state);
    if !state.pre_push.loaded {
        return;
    }
    let options = state.diff_view.options.clone();
    let mut viewer = DiffViewerState::new(state.pre_push.diff.clone());
    viewer.options = options;
    viewer.select_hunk(state.pre_push.selected_hunk);
    state.pre_push.refresh_annotations(&mut viewer);
    state.diff_view = viewer;
    state.hunk_lines = (0..state.diff_view.hunks().len()).collect();
    state.selected_hunk = state.diff_view.selected_hunk();
    state.pre_push.selected_hunk = state.selected_hunk;
}

/// Record a verification result produced by [`hallmark_review::verify::VerifyRunner`].
pub fn record_verification(state: &mut State, verification: Verification) {
    state.pre_push.verify_store.record(verification);
    state.pre_push.push_confirmation = false;
    crate::tabs::sync_badges(state);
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
            id: "review.toggle_drawer",
            title: "Toggle pre-push review drawer",
            category: "Review",
            chord: primary_key(ChordKey::Char('r')),
            run: toggle_drawer,
        },
        Command {
            id: "review.mark_reviewed",
            title: "Mark current hunk reviewed",
            category: "Review",
            chord: primary_key(ChordKey::Char('r')).with(ChordMod::Shift),
            run: mark_reviewed,
        },
        Command {
            id: "review.mark_all_reviewed",
            title: "Mark all outgoing hunks reviewed",
            category: "Review",
            chord: alt_key(ChordKey::Char('m')),
            run: mark_all_reviewed,
        },
        Command {
            id: "review.next_risk",
            title: "Jump to next risk flag",
            category: "Review",
            chord: alt_key(ChordKey::Char('f')),
            run: next_risk,
        },
        Command {
            id: "review.suppress_flag",
            title: "Suppress first risk flag with reason",
            category: "Review",
            chord: alt_key(ChordKey::Char('x')),
            run: suppress_flag,
        },
        Command {
            id: "review.run_verify",
            title: "Run configured verification",
            category: "Review",
            chord: primary_key(ChordKey::Char('v')).with(ChordMod::Shift),
            run: run_verify,
        },
        Command {
            id: "review.push",
            title: "Push reviewed commits",
            category: "Review",
            chord: primary_key(ChordKey::Char('p')).with(ChordMod::Shift),
            run: push,
        },
    ]
}

/// Closes this session's pre-push review drawer and restores the Changes diff viewer.
pub fn close_drawer(s: &mut State) {
    if !s.pre_push.drawer_open {
        return;
    }
    s.pre_push.drawer_open = false;
    if s.view != ViewId::Review {
        crate::changes::sync_view(s);
    }
    crate::tabs::sync_badges(s);
}

/// Toggles the active session's pre-push review drawer (M7, issue #126).
pub fn toggle_drawer(s: &mut State, _: &mut Tx) {
    if s.pre_push.drawer_open {
        close_drawer(s);
        return;
    }
    if s.view == ViewId::Review {
        s.view = ViewId::Changes;
    }
    s.pre_push.drawer_open = true;
    sync_view(s);
    crate::tabs::sync_badges(s);
    s.set_status("Pre-push review drawer");
}

pub fn mark_reviewed(s: &mut State, _: &mut Tx) {
    if let Some((path, index)) = s.pre_push.selected_hunk_id() {
        s.pre_push.mark_reviewed(&path, index);
        if index + 1 < s.pre_push.hunk_count() {
            s.pre_push.select_next_hunk();
        }
        sync_view(s);
        crate::tabs::sync_badges(s);
        s.set_status(format!(
            "Hunk reviewed ({}/{})",
            s.pre_push.reviewed_count(),
            s.pre_push.hunk_count()
        ));
    }
}

pub fn mark_all_reviewed(s: &mut State, _: &mut Tx) {
    s.pre_push.mark_all_reviewed();
    sync_view(s);
    crate::tabs::sync_badges(s);
    s.set_status(format!("All {} hunk(s) reviewed", s.pre_push.hunk_count()));
}

pub fn next_risk(s: &mut State, _: &mut Tx) {
    if let Some(index) = s.pre_push.next_flagged_hunk() {
        s.pre_push.select_hunk(index);
        sync_view(s);
        crate::tabs::sync_badges(s);
        s.set_status(format!(
            "Risk flag at hunk {} of {}",
            index + 1,
            s.pre_push.hunk_count()
        ));
    } else {
        s.set_status("No risk flags");
    }
}

pub fn suppress_flag(s: &mut State, _: &mut Tx) {
    match s.pre_push.suppress_first_flag("Reviewed and accepted") {
        Some(message) => {
            sync_view(s);
            crate::tabs::sync_badges(s);
            s.set_status(format!("Suppressed: {message}"));
        }
        None => s.set_status("No active risk flags"),
    }
}

pub fn run_verify(s: &mut State, _: &mut Tx) {
    s.pending_status = Some("Running verification…".to_owned());
    s.dispatch(RepoAction::RunVerify);
}

pub fn push(s: &mut State, _: &mut Tx) {
    let decision = s.pre_push.push_decision();
    match decision.kind {
        PushDecisionKind::Blocked => {
            s.set_status(format!("Push blocked: {}", decision.reasons.join("; ")));
        }
        PushDecisionKind::Warned => {
            if s.pre_push.push_confirmation {
                s.pre_push.push_confirmation = false;
                s.pending_status = Some("Pushing…".to_owned());
                s.dispatch(RepoAction::Push { force: false });
            } else {
                s.pre_push.push_confirmation = true;
                s.set_status(format!(
                    "Push warning: {} — press again to confirm",
                    decision.reasons.join("; ")
                ));
            }
        }
        PushDecisionKind::Allowed => {
            s.pending_status = Some("Pushing…".to_owned());
            s.dispatch(RepoAction::Push { force: false });
        }
    }
}

pub fn on_select_hunk(s: &mut State, index: usize) {
    s.pre_push.select_hunk(index);
    sync_view(s);
    s.set_status(format!("Hunk {} of {}", index + 1, s.pre_push.hunk_count()));
}

/// Renders the pre-push review view with a summary strip and the shared diff pane.
///
/// Without an open repository it falls back to [`diff_view::view`] to preserve the M0 shell
/// presentation.
pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    if !s.pre_push.loaded {
        return diff_view::view(s, cx);
    }
    let p = s.theme.paint();
    let review = &s.pre_push;
    let decision = review.push_decision();

    let summary = row()
        .key("review-summary")
        .role("region")
        .label("Outgoing commit summary")
        .w_full()
        .h(28.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(
            text(format!(
                "{} → {}  ↑{} ↓{}",
                review.branch.as_deref().unwrap_or("HEAD"),
                review.upstream.as_deref().unwrap_or("no upstream"),
                review.ahead,
                review.behind
            ))
            .key("review-ahead-behind")
            .font(type_::LABEL)
            .color(p.text)
            .truncate_fade(),
        )
        .child(
            text(format!(
                "{} outgoing commit(s)",
                review.outgoing_commits.len()
            ))
            .key("review-commit-count")
            .font(type_::MONO_CAPTION)
            .color(p.accent)
            .truncate_fade(),
        )
        .child(el().grow(1.0).min_w(0.0))
        .child(
            text(review.verify_status())
                .key("review-verify-status")
                .font(type_::MONO_CAPTION)
                .truncate_fade()
                .color(if review.verify_status().contains("passed") {
                    p.ci_success
                } else if review.verify_status().contains("FAILED")
                    || review.verify_status().contains("error")
                {
                    p.ci_failure
                } else {
                    p.ci_pending
                }),
        );

    let commits = row()
        .key("review-commits")
        .role("listbox")
        .label("Outgoing commits")
        .w_full()
        .h(24.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.card)
        .border(1.0, p.separator);
    let mut commits = commits.child(
        text("Outgoing:")
            .font(type_::MONO_CAPTION)
            .color(p.text_secondary),
    );
    if review.outgoing_commits.is_empty() {
        commits = commits.child(
            text("none")
                .key("review-commit-row-empty")
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        );
    }
    for (i, commit) in review.outgoing_commits.iter().take(3).enumerate() {
        commits = commits.child(
            text(format!(
                "{} {}",
                commit.short_id,
                truncate(&commit.subject, 40)
            ))
            .key(format!("review-commit-row-{i}"))
            .font(type_::MONO_CAPTION)
            .color(p.text)
            .truncate_fade(),
        );
    }

    let selected = review
        .hunks()
        .get(review.selected_hunk)
        .map(|(path, index, _)| (path.clone(), *index));
    let reviewed_mark = selected
        .as_ref()
        .is_some_and(|(path, index)| review.is_reviewed(path, *index));
    let selected_flags = selected
        .as_ref()
        .map(|(path, _)| review.flags_for_path(path).len())
        .unwrap_or(0);

    let button = |key: &'static str, label: &'static str, run: fn(&mut State, &mut Tx)| -> El {
        theme::focus_ring(
            row()
                .key(key)
                .role("button")
                .label(label)
                .h(22.0)
                .px(space::S2)
                .center_y()
                .radius(p.radius_sm)
                .fill(p.control)
                .border(1.0, p.card_border)
                .child(text(label).font(type_::MONO_CAPTION).color(p.text))
                .on_press(run),
            &p,
        )
    };

    let controls = row()
        .key("review-controls")
        .role("toolbar")
        .label("Review actions")
        .w_full()
        .h(26.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.card)
        .border(1.0, p.separator)
        .child(
            text(format!(
                "Hunk {}/{} · {} · {} flag(s)",
                if review.hunk_count() == 0 {
                    0
                } else {
                    review.selected_hunk + 1
                },
                review.hunk_count(),
                if reviewed_mark {
                    "✓ reviewed"
                } else {
                    "○ unreviewed"
                },
                selected_flags
            ))
            .key("review-hunk-status")
            .font(type_::MONO_CAPTION)
            .color(if reviewed_mark {
                p.review_approved
            } else {
                p.text
            }),
        )
        .child(
            text(format!(
                "{}/{} reviewed",
                review.reviewed_count(),
                review.hunk_count()
            ))
            .key("review-reviewed-count")
            .font(type_::MONO_CAPTION)
            .color(p.text_secondary),
        )
        .child(button(
            "review-mark-reviewed",
            "Mark reviewed",
            mark_reviewed,
        ))
        .child(button("review-run-verify", "Run verify", run_verify))
        .child(el().grow(1.0))
        .child(theme::focus_ring(
            row()
                .key("review-push-button")
                .role("button")
                .label(decision.kind.label())
                .disabled(decision.kind == PushDecisionKind::Blocked)
                .h(22.0)
                .px(space::S2)
                .center_y()
                .radius(p.radius_sm)
                .fill(if decision.kind == PushDecisionKind::Blocked {
                    p.control
                } else {
                    p.accent_bg
                })
                .border(
                    1.0,
                    if decision.kind == PushDecisionKind::Blocked {
                        p.separator
                    } else {
                        p.accent_selection_border
                    },
                )
                .child(text(decision.kind.label()).font(type_::MONO_CAPTION).color(
                    if decision.kind == PushDecisionKind::Blocked {
                        p.text_disabled
                    } else {
                        p.text_on_accent
                    },
                ))
                .on_press(push),
            &p,
        ));

    let mut chips = row()
        .key("review-hunk-marks")
        .role("listbox")
        .label("Per-hunk reviewed marks")
        .w_full()
        .h(24.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.card)
        .border(1.0, p.separator);
    for (index, (path, hunk_index, _)) in review.hunks().iter().take(8).enumerate() {
        let done = review.is_reviewed(path, *hunk_index);
        let active = index == review.selected_hunk;
        chips = chips.child(
            row()
                .key(format!("review-hunk-chip-{index}"))
                .role("button")
                .label(format!(
                    "Hunk {} {}",
                    index + 1,
                    if done { "✓" } else { "○" }
                ))
                .checked(active)
                .h(18.0)
                .px(space::S2)
                .center_y()
                .radius(p.radius_sm)
                .fill(if active {
                    p.accent_selection_bg
                } else {
                    Color::TRANSPARENT
                })
                .border(
                    1.0,
                    if active {
                        p.accent_selection_border
                    } else {
                        p.separator
                    },
                )
                .child(
                    text(format!("H{} {}", index + 1, if done { "✓" } else { "○" }))
                        .font(type_::MONO_CAPTION)
                        .color(if done {
                            p.review_approved
                        } else {
                            p.text_secondary
                        }),
                )
                .on_press(move |st: &mut State, _: &mut Tx| on_select_hunk(st, index)),
        );
    }

    let flags = review.active_flags();
    let mut flag_summary = if flags.is_empty() {
        "No active risk flags".to_owned()
    } else {
        format!(
            "{} risk flag(s): {}",
            flags.len(),
            truncate(&flags[0].message, 48)
        )
    };
    if let Some(suppressed) = review.suppression_summary() {
        flag_summary.push_str(" · ");
        flag_summary.push_str(&suppressed);
        flag_summary = truncate(&flag_summary, 56);
    }
    let decision_summary = if decision.reasons.is_empty() {
        "Ready to push".to_owned()
    } else {
        truncate(
            &format!("{}: {}", decision.kind.label(), decision.reasons.join("; ")),
            56,
        )
    };
    let status_strip = row()
        .key("review-flags")
        .role("status")
        .label("Risk flags and push gate")
        .w_full()
        .h(22.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.card)
        .border(1.0, p.separator)
        .child(
            text(flag_summary)
                .key("review-risk-status")
                .font(type_::MONO_CAPTION)
                .color(if flags.is_empty() {
                    p.success
                } else {
                    p.risk_medium
                })
                .truncate_fade(),
        )
        .child(el().grow(1.0).min_w(0.0))
        .child(
            text(decision_summary)
                .key("review-push-status")
                .font(type_::MONO_CAPTION)
                .color(if decision.kind == PushDecisionKind::Blocked {
                    p.danger
                } else {
                    p.text_secondary
                })
                .truncate_fade(),
        );

    let diff_pane = diff_view::view(s, cx);
    col()
        .key("pre-push-view")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(summary)
        .child(commits)
        .child(controls)
        .child(chips)
        .child(status_strip)
        .child(diff_pane)
}

/// Switch the shell to the pre-push review view and sync the shared diff viewer.
pub fn open(s: &mut State, tx: &mut Tx) {
    crate::shell::set_view(s, tx, ViewId::Review);
    sync_view(s);
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_core::{FileStatus, Hunk, LineKind};
    use hallmark_git::status::Status;
    use hallmark_review::risk::{Anchor, FlagKind, RiskFlag, Severity};
    use hallmark_review::verify::{CommandOutcome, CommandResult, Verification, VerifyTarget};
    use std::collections::HashSet;

    fn sample_diff() -> Diff {
        Diff {
            files: vec![hallmark_core::FileDiff {
                path: "src/lib.rs".to_owned(),
                status: FileStatus::Modified,
                old_mode: None,
                new_mode: None,
                rename: None,
                binary: None,
                hunks: vec![
                    Hunk::from_parts(
                        1,
                        1,
                        Some("@@ -1 +1 @@".to_owned()),
                        &[(LineKind::Removed, "old"), (LineKind::Added, "new")],
                    ),
                    Hunk::from_parts(
                        10,
                        10,
                        Some("@@ -10 +10 @@".to_owned()),
                        &[(LineKind::Added, "another")],
                    ),
                ],
                mode_change_only: false,
            }],
            truncated: false,
        }
    }

    fn snapshot(
        diff: Diff,
        risk_report: RiskReport,
        verification: Option<Verification>,
    ) -> RepoSnapshot {
        let mut verify_store = VerificationStore::default();
        if let Some(v) = verification {
            verify_store.record(v);
        }
        RepoSnapshot {
            status: Status::default(),
            staged_diff: Diff::default(),
            unstaged_diff: Diff::default(),
            sync: Some(hallmark_git::SyncStatus {
                branch: "main".to_owned(),
                upstream: Some("origin/main".to_owned()),
                ahead: 2,
                behind: 1,
            }),
            outgoing_commits: vec![
                CommitSummary {
                    short_id: "aaa1111".into(),
                    subject: "first".into(),
                },
                CommitSummary {
                    short_id: "bbb2222".into(),
                    subject: "second".into(),
                },
            ],
            outgoing_diff: diff,
            risk_report,
            working_risk_report: RiskReport::default(),
            repo_state: RepoState::default(),
            verify_config: None,
            verify_store,
        }
    }

    fn verification(status: VerificationStatus) -> Verification {
        Verification {
            id: "verify-1".to_owned(),
            target: VerifyTarget::Diff { digest: "d".into() },
            root: ".".to_owned(),
            results: vec![CommandResult {
                command_name: "test".into(),
                program: "git".into(),
                args: vec![],
                exit_code: Some(1),
                stdout: String::new(),
                stderr: "failed".into(),
                outcome: if status == VerificationStatus::Passed {
                    CommandOutcome::Passed
                } else {
                    CommandOutcome::Failed
                },
                started_at: 0,
                finished_at: 0,
            }],
            status,
            started_at: 0,
            finished_at: 0,
            stale: false,
        }
    }

    #[test]
    fn hunk_reviewed_marks_and_navigation() {
        let mut state = PrePushState::new();
        state.apply_snapshot(&snapshot(sample_diff(), RiskReport::default(), None));
        assert_eq!(state.hunk_count(), 2);
        assert_eq!(state.reviewed_count(), 0);
        state.mark_reviewed("src/lib.rs", 0);
        assert!(state.is_reviewed("src/lib.rs", 0));
        assert_eq!(state.reviewed_count(), 1);
        state.mark_all_reviewed();
        assert_eq!(state.reviewed_count(), 2);
        state.clear_reviewed();
        assert_eq!(state.reviewed_count(), 0);
        state.select_next_hunk();
        assert_eq!(state.selected_hunk, 1);
        state.select_previous_hunk();
        assert_eq!(state.selected_hunk, 0);
    }

    #[test]
    fn push_gate_blocks_high_risk_and_failed_verify() {
        let flag = RiskFlag {
            id: "risk.deleted_test:tests/a.rs:1:0:0".into(),
            rule: "risk.deleted_test".into(),
            kind: FlagKind::DeletedTest,
            severity: Severity::High,
            message: "Test file deleted: tests/a.rs".into(),
            detail: None,
            anchors: vec![Anchor::new("tests/a.rs", Some(1), None)],
            suppression: None,
        };
        let mut report = RiskReport::default();
        report.flags.push(flag);
        let mut state = PrePushState::new();
        state.apply_snapshot(&snapshot(
            sample_diff(),
            report,
            Some(verification(VerificationStatus::Failed)),
        ));
        assert_eq!(state.push_decision().kind, PushDecisionKind::Blocked);
        assert!(state.active_flags().len() == 1);

        state.suppress_first_flag("intentional");
        assert!(state.active_flags().is_empty());
        assert_eq!(state.push_decision().kind, PushDecisionKind::Blocked);
    }

    #[test]
    fn risk_flags_attach_to_diff_line_anchors() {
        let diff = sample_diff();
        let mut state = PrePushState::new();
        let mut report = RiskReport::default();
        report.flags.push(RiskFlag {
            id: "risk.skipped_test:src/lib.rs:0:2:0".into(),
            rule: "risk.skipped_test".into(),
            kind: FlagKind::SkippedTest,
            severity: Severity::Warning,
            message: "Skipped test".into(),
            detail: None,
            anchors: vec![Anchor::new("src/lib.rs", None, Some(10))],
            suppression: None,
        });
        state.apply_snapshot(&snapshot(diff, report, None));
        let mut viewer = DiffViewerState::new(state.diff.clone());
        state.refresh_annotations(&mut viewer);
        assert_eq!(viewer.annotations.len(), 1);
        assert_eq!(viewer.annotations[0].kind, AnnotationKind::Flag);
        assert_eq!(viewer.annotations[0].anchor.new_line, Some(10));
        assert!(
            viewer
                .annotation_marker(&viewer.annotations[0].anchor)
                .is_some()
        );
    }

    #[test]
    fn registry_contains_review_commands() {
        let ids: HashSet<&str> = commands().into_iter().map(|c| c.id).collect();
        assert_eq!(ids.len(), 7);
        assert!(ids.contains("review.toggle_drawer"));
        assert!(ids.contains("review.push"));
        assert!(ids.contains("review.run_verify"));
        assert!(ids.contains("review.mark_reviewed"));
    }

    #[test]
    fn verification_becomes_stale_when_diff_changes() {
        let target = VerifyTarget::from_diff(&sample_diff());
        let mut state = PrePushState::new();
        let mut verified = verification(VerificationStatus::Passed);
        verified.target = target;
        let mut snap = snapshot(sample_diff(), RiskReport::default(), Some(verified));
        snap.sync = None;
        state.apply_snapshot(&snap);
        assert_eq!(state.verify_status(), "Verify: passed (1/1)");

        // A later snapshot with a changed diff but the same verification store marks it stale.
        snap.outgoing_diff.files[0].hunks[0].header = Some("@@ -1 +1,2 @@".to_owned());
        state.apply_snapshot(&snap);
        assert_eq!(state.verify_status(), "Verify: stale");
        assert!(
            state
                .push_decision()
                .reasons
                .iter()
                .any(|r| r.contains("stale"))
        );
    }

    #[test]
    fn suppression_records_a_reason_and_updates_status() {
        let mut state = PrePushState::new();
        let mut report = RiskReport::default();
        report.flags.push(RiskFlag {
            id: "risk.skipped_test:src/lib.rs:0:2:0".into(),
            rule: "risk.skipped_test".into(),
            kind: FlagKind::SkippedTest,
            severity: Severity::Warning,
            message: "Skipped test".into(),
            detail: None,
            anchors: vec![Anchor::new("src/lib.rs", None, Some(10))],
            suppression: None,
        });
        state.apply_snapshot(&snapshot(sample_diff(), report, None));
        assert_eq!(state.suppressed_count(), 0);
        assert_eq!(
            state.suppress_first_flag("intentional skip"),
            Some("Skipped test".into())
        );
        assert_eq!(state.suppressed_count(), 1);
        assert!(state.active_flags().is_empty());
        assert!(
            state
                .suppression_summary()
                .is_some_and(|text| text.contains("intentional skip"))
        );
    }

    #[test]
    fn drawer_toggle_is_session_scoped() {
        let mut state = State::new(0);
        state.pre_push.drawer_open = true;
        close_drawer(&mut state);
        assert!(!state.pre_push.drawer_open);
        let mut tx = Tx::default();
        toggle_drawer(&mut state, &mut tx);
        assert!(state.pre_push.drawer_open);
        toggle_drawer(&mut state, &mut tx);
        assert!(!state.pre_push.drawer_open);
    }
}
