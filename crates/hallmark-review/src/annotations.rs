//! Structured agent findings, provenance and intent grouping for M6 review integration.
//!
//! Agents are another reviewer: they submit structured findings (severity, line/range
//! anchor, message, optional suggested patch, source agent and verification status) that
//! Hallmark renders as inline annotations on the shared diff view. Provenance (prompt,
//! plan, commands run, optional token/cost usage) is optional read-only metadata beside
//! the diff, never a chat console. Changes can be grouped by intent as well as by file.
//!
//! Findings are dismissible and persisted per diff; applying a suggested change is a
//! host-side decision that goes through the Changes view with explicit user confirmation.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use hallmark_core::Diff;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::risk::Severity;
use crate::verify::{Verification, VerificationStatus};

/// Errors from recording, persisting or applying review annotations.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum AnnotationError {
    #[error("finding {0} not found")]
    UnknownFinding(String),
    #[error("finding {0} is not open")]
    FindingNotOpen(String),
    #[error("invalid finding: {0}")]
    InvalidFinding(String),
    #[error("could not read annotation store: {0}")]
    Io(String),
    #[error("could not encode annotation store: {0}")]
    Json(String),
}

pub type Result<T> = std::result::Result<T, AnnotationError>;

/// Severity of an agent finding, sharing the review model's severity scale.
pub type FindingSeverity = Severity;

/// Which side of a diff a finding location refers to.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum DiffSide {
    Old,
    #[default]
    New,
}

impl DiffSide {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Old => "old",
            Self::New => "new",
        }
    }
}

/// Stable location of a finding on a line or line range of a diff.
///
/// A single-line finding sets `new_line` (or `old_line` for a deletion) and leaves the
/// matching `end_*` field `None`. A range sets both start and end. File-level findings
/// leave both line numbers `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FindingLocation {
    pub path: String,
    pub side: DiffSide,
    pub old_line: Option<u64>,
    pub new_line: Option<u64>,
    pub end_old_line: Option<u64>,
    pub end_new_line: Option<u64>,
    pub hunk_index: usize,
}

impl FindingLocation {
    #[must_use]
    pub fn new(path: impl Into<String>, side: DiffSide, line: u64) -> Self {
        Self {
            path: path.into(),
            side,
            old_line: (side == DiffSide::Old).then_some(line),
            new_line: (side == DiffSide::New).then_some(line),
            end_old_line: None,
            end_new_line: None,
            hunk_index: 0,
        }
    }

    #[must_use]
    pub fn file(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            ..Self::default()
        }
    }

    /// A line range on one side of the diff.
    #[must_use]
    pub fn range(path: impl Into<String>, side: DiffSide, start: u64, end: u64) -> Self {
        let (start, end) = (start.min(end), start.max(end));
        Self {
            path: path.into(),
            side,
            old_line: (side == DiffSide::Old).then_some(start),
            new_line: (side == DiffSide::New).then_some(start),
            end_old_line: (side == DiffSide::Old).then_some(end),
            end_new_line: (side == DiffSide::New).then_some(end),
            hunk_index: 0,
        }
    }

    #[must_use]
    pub fn is_range(&self) -> bool {
        self.end_old_line.is_some() || self.end_new_line.is_some()
    }

    #[must_use]
    pub fn is_file_level(&self) -> bool {
        self.old_line.is_none() && self.new_line.is_none()
    }

    /// Stable string key for persistence and annotation matching.
    #[must_use]
    pub fn key(&self) -> String {
        format!(
            "{}:{}:{}:{}:{}:{}",
            self.path,
            self.side.as_str(),
            self.old_line.unwrap_or(0),
            self.new_line.unwrap_or(0),
            self.end_old_line.unwrap_or(0),
            self.end_new_line.unwrap_or(0)
        )
    }

    pub fn validate(&self) -> Result<()> {
        if self.path.trim().is_empty() || self.path.contains('\0') {
            return Err(AnnotationError::InvalidFinding(
                "finding location requires a non-empty path".to_owned(),
            ));
        }
        if self.is_range() {
            let start = self.start_line();
            let end = self.end_line();
            if start.is_none() || end.is_none_or(|e| e < start.unwrap_or(0)) {
                return Err(AnnotationError::InvalidFinding(
                    "finding range has invalid start/end lines".to_owned(),
                ));
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn start_line(&self) -> Option<u64> {
        match self.side {
            DiffSide::Old => self.old_line,
            DiffSide::New => self.new_line,
        }
    }

    #[must_use]
    pub fn end_line(&self) -> Option<u64> {
        match self.side {
            DiffSide::Old => self.end_old_line,
            DiffSide::New => self.end_new_line,
        }
    }
}

/// A suggested replacement for the lines covered by a [`FindingLocation`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SuggestedPatch {
    /// Repo-relative path the replacement applies to.
    pub path: String,
    /// Replacement text (without a required trailing newline).
    pub replacement: String,
    /// Optional unified diff for display in the review UI.
    pub diff: Option<String>,
}

impl SuggestedPatch {
    #[must_use]
    pub fn new(path: impl Into<String>, replacement: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            replacement: replacement.into(),
            diff: None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.path.trim().is_empty() || self.path.contains('\0') {
            return Err(AnnotationError::InvalidFinding(
                "suggested patch requires a non-empty path".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Real verification outcome attached to a finding by Hallmark's own [`crate::verify::VerifyRunner`].
///
/// Agent summaries are never trusted: `exit_code` and `output` come from the process Hallmark
/// executed itself, and `stale` is true when the diff changed after the run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FindingVerification {
    pub status: VerificationStatus,
    pub exit_code: Option<i32>,
    pub output: String,
    pub verification_id: String,
    pub stale: bool,
}

impl Default for FindingVerification {
    fn default() -> Self {
        Self {
            status: VerificationStatus::default(),
            exit_code: None,
            output: String::new(),
            verification_id: String::new(),
            stale: true,
        }
    }
}

impl FindingVerification {
    /// Build a verification summary from an actual [`Verification`] result.
    #[must_use]
    pub fn from_verification(verification: &Verification) -> Self {
        let exit_code = verification.results.first().and_then(|r| r.exit_code);
        Self {
            status: verification.status,
            exit_code,
            output: verification.combined_output(),
            verification_id: verification.id.clone(),
            stale: verification.stale,
        }
    }

    /// Short status line suitable for display next to a finding.
    #[must_use]
    pub fn status_label(&self) -> String {
        let label = match self.status {
            VerificationStatus::Passed => "passed",
            VerificationStatus::Failed => "failed",
            VerificationStatus::Cancelled => "cancelled",
            VerificationStatus::Error => "error",
        };
        let exit = self
            .exit_code
            .map_or_else(|| "no exit code".to_owned(), |code| format!("exit {code}"));
        if self.stale {
            format!("verify {label} ({exit}, stale)")
        } else {
            format!("verify {label} ({exit})")
        }
    }
}

/// Lifecycle state of a finding.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum FindingStatus {
    #[default]
    Open,
    Dismissed,
    Applied,
}

impl FindingStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Dismissed => "dismissed",
            Self::Applied => "applied",
        }
    }
}

/// One structured review finding submitted by an agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub id: String,
    pub source_agent: String,
    pub severity: FindingSeverity,
    pub location: FindingLocation,
    pub message: String,
    #[serde(default)]
    pub suggestion: Option<SuggestedPatch>,
    /// Digest of the diff this finding belongs to, for per-diff persistence.
    pub diff_key: String,
    #[serde(default)]
    pub intent_id: Option<String>,
    #[serde(default)]
    pub provenance: Option<Provenance>,
    /// Real verification executed by Hallmark, never an agent-supplied pass claim.
    #[serde(default)]
    pub verification: Option<FindingVerification>,
    #[serde(default)]
    pub status: FindingStatus,
    #[serde(default)]
    pub dismissal_reason: Option<String>,
    #[serde(default)]
    pub created_at: Option<i64>,
}

impl Finding {
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        source_agent: impl Into<String>,
        severity: FindingSeverity,
        location: FindingLocation,
        message: impl Into<String>,
        diff_key: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            source_agent: source_agent.into(),
            severity,
            location,
            message: message.into(),
            suggestion: None,
            diff_key: diff_key.into(),
            intent_id: None,
            provenance: None,
            verification: None,
            status: FindingStatus::Open,
            dismissal_reason: None,
            created_at: None,
        }
    }

    #[must_use]
    pub fn with_suggestion(mut self, patch: SuggestedPatch) -> Self {
        self.suggestion = Some(patch);
        self
    }

    #[must_use]
    pub fn with_provenance(mut self, provenance: Provenance) -> Self {
        self.provenance = Some(provenance);
        self
    }

    #[must_use]
    pub fn with_intent(mut self, intent_id: impl Into<String>) -> Self {
        self.intent_id = Some(intent_id.into());
        self
    }

    #[must_use]
    pub fn with_verification(mut self, verification: FindingVerification) -> Self {
        self.verification = Some(verification);
        self
    }

    pub fn validate(&self) -> Result<()> {
        if self.id.trim().is_empty() {
            return Err(AnnotationError::InvalidFinding(
                "finding requires an id".to_owned(),
            ));
        }
        if self.source_agent.trim().is_empty() {
            return Err(AnnotationError::InvalidFinding(
                "finding requires a source agent".to_owned(),
            ));
        }
        if self.message.trim().is_empty() {
            return Err(AnnotationError::InvalidFinding(
                "finding requires a message".to_owned(),
            ));
        }
        self.location.validate()?;
        if let Some(patch) = &self.suggestion {
            patch.validate()?;
            if patch.path != self.location.path {
                return Err(AnnotationError::InvalidFinding(
                    "suggested patch path does not match finding location".to_owned(),
                ));
            }
        }
        Ok(())
    }

    pub fn dismiss(&mut self, reason: impl Into<String>) {
        self.status = FindingStatus::Dismissed;
        self.dismissal_reason = Some(reason.into());
    }

    pub fn reopen(&mut self) {
        self.status = FindingStatus::Open;
        self.dismissal_reason = None;
    }

    pub fn mark_applied(&mut self) {
        self.status = FindingStatus::Applied;
        self.dismissal_reason = None;
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        self.status == FindingStatus::Open
    }

    /// Label rendered as an inline annotation on the diff line.
    #[must_use]
    pub fn annotation_label(&self) -> String {
        let mut label = format!(
            "[{}] {}: {}",
            severity_label(self.severity),
            self.source_agent,
            self.message
        );
        if let Some(verification) = &self.verification {
            label.push_str(" · ");
            label.push_str(&verification.status_label());
        }
        label
    }
}

#[must_use]
pub fn severity_label(severity: FindingSeverity) -> &'static str {
    match severity {
        Severity::Info => "INFO",
        Severity::Warning => "WARN",
        Severity::High => "HIGH",
    }
}

/// One command an agent claims to have run, recorded as read-only provenance metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExecutedCommand {
    pub program: String,
    pub args: Vec<String>,
    pub exit_code: Option<i32>,
    pub summary: Option<String>,
}

impl ExecutedCommand {
    #[must_use]
    pub fn display(&self) -> String {
        let mut parts = vec![self.program.clone()];
        parts.extend(self.args.iter().cloned());
        let command = parts.join(" ");
        match self.exit_code {
            Some(code) => format!("$ {command} (exit {code})"),
            None => format!("$ {command}"),
        }
    }
}

/// Optional token and cost accounting for an agent task.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TaskUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
}

impl TaskUsage {
    #[must_use]
    pub fn total_tokens(&self) -> Option<u64> {
        match (self.input_tokens, self.output_tokens) {
            (Some(input), Some(output)) => Some(input.saturating_add(output)),
            (Some(input), None) => Some(input),
            (None, Some(output)) => Some(output),
            (None, None) => None,
        }
    }

    #[must_use]
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(tokens) = self.total_tokens() {
            parts.push(format!("{tokens} tokens"));
        }
        if let Some(cost) = self.cost_usd {
            parts.push(format!("${cost:.4}"));
        }
        parts.join(" · ")
    }
}

/// Optional, read-only provenance for an agent task.
///
/// Every field is optional: Hallmark renders whatever metadata was supplied beside the
/// diff without offering a prompt or chat input.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Provenance {
    pub agent: String,
    pub task_id: Option<String>,
    pub prompt: Option<String>,
    pub plan: Vec<String>,
    pub commands: Vec<ExecutedCommand>,
    pub usage: Option<TaskUsage>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

impl Provenance {
    #[must_use]
    pub fn minimal(agent: impl Into<String>) -> Self {
        Self {
            agent: agent.into(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.task_id.is_none()
            && self.prompt.is_none()
            && self.plan.is_empty()
            && self.commands.is_empty()
            && self.usage.is_none()
            && self.worktree.is_none()
            && self.branch.is_none()
    }

    #[must_use]
    pub fn usage_summary(&self) -> Option<String> {
        self.usage
            .as_ref()
            .map(TaskUsage::summary)
            .filter(|s| !s.is_empty())
    }
}

/// A structured intent record grouping related paths under one agent goal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentRecord {
    pub id: String,
    pub title: String,
    pub agent: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub paths: BTreeSet<String>,
    #[serde(default)]
    pub provenance: Option<Provenance>,
    /// Risk flag messages attached to this intent group.
    #[serde(default)]
    pub risk_flags: Vec<String>,
    /// Verification status attached to this intent group.
    #[serde(default)]
    pub verification: Option<FindingVerification>,
}

impl IntentRecord {
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        agent: impl Into<String>,
        paths: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            agent: agent.into(),
            summary: None,
            paths: paths.into_iter().map(Into::into).collect(),
            provenance: None,
            risk_flags: Vec::new(),
            verification: None,
        }
    }

    #[must_use]
    pub fn with_summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = Some(summary.into());
        self
    }

    #[must_use]
    pub fn with_provenance(mut self, provenance: Provenance) -> Self {
        self.provenance = Some(provenance);
        self
    }

    #[must_use]
    pub fn with_verification(mut self, verification: FindingVerification) -> Self {
        self.verification = Some(verification);
        self
    }

    #[must_use]
    pub fn verification_status(&self) -> Option<VerificationStatus> {
        self.verification.as_ref().map(|v| v.status)
    }
}

/// How the diff is grouped in the review view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupBy {
    /// Traditional file-by-file grouping.
    ByFile,
    /// Group paths by structured [`IntentRecord`]s.
    #[default]
    ByIntent,
}

impl GroupBy {
    #[must_use]
    pub fn toggle(self) -> Self {
        match self {
            Self::ByFile => Self::ByIntent,
            Self::ByIntent => Self::ByFile,
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::ByFile => "By file",
            Self::ByIntent => "By intent",
        }
    }
}

/// One rendered group in the review view, with its risk and verification summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeGroup {
    pub key: String,
    pub title: String,
    pub agent: Option<String>,
    pub paths: Vec<String>,
    pub risk_flags: Vec<String>,
    pub verification: Option<FindingVerification>,
    pub open_findings: usize,
}

/// Group the files in `diff` either by file or by structured intent records.
///
/// Paths without a matching intent are collected into an `"Unassigned"` group so no
/// part of the diff disappears from the view.
#[must_use]
pub fn group_changes(
    diff: &Diff,
    intents: &[IntentRecord],
    by: GroupBy,
    findings: &[Finding],
) -> Vec<ChangeGroup> {
    let paths: BTreeSet<String> = diff.files.iter().map(|file| file.path.clone()).collect();
    let mut groups = Vec::new();
    match by {
        GroupBy::ByFile => {
            for path in paths {
                groups.push(ChangeGroup {
                    key: path.clone(),
                    title: path.clone(),
                    agent: intents
                        .iter()
                        .find(|intent| intent.paths.contains(&path))
                        .map(|intent| intent.agent.clone()),
                    paths: vec![path.clone()],
                    risk_flags: Vec::new(),
                    verification: None,
                    open_findings: findings
                        .iter()
                        .filter(|f| f.is_open() && f.location.path == path)
                        .count(),
                });
            }
        }
        GroupBy::ByIntent => {
            let mut assigned = BTreeSet::new();
            for intent in intents {
                // First intent claiming a path wins so groups remain a partition of the diff.
                let matched: Vec<String> = intent
                    .paths
                    .iter()
                    .filter(|path| paths.contains(*path) && !assigned.contains(*path))
                    .cloned()
                    .collect();
                if matched.is_empty() {
                    continue;
                }
                for path in &matched {
                    assigned.insert(path.clone());
                }
                let open_findings = findings
                    .iter()
                    .filter(|f| {
                        f.is_open() && f.intent_id.as_deref() == Some(intent.id.as_str())
                            || f.is_open() && matched.contains(&f.location.path)
                    })
                    .count();
                groups.push(ChangeGroup {
                    key: intent.id.clone(),
                    title: intent.title.clone(),
                    agent: Some(intent.agent.clone()),
                    paths: matched,
                    risk_flags: intent.risk_flags.clone(),
                    verification: intent.verification.clone(),
                    open_findings,
                });
            }
            let remaining: Vec<String> = paths.difference(&assigned).cloned().collect();
            if !remaining.is_empty() {
                let open_findings = findings
                    .iter()
                    .filter(|f| f.is_open() && remaining.contains(&f.location.path))
                    .count();
                groups.push(ChangeGroup {
                    key: "unassigned".to_owned(),
                    title: "Unassigned".to_owned(),
                    agent: None,
                    paths: remaining,
                    risk_flags: Vec::new(),
                    verification: None,
                    open_findings,
                });
            }
        }
    }
    groups
}

/// Durable, per-diff store of agent findings.
///
/// Findings are keyed by a stable diff digest so dismissals and applied suggestions
/// persist with the exact diff they belong to and do not leak into a later diff.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FindingStore {
    pub findings: Vec<Finding>,
}

impl FindingStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record or replace a finding by id, validating its schema.
    pub fn record(&mut self, finding: Finding) -> Result<()> {
        finding.validate()?;
        if let Some(existing) = self.findings.iter_mut().find(|f| f.id == finding.id) {
            *existing = finding;
        } else {
            self.findings.push(finding);
        }
        Ok(())
    }

    /// Attach Hallmark's independently-run verification to all findings for `diff_key`.
    pub fn attach_verification(&mut self, diff_key: &str, verification: &FindingVerification) {
        for finding in &mut self.findings {
            if finding.diff_key == diff_key {
                finding.verification = Some(verification.clone());
            }
        }
    }

    /// Findings for a diff, optionally including dismissed/applied ones.
    #[must_use]
    pub fn for_diff(&self, diff_key: &str) -> Vec<&Finding> {
        self.findings
            .iter()
            .filter(|f| f.diff_key == diff_key)
            .collect()
    }

    #[must_use]
    pub fn open_for_diff(&self, diff_key: &str) -> Vec<&Finding> {
        self.findings
            .iter()
            .filter(|f| f.diff_key == diff_key && f.is_open())
            .collect()
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Finding> {
        self.findings.iter().find(|f| f.id == id)
    }

    pub fn dismiss(&mut self, id: &str, reason: impl Into<String>) -> Result<()> {
        let finding = self
            .findings
            .iter_mut()
            .find(|f| f.id == id)
            .ok_or_else(|| AnnotationError::UnknownFinding(id.to_owned()))?;
        if !finding.is_open() {
            return Err(AnnotationError::FindingNotOpen(id.to_owned()));
        }
        finding.dismiss(reason);
        Ok(())
    }

    pub fn reopen(&mut self, id: &str) -> Result<()> {
        let finding = self
            .findings
            .iter_mut()
            .find(|f| f.id == id)
            .ok_or_else(|| AnnotationError::UnknownFinding(id.to_owned()))?;
        finding.reopen();
        Ok(())
    }

    pub fn mark_applied(&mut self, id: &str) -> Result<()> {
        let finding = self
            .findings
            .iter_mut()
            .find(|f| f.id == id)
            .ok_or_else(|| AnnotationError::UnknownFinding(id.to_owned()))?;
        if !finding.is_open() {
            return Err(AnnotationError::FindingNotOpen(id.to_owned()));
        }
        finding.mark_applied();
        Ok(())
    }

    /// Remove dismissed findings that no longer apply to any stored diff.
    pub fn retain_diffs(&mut self, active_keys: &BTreeSet<String>) {
        self.findings
            .retain(|f| active_keys.contains(&f.diff_key) || f.is_open());
    }

    /// Persist the store as JSON beside the diff metadata.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text =
            serde_json::to_string_pretty(self).map_err(|e| AnnotationError::Json(e.to_string()))?;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| AnnotationError::Io(e.to_string()))?;
        std::fs::write(path, text).map_err(|e| AnnotationError::Io(e.to_string()))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| AnnotationError::Io(e.to_string()))?;
        serde_json::from_str(&text).map_err(|e| AnnotationError::Json(e.to_string()))
    }
}

/// Complete optional agent review metadata loaded from `.hallmark/agent-review.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentReviewMetadata {
    pub findings: FindingStore,
    pub provenance: Vec<Provenance>,
    pub intents: Vec<IntentRecord>,
}

impl AgentReviewMetadata {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| AnnotationError::Io(e.to_string()))?;
        serde_json::from_str(&text).map_err(|e| AnnotationError::Json(e.to_string()))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let text =
            serde_json::to_string_pretty(self).map_err(|e| AnnotationError::Json(e.to_string()))?;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| AnnotationError::Io(e.to_string()))?;
        std::fs::write(path, text).map_err(|e| AnnotationError::Io(e.to_string()))
    }

    /// Intent group for a path, if an agent supplied one.
    #[must_use]
    pub fn intent_for(&self, path: &str) -> Option<&IntentRecord> {
        self.intents
            .iter()
            .find(|intent| intent.paths.contains(path))
    }

    /// Provenance for an intent, falling back to a single supplied task's provenance.
    #[must_use]
    pub fn provenance_for<'a>(&'a self, intent: &'a IntentRecord) -> Option<&'a Provenance> {
        intent
            .provenance
            .as_ref()
            .or_else(|| self.provenance.iter().find(|p| p.agent == intent.agent))
            .or_else(|| self.provenance.first())
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} [{}] {}: {}",
            self.location.key(),
            severity_label(self.severity),
            self.source_agent,
            self.status.as_str(),
            self.message
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::risk::Anchor;
    use crate::verify::{CommandOutcome, CommandResult, VerifyTarget};
    use hallmark_core::{FileDiff, Hunk, LineKind};

    fn diff() -> Diff {
        Diff {
            files: vec![FileDiff {
                path: "src/lib.rs".to_owned(),
                status: hallmark_core::FileStatus::Modified,
                old_mode: None,
                new_mode: None,
                rename: None,
                binary: None,
                hunks: vec![Hunk::from_parts(
                    1,
                    1,
                    None,
                    &[
                        (LineKind::Removed, "old"),
                        (LineKind::Added, "new"),
                        (LineKind::Added, "new2"),
                    ],
                )],
                mode_change_only: false,
            }],
            truncated: false,
        }
    }

    fn verification(exit_code: i32, stdout: &str) -> Verification {
        Verification {
            id: "verify-0".to_owned(),
            target: VerifyTarget::from_diff(&diff()),
            root: "repo".to_owned(),
            results: vec![CommandResult {
                command_name: "cargo test".to_owned(),
                program: "cargo".to_owned(),
                args: vec!["test".to_owned()],
                exit_code: Some(exit_code),
                stdout: stdout.to_owned(),
                stderr: String::new(),
                outcome: if exit_code == 0 {
                    CommandOutcome::Passed
                } else {
                    CommandOutcome::Failed
                },
                started_at: 0,
                finished_at: 1,
            }],
            status: if exit_code == 0 {
                VerificationStatus::Passed
            } else {
                VerificationStatus::Failed
            },
            started_at: 0,
            finished_at: 1,
            stale: false,
        }
    }

    #[test]
    fn finding_schema_roundtrips_with_severity_anchor_suggestion_and_verification() {
        let location = FindingLocation::range("src/lib.rs", DiffSide::New, 1, 2);
        assert!(location.is_range());
        assert_eq!(location.key(), "src/lib.rs:new:0:1:0:2");
        let real = verification(101, "test failed\n");
        let finding = Finding::new(
            "f-1",
            "codex",
            Severity::High,
            location,
            "handle error",
            "digest-a",
        )
        .with_suggestion(SuggestedPatch::new("src/lib.rs", "result?\n"))
        .with_verification(FindingVerification::from_verification(&real))
        .with_provenance(Provenance {
            agent: "codex".to_owned(),
            prompt: Some("fix lint".to_owned()),
            ..Provenance::default()
        })
        .with_intent("intent-1");
        finding.validate().unwrap();
        let json = serde_json::to_string(&finding).unwrap();
        let decoded: Finding = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, finding);
        assert_eq!(decoded.verification.as_ref().unwrap().exit_code, Some(101));
        assert!(decoded.annotation_label().contains("[HIGH] codex"));
        assert!(
            decoded
                .annotation_label()
                .contains("verify failed (exit 101)")
        );
    }

    #[test]
    fn location_validation_rejects_bad_ranges_and_mismatched_patches() {
        let mut loc = FindingLocation::range("a.rs", DiffSide::Old, 5, 2);
        assert!(loc.validate().is_err());
        loc = FindingLocation::file("a.rs");
        assert!(loc.is_file_level());
        loc.validate().unwrap();
        let finding = Finding::new(
            "f",
            "agent",
            Severity::Info,
            FindingLocation::new("a.rs", DiffSide::New, 3),
            "msg",
            "d",
        )
        .with_suggestion(SuggestedPatch::new("b.rs", "x"));
        assert!(finding.validate().is_err());
    }

    #[test]
    fn findings_are_dismissible_reopenable_and_persistent_per_diff() {
        let path = std::env::temp_dir().join(format!(
            "hallmark-annotations-{}-{}.json",
            std::process::id(),
            crate::verify::diff_digest(&diff())
        ));
        let _ = std::fs::remove_file(&path);
        let mut store = FindingStore::new();
        store
            .record(Finding::new(
                "f-1",
                "agent",
                Severity::Warning,
                FindingLocation::new("src/lib.rs", DiffSide::New, 1),
                "first",
                "diff-a",
            ))
            .unwrap();
        store
            .record(Finding::new(
                "f-2",
                "agent",
                Severity::Info,
                FindingLocation::new("src/lib.rs", DiffSide::New, 2),
                "second",
                "diff-b",
            ))
            .unwrap();
        store.dismiss("f-1", "false positive").unwrap();
        assert_eq!(store.open_for_diff("diff-a").len(), 0);
        assert_eq!(store.for_diff("diff-a").len(), 1);
        assert_eq!(store.open_for_diff("diff-b").len(), 1);
        assert!(store.dismiss("f-1", "again").is_err());
        assert!(store.dismiss("unknown", "x").is_err());

        store.save(&path).unwrap();
        let loaded = FindingStore::load(&path).unwrap();
        assert_eq!(loaded, store);
        assert_eq!(
            loaded.for_diff("diff-a")[0].dismissal_reason.as_deref(),
            Some("false positive")
        );
        let mut loaded = loaded;
        loaded.reopen("f-1").unwrap();
        assert_eq!(loaded.open_for_diff("diff-a").len(), 1);
        loaded.mark_applied("f-1").unwrap();
        assert_eq!(loaded.for_diff("diff-a")[0].status, FindingStatus::Applied);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn intent_grouping_preserves_all_paths_and_attaches_risk_and_verification() {
        let diff = diff();
        let real = verification(0, "ok\n");
        let intent = IntentRecord::new("i-1", "fix parser", "agent", ["src/lib.rs"])
            .with_verification(FindingVerification::from_verification(&real));
        let metadata = AgentReviewMetadata {
            intents: vec![intent],
            ..AgentReviewMetadata::default()
        };
        let findings = vec![
            Finding::new(
                "f-1",
                "agent",
                Severity::Info,
                FindingLocation::new("src/lib.rs", DiffSide::New, 1),
                "note",
                "d",
            )
            .with_intent("i-1"),
        ];
        let groups = group_changes(&diff, &metadata.intents, GroupBy::ByIntent, &findings);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].title, "fix parser");
        assert_eq!(groups[0].paths, vec!["src/lib.rs"]);
        assert_eq!(groups[0].verification.as_ref().unwrap().exit_code, Some(0));
        assert_eq!(groups[0].open_findings, 1);
        assert_eq!(metadata.intent_for("src/lib.rs").unwrap().id, "i-1");
        assert!(metadata.provenance_for(&metadata.intents[0]).is_none());

        let by_file = group_changes(&diff, &metadata.intents, GroupBy::ByFile, &findings);
        assert_eq!(by_file.len(), 1);
        assert_eq!(by_file[0].key, "src/lib.rs");
        assert_eq!(by_file[0].agent.as_deref(), Some("agent"));
    }

    #[test]
    fn unassigned_paths_are_not_lost_when_grouping_by_intent() {
        let mut diff = diff();
        diff.files.push(FileDiff {
            path: "README.md".to_owned(),
            status: hallmark_core::FileStatus::Added,
            old_mode: None,
            new_mode: None,
            rename: None,
            binary: None,
            hunks: vec![Hunk::from_parts(0, 1, None, &[(LineKind::Added, "hi")])],
            mode_change_only: false,
        });
        let intents = vec![IntentRecord::new("i-1", "fix parser", "a", ["src/lib.rs"])];
        let groups = group_changes(&diff, &intents, GroupBy::ByIntent, &[]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[1].key, "unassigned");
        assert_eq!(groups[1].paths, vec!["README.md"]);
    }

    #[test]
    fn risk_anchors_and_executed_commands_render_as_read_only_metadata() {
        let anchor = Anchor::new("src/lib.rs", None, Some(4));
        assert_eq!(anchor.path, "src/lib.rs");
        let command = ExecutedCommand {
            program: "cargo".to_owned(),
            args: vec!["test".to_owned()],
            exit_code: Some(1),
            summary: None,
        };
        assert_eq!(command.display(), "$ cargo test (exit 1)");
        let usage = TaskUsage {
            input_tokens: Some(100),
            output_tokens: Some(25),
            cost_usd: Some(0.0123),
        };
        assert_eq!(usage.total_tokens(), Some(125));
        assert!(usage.summary().contains("$0.0123"));
        let provenance = Provenance {
            agent: "agent".to_owned(),
            prompt: Some("fix tests".to_owned()),
            plan: vec!["inspect".to_owned()],
            commands: vec![command],
            usage: Some(usage),
            ..Provenance::default()
        };
        assert!(!provenance.is_empty());
        assert!(provenance.usage_summary().unwrap().contains("125 tokens"));
    }
}
