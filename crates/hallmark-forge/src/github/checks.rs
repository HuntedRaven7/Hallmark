//! CI status next to the diff (#48) and streaming CI logs viewer (#49).
//!
//! [`ChecksClient`] extends [`GitHubProvider`] using the shared [`ForgeHttpClient`] and
//! credential store. It normalizes GitHub check runs, legacy commit statuses, branch
//! protection required contexts and check-run annotations into [`ChecksReport`], whose
//! [`DiffAnnotationLink`] entries connect failing checks to exact files and lines in a PR
//! diff. [`CiLogView`] renders job logs with ANSI colours, collapsible steps, search and
//! viewport slicing; every byte is redacted before it becomes a domain value.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use hallmark_core::{
    CheckRun, CheckStatus, CoreError, Diff, ForgeProvider, PullRequest, Remote, Result,
};
use serde::{Deserialize, Serialize};

use crate::accounts::AccountId;
use crate::credentials::{ForgeCredentials, SecretToken};
use crate::http::{CacheMode, ForgeHttpClient, HttpResponse};

use super::provider::{GitHubConfig, GitHubProvider};
use super::rest::{CheckRunsWire, CombinedStatusWire, parse_check_runs};
use super::{authenticated_request, map_http_error, parse_repo};

/// GitHub `GET /repos/.../check-runs/{id}/annotations` entry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnnotationWire {
    pub path: String,
    #[serde(default)]
    pub start_line: Option<u64>,
    #[serde(default)]
    pub end_line: Option<u64>,
    #[serde(default)]
    pub annotation_level: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub raw_details: Option<String>,
}

/// GitHub `GET /repos/.../branches/{branch}/protection/required_status_checks`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequiredChecksWire {
    #[serde(default)]
    pub strict: Option<bool>,
    #[serde(default)]
    pub contexts: Vec<String>,
}

/// Severity of a check-run annotation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationLevel {
    Failure,
    Warning,
    #[default]
    Notice,
}

/// Normalized annotation linking a check to a file and line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckAnnotation {
    pub check_id: String,
    pub path: String,
    pub start_line: u64,
    pub end_line: u64,
    pub level: AnnotationLevel,
    pub message: String,
    pub title: Option<String>,
}

impl CheckAnnotation {
    /// First line of the annotated range (1-based).
    #[must_use]
    pub fn line(&self) -> u64 {
        self.start_line
    }

    /// Whether this annotation represents a failure.
    #[must_use]
    pub fn is_failure(&self) -> bool {
        self.level == AnnotationLevel::Failure
    }
}

/// Whether a check is required by branch protection or optional.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckRequirement {
    Required,
    Optional,
}

/// Required status contexts for a base branch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequiredChecks {
    /// False when branch protection could not be read (no contexts are claimed required).
    pub available: bool,
    /// Whether the branch must be up to date before merging.
    pub strict: bool,
    /// Required context names, case-insensitive.
    pub contexts: BTreeSet<String>,
}

impl RequiredChecks {
    /// Construct from a GitHub branch-protection response.
    #[must_use]
    pub fn from_wire(wire: &RequiredChecksWire) -> Self {
        Self {
            available: true,
            strict: wire.strict.unwrap_or(false),
            contexts: wire
                .contexts
                .iter()
                .map(|c| c.trim().to_ascii_lowercase())
                .filter(|c| !c.is_empty())
                .collect(),
        }
    }

    /// Whether `name` matches a required context (exact or `name (app)` suffix).
    #[must_use]
    pub fn is_required(&self, name: &str) -> bool {
        if !self.available || self.contexts.is_empty() {
            return false;
        }
        let lower = name.trim().to_ascii_lowercase();
        self.contexts.contains(&lower)
            || name
                .rsplit_once(" (")
                .is_some_and(|(base, _)| self.contexts.contains(&base.trim().to_ascii_lowercase()))
    }
}

/// One check rendered next to the PR diff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSummary {
    pub check: CheckRun,
    pub requirement: CheckRequirement,
    /// Elapsed seconds between `started_at` and `completed_at`, when both are known.
    pub duration_secs: Option<i64>,
    /// Annotations reported for this check.
    pub annotations: Vec<CheckAnnotation>,
    /// Whether the check failed or timed out.
    pub failing: bool,
}

impl CheckSummary {
    /// URL to the check's run page, if the forge supplied one.
    #[must_use]
    pub fn url(&self) -> Option<&str> {
        self.check.url.as_deref()
    }

    /// Human-readable state of this check.
    #[must_use]
    pub fn state(&self) -> CheckStatus {
        self.check.status
    }
}

/// Complete CI status report for a PR head, ready for the diff sidebar.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksReport {
    pub checks: Vec<CheckSummary>,
    /// All annotations attached to the checks, ordered by path then line.
    pub annotations: Vec<CheckAnnotation>,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub running: usize,
    pub pending: usize,
    pub required: usize,
    pub optional: usize,
    /// True when every required check reached a non-blocking terminal state.
    pub required_passed: bool,
}

impl ChecksReport {
    /// Failing checks in this report.
    #[must_use]
    pub fn failing_checks(&self) -> Vec<&CheckSummary> {
        self.checks.iter().filter(|c| c.failing).collect()
    }

    /// Annotations from failing checks, grouped by repo-relative path.
    #[must_use]
    pub fn failing_annotations_by_path(&self) -> BTreeMap<String, Vec<CheckAnnotation>> {
        failing_annotations_by_path(self)
    }

    /// Links from failing checks to files and lines in `diff`.
    #[must_use]
    pub fn diff_links(&self, diff: &Diff) -> Vec<DiffAnnotationLink> {
        annotations_for_diff(self, diff)
    }
}

/// One link from a failing check to a file/line in the reviewed diff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffAnnotationLink {
    pub path: String,
    pub line: u64,
    pub check_id: String,
    pub check_name: String,
    /// Check URL for the "view job" link.
    pub url: Option<String>,
    pub level: AnnotationLevel,
    pub message: String,
}

/// Elapsed seconds of a check, or `None` if timestamps are missing or inconsistent.
#[must_use]
pub fn duration_secs(check: &CheckRun) -> Option<i64> {
    match (check.started_at, check.completed_at) {
        (Some(start), Some(end)) => (end >= start).then_some(end - start),
        _ => None,
    }
}

/// Whether a check status has failed.
#[must_use]
pub fn is_failing(status: CheckStatus) -> bool {
    matches!(status, CheckStatus::Failure | CheckStatus::TimedOut)
}

/// Whether a check status is still blocking merge readiness.
#[must_use]
pub fn is_blocking(status: CheckStatus) -> bool {
    matches!(
        status,
        CheckStatus::Pending
            | CheckStatus::Running
            | CheckStatus::Failure
            | CheckStatus::TimedOut
            | CheckStatus::Cancelled
    )
}

/// Normalize raw GitHub annotations for one check.
#[must_use]
pub fn map_annotations(raw: &[AnnotationWire], check_id: &str) -> Vec<CheckAnnotation> {
    let mut out = Vec::new();
    for item in raw {
        if item.path.trim().is_empty() {
            continue;
        }
        let start_line = item.start_line.filter(|l| *l > 0).unwrap_or(1);
        let end_line = item
            .end_line
            .filter(|l| *l >= start_line)
            .unwrap_or(start_line);
        let level = match item
            .annotation_level
            .as_deref()
            .unwrap_or("notice")
            .to_ascii_lowercase()
            .as_str()
        {
            "failure" => AnnotationLevel::Failure,
            "warning" => AnnotationLevel::Warning,
            _ => AnnotationLevel::Notice,
        };
        out.push(CheckAnnotation {
            check_id: check_id.to_owned(),
            path: item.path.clone(),
            start_line,
            end_line,
            level,
            message: item
                .message
                .clone()
                .or_else(|| item.raw_details.clone())
                .unwrap_or_default(),
            title: item.title.clone(),
        });
    }
    out.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.start_line.cmp(&b.start_line))
            .then_with(|| a.check_id.cmp(&b.check_id))
    });
    out
}

/// Build the normalized [`ChecksReport`] from checks, branch-protection policy and annotations.
#[must_use]
pub fn build_checks_report(
    checks: &[CheckRun],
    required: &RequiredChecks,
    annotations: &[CheckAnnotation],
) -> ChecksReport {
    let mut summaries = Vec::with_capacity(checks.len());
    let mut passed = 0;
    let mut failed = 0;
    let mut running = 0;
    let mut pending = 0;
    let mut required_count = 0;
    let mut optional_count = 0;

    let annotations_by_check: BTreeMap<&str, Vec<CheckAnnotation>> = {
        let mut map: BTreeMap<&str, Vec<CheckAnnotation>> = BTreeMap::new();
        for annotation in annotations {
            map.entry(annotation.check_id.as_str())
                .or_default()
                .push(annotation.clone());
        }
        map
    };

    for check in checks {
        let requirement = if required.is_required(&check.name) {
            required_count += 1;
            CheckRequirement::Required
        } else {
            optional_count += 1;
            CheckRequirement::Optional
        };
        let failing = is_failing(check.status);
        match check.status {
            CheckStatus::Success | CheckStatus::Skipped => passed += 1,
            CheckStatus::Failure | CheckStatus::TimedOut | CheckStatus::Cancelled => failed += 1,
            CheckStatus::Running => running += 1,
            CheckStatus::Pending => pending += 1,
        }
        let own_annotations = annotations_by_check
            .get(check.id.as_str())
            .cloned()
            .unwrap_or_default();
        summaries.push(CheckSummary {
            check: check.clone(),
            requirement,
            duration_secs: duration_secs(check),
            annotations: own_annotations,
            failing,
        });
    }

    let mut all_annotations = annotations.to_vec();
    all_annotations.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.start_line.cmp(&b.start_line))
            .then_with(|| a.check_id.cmp(&b.check_id))
    });
    all_annotations.dedup();

    let required_passed = summaries
        .iter()
        .filter(|s| s.requirement == CheckRequirement::Required)
        .all(|s| !is_blocking(s.check.status));

    ChecksReport {
        checks: summaries,
        annotations: all_annotations,
        total: checks.len(),
        passed,
        failed,
        running,
        pending,
        required: required_count,
        optional: optional_count,
        required_passed,
    }
}

/// Failure-level annotations grouped by file path.
#[must_use]
pub fn failing_annotations_by_path(
    report: &ChecksReport,
) -> BTreeMap<String, Vec<CheckAnnotation>> {
    let mut out: BTreeMap<String, Vec<CheckAnnotation>> = BTreeMap::new();
    let failing: BTreeSet<&str> = report
        .checks
        .iter()
        .filter(|c| c.failing)
        .map(|c| c.check.id.as_str())
        .collect();
    for annotation in &report.annotations {
        if annotation.is_failure() || failing.contains(annotation.check_id.as_str()) {
            out.entry(annotation.path.clone())
                .or_default()
                .push(annotation.clone());
        }
    }
    for list in out.values_mut() {
        list.sort_by_key(|a| a.start_line);
        list.dedup();
    }
    out
}

/// Links from failing checks to files and lines that appear in `diff`.
#[must_use]
pub fn annotations_for_diff(report: &ChecksReport, diff: &Diff) -> Vec<DiffAnnotationLink> {
    let by_path = failing_annotations_by_path(report);
    let check_names: BTreeMap<&str, &str> = report
        .checks
        .iter()
        .map(|c| (c.check.id.as_str(), c.check.name.as_str()))
        .collect();
    let check_urls: BTreeMap<&str, Option<&str>> = report
        .checks
        .iter()
        .map(|c| (c.check.id.as_str(), c.check.url.as_deref()))
        .collect();
    let mut links = Vec::new();
    for file in &diff.files {
        let Some(annotations) = by_path.get(&file.path) else {
            continue;
        };
        for annotation in annotations {
            let in_hunk = file.hunks.iter().any(|h| {
                let old_ok = annotation.start_line >= h.old_range.start
                    && annotation.start_line < h.old_range.start + h.old_range.count.max(1);
                let new_ok = annotation.start_line >= h.new_range.start
                    && annotation.start_line < h.new_range.start + h.new_range.count.max(1);
                old_ok || new_ok
            });
            if !in_hunk && !file.hunks.is_empty() {
                continue;
            }
            links.push(DiffAnnotationLink {
                path: file.path.clone(),
                line: annotation.line(),
                check_id: annotation.check_id.clone(),
                check_name: check_names
                    .get(annotation.check_id.as_str())
                    .copied()
                    .unwrap_or("check")
                    .to_owned(),
                url: check_urls
                    .get(annotation.check_id.as_str())
                    .copied()
                    .flatten()
                    .map(str::to_owned),
                level: annotation.level,
                message: annotation.message.clone(),
            });
        }
    }
    links.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.check_id.cmp(&b.check_id))
    });
    links
}

/// Extract `path:line[:column]` references from check output or log text.
#[must_use]
pub fn extract_file_lines(text: &str) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let plain = strip_ansi(raw_line);
        for token in plain
            .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '"' | '\''))
        {
            let Some((path, rest)) = token.split_once(':') else {
                continue;
            };
            let mut parts = rest.split(':');
            let Some(line) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
                continue;
            };
            if line == 0 || path.len() < 3 || !path.contains('.') {
                continue;
            }
            let path = path.trim_start_matches("./");
            if path.contains("::") || path.starts_with("http") {
                continue;
            }
            let entry = (path.to_owned(), line);
            if !out.contains(&entry) {
                out.push(entry);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// #49: CI logs viewer
// ---------------------------------------------------------------------------

/// SGR colour and text attributes for one span of log text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnsiStyle {
    /// 256-colour index (0..=255) for the foreground, when set.
    pub fg: Option<u8>,
    /// 256-colour index for the background, when set.
    pub bg: Option<u8>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
}

impl AnsiStyle {
    /// Whether any colour or attribute is active.
    #[must_use]
    pub fn is_plain(self) -> bool {
        self.fg.is_none()
            && self.bg.is_none()
            && !self.bold
            && !self.dim
            && !self.italic
            && !self.underline
    }
}

/// One contiguous span of log text sharing an [`AnsiStyle`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StyledSpan {
    pub text: String,
    pub style: AnsiStyle,
}

/// Severity marker parsed from GitHub Actions workflow commands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    #[default]
    Normal,
    Error,
    Warning,
    Notice,
    Command,
}

/// One parsed log line (all secrets already redacted).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    /// 1-based line number in the original job log.
    pub number: usize,
    pub spans: Vec<StyledSpan>,
    pub level: LogLevel,
    /// Group heading this line belongs to, when the log uses steps.
    pub step: Option<String>,
}

impl LogLine {
    /// Plain text of this line without ANSI styling or workflow-command prefixes.
    #[must_use]
    pub fn plain_text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }

    /// First foreground colour found in this line, if any.
    #[must_use]
    pub fn foreground(&self) -> Option<u8> {
        self.spans.iter().find_map(|s| s.style.fg)
    }
}

/// Collapsible step (GitHub Actions `##[group]` or synthesized job root).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogStep {
    pub id: usize,
    pub title: String,
    pub collapsed: bool,
    /// 1-based inclusive line range in the original log.
    pub line_start: usize,
    pub line_end: usize,
    pub failed: bool,
    pub line_count: usize,
}

/// A renderable row of a [`CiLogView`]: either a step header or a log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogRow<'a> {
    StepHeader(&'a LogStep),
    Line(&'a LogLine),
}

/// 0-based row offset and maximum number of rows to materialize for the visible viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogViewport {
    pub start_row: usize,
    pub visible_rows: usize,
}

impl LogViewport {
    /// Construct a viewport showing up to `visible_rows` rows from `start_row`.
    #[must_use]
    pub fn new(start_row: usize, visible_rows: usize) -> Self {
        Self {
            start_row,
            visible_rows,
        }
    }
}

/// One search hit in redacted plain text (1-based line, 0-based byte column and length).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogSearchMatch {
    pub line: usize,
    pub column: usize,
    pub length: usize,
}

/// Search behaviour for [`CiLogView::search`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchOptions {
    pub case_sensitive: bool,
    /// Limit the number of returned hits (0 means unbounded).
    pub max_matches: usize,
}

/// Parsed, redacted and searchable CI job log.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiLogView {
    pub check_id: String,
    pub lines: Vec<LogLine>,
    pub steps: Vec<LogStep>,
    pub total_lines: usize,
    pub truncated: bool,
}

impl CiLogView {
    /// Parse and redact an entire job log.
    #[must_use]
    pub fn parse(
        check_id: impl Into<String>,
        raw: &str,
        secrets: &[&str],
        collapse_steps: bool,
    ) -> Self {
        let mut accumulator = LogAccumulator::new(check_id.into());
        accumulator.push(raw, secrets);
        let mut view = accumulator.finish(secrets);
        if collapse_steps {
            view.set_all_collapsed(true);
        }
        view
    }

    /// Look up a line by its 1-based number.
    #[must_use]
    pub fn line(&self, number: usize) -> Option<&LogLine> {
        number.checked_sub(1).and_then(|idx| self.lines.get(idx))
    }

    /// Collapse or expand one step by id; returns `false` when the id is unknown.
    pub fn toggle_step(&mut self, step_id: usize, collapsed: bool) -> bool {
        if let Some(step) = self.steps.iter_mut().find(|s| s.id == step_id) {
            step.collapsed = collapsed;
            true
        } else {
            false
        }
    }

    /// Collapse or expand every step.
    pub fn set_all_collapsed(&mut self, collapsed: bool) {
        for step in &mut self.steps {
            step.collapsed = collapsed;
        }
    }

    /// All currently visible rows, respecting collapsed steps.
    #[must_use]
    pub fn visible_rows(&self) -> Vec<LogRow<'_>> {
        let mut rows = Vec::with_capacity(self.lines.len() + self.steps.len());
        if self.steps.is_empty() {
            rows.extend(self.lines.iter().map(LogRow::Line));
            return rows;
        }
        let mut covered = vec![false; self.lines.len()];
        for step in &self.steps {
            let start = step.line_start.saturating_sub(1).min(covered.len());
            let end = step.line_end.min(covered.len()).max(start);
            for flag in &mut covered[start..end] {
                *flag = true;
            }
        }
        let mut emitted = BTreeSet::new();
        for step in &self.steps {
            rows.push(LogRow::StepHeader(step));
            if step.collapsed {
                continue;
            }
            let start = step.line_start.saturating_sub(1);
            let end = step.line_end.min(self.lines.len());
            for (idx, line) in self
                .lines
                .iter()
                .enumerate()
                .skip(start)
                .take(end.saturating_sub(start))
            {
                if covered[idx] && emitted.insert(idx) {
                    rows.push(LogRow::Line(line));
                }
            }
        }
        // Include only lines outside every step; collapsed step bodies stay hidden.
        for (idx, line) in self.lines.iter().enumerate() {
            if !covered[idx] && emitted.insert(idx) {
                rows.push(LogRow::Line(line));
            }
        }
        rows
    }

    /// Materialize only the rows intersecting `viewport` so huge logs stay responsive.
    #[must_use]
    pub fn viewport_rows(&self, viewport: LogViewport) -> Vec<LogRow<'_>> {
        let rows = self.visible_rows();
        rows.into_iter()
            .skip(viewport.start_row)
            .take(viewport.visible_rows.min(5000))
            .collect()
    }

    /// Case-insensitive (by default) search over redacted plain text.
    #[must_use]
    pub fn search(&self, query: &str, options: SearchOptions) -> Vec<LogSearchMatch> {
        if query.is_empty() {
            return Vec::new();
        }
        let mut matches = Vec::new();
        let needle = if options.case_sensitive {
            query.to_owned()
        } else {
            query.to_ascii_lowercase()
        };
        let byte_len = needle.len();
        for line in &self.lines {
            let plain = line.plain_text();
            let haystack = if options.case_sensitive {
                plain.clone()
            } else {
                plain.to_ascii_lowercase()
            };
            let mut start = 0;
            while let Some(found) = haystack[start..].find(&needle) {
                let column = start + found;
                matches.push(LogSearchMatch {
                    line: line.number,
                    column,
                    length: byte_len,
                });
                if options.max_matches > 0 && matches.len() >= options.max_matches {
                    return matches;
                }
                start = column + byte_len.max(1);
            }
        }
        matches
    }

    /// Append new lines produced by [`LogAccumulator`] to this view.
    pub fn extend(&mut self, lines: impl IntoIterator<Item = LogLine>, steps: Vec<LogStep>) {
        self.lines.extend(lines);
        self.steps = steps;
        self.total_lines = self.lines.len();
    }
}

/// One incremental batch emitted while streaming an in-progress job log.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogChunk {
    pub check_id: String,
    /// Newly completed lines since the previous chunk.
    pub lines: Vec<LogLine>,
    /// Current step layout (including collapsed state).
    pub steps: Vec<LogStep>,
    /// True on the final chunk of the job.
    pub done: bool,
}

/// Incrementally redacts and parses streamed log bytes, retaining partial trailing lines.
#[derive(Clone, Debug)]
pub struct LogAccumulator {
    check_id: String,
    pending: String,
    next_line: usize,
    view: CiLogView,
    tracker: StepTracker,
}

impl LogAccumulator {
    /// Start accumulating lines for `check_id`.
    #[must_use]
    pub fn new(check_id: impl Into<String>) -> Self {
        let check_id = check_id.into();
        Self {
            tracker: StepTracker::new(),
            check_id,
            pending: String::new(),
            next_line: 1,
            view: CiLogView::default(),
        }
    }

    /// Feed a freshly downloaded chunk (already redacted before parsing).
    pub fn push(&mut self, raw: &str, secrets: &[&str]) {
        let safe = redact_tokens(raw, secrets);
        self.pending.push_str(&safe);
        while let Some(pos) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=pos).collect();
            let line = line.trim_end_matches(['\r', '\n']);
            let number = self.next_line;
            self.next_line += 1;
            let mut parsed = parse_log_line(number, line);
            self.tracker.record(&parsed);
            parsed.step = self.tracker.current_title();
            self.view.lines.push(parsed);
        }
        self.view.steps = self.tracker.steps.clone();
        self.view.total_lines = self.view.lines.len();
        self.view.check_id = self.check_id.clone();
    }

    /// Flush any trailing partial line and close the current step.
    #[must_use]
    pub fn finish(mut self, secrets: &[&str]) -> CiLogView {
        if !self.pending.is_empty() {
            let safe = redact_tokens(&self.pending, secrets);
            let number = self.next_line;
            let mut parsed = parse_log_line(number, safe.trim_end_matches(['\r', '\n']));
            self.tracker.record(&parsed);
            parsed.step = self.tracker.current_title();
            self.view.lines.push(parsed);
            self.pending.clear();
        }
        self.tracker.close_all(self.view.lines.len());
        self.view.steps = self.tracker.steps;
        self.view.total_lines = self.view.lines.len();
        self.view.check_id = self.check_id;
        self.view
    }

    /// Lines and step state accumulated so far, without consuming the accumulator.
    #[must_use]
    pub fn snapshot(&self) -> (Vec<LogLine>, Vec<LogStep>) {
        (self.view.lines.clone(), self.view.steps.clone())
    }
}

#[derive(Clone, Debug, Default)]
struct StepTracker {
    steps: Vec<LogStep>,
    open: Option<usize>,
}

impl StepTracker {
    fn new() -> Self {
        Self::default()
    }

    fn ensure_root(&mut self, line: usize) {
        if self.steps.is_empty() || self.open.is_none() {
            let id = self.steps.len();
            self.steps.push(LogStep {
                id,
                title: if id == 0 {
                    "Job log".to_owned()
                } else {
                    "Remaining output".to_owned()
                },
                collapsed: false,
                line_start: line,
                line_end: line,
                failed: false,
                line_count: 0,
            });
            self.open = Some(id);
        }
    }

    fn close_open(&mut self, last_line: usize) {
        if let Some(id) = self.open.take()
            && let Some(step) = self.steps.get_mut(id)
        {
            step.line_end = last_line.max(step.line_start);
            step.line_count = step.line_end.saturating_sub(step.line_start) + 1;
        }
    }

    fn record(&mut self, line: &LogLine) {
        if let Some(title) = line.step.as_deref()
            && line.level == LogLevel::Command
            && title.starts_with("##[group]")
        {
            self.close_open(line.number.saturating_sub(1));
            let id = self.steps.len();
            self.steps.push(LogStep {
                id,
                title: title.trim_start_matches("##[group]").to_owned(),
                collapsed: false,
                line_start: line.number,
                line_end: line.number,
                failed: false,
                line_count: 1,
            });
            self.open = Some(id);
            return;
        }
        if line.level == LogLevel::Command && line.plain_text().starts_with("##[endgroup]") {
            self.close_open(line.number);
            return;
        }
        self.ensure_root(line.number);
        if let Some(id) = self.open
            && let Some(step) = self.steps.get_mut(id)
        {
            step.line_end = line.number;
            step.line_count = line.number.saturating_sub(step.line_start) + 1;
            if line.level == LogLevel::Error || line.foreground() == Some(1) {
                step.failed = true;
            }
        }
    }

    fn close_all(&mut self, last_line: usize) {
        self.close_open(last_line.max(1));
    }

    fn current_title(&self) -> Option<String> {
        self.open
            .and_then(|id| self.steps.get(id))
            .map(|step| step.title.clone())
    }
}

/// Strip ANSI escape sequences from `text`, returning plain text.
#[must_use]
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                // OSC sequences end with BEL or ST (ESC \).
                while let Some(next) = chars.next() {
                    if next == '\x07' {
                        break;
                    }
                    if next == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(other) => out.push(other),
            None => break,
        }
    }
    out
}

/// Parse one line containing ANSI SGR sequences into styled spans.
#[must_use]
pub fn parse_ansi_line(text: &str) -> Vec<StyledSpan> {
    let mut spans: Vec<StyledSpan> = Vec::new();
    let mut style = AnsiStyle::default();
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();

    let flush = |plain: &mut String, spans: &mut Vec<StyledSpan>, style: AnsiStyle| {
        if plain.is_empty() {
            return;
        }
        if let Some(last) = spans.last_mut()
            && last.style == style
        {
            last.text.push_str(plain);
        } else {
            spans.push(StyledSpan {
                text: std::mem::take(plain),
                style,
            });
        }
    };

    while let Some(c) = chars.next() {
        if c != '\x1b' {
            plain.push(c);
            continue;
        }
        flush(&mut plain, &mut spans, style);
        match chars.next() {
            Some('[') => {
                let mut params = String::new();
                let mut final_byte = None;
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        final_byte = Some(next);
                        break;
                    }
                    params.push(next);
                }
                if final_byte == Some('m') {
                    apply_sgr(&params, &mut style);
                }
            }
            Some(']') => {
                while let Some(next) = chars.next() {
                    if next == '\x07' {
                        break;
                    }
                    if next == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(other) => plain.push(other),
            None => break,
        }
    }
    flush(&mut plain, &mut spans, style);
    spans
}

fn apply_sgr(params: &str, style: &mut AnsiStyle) {
    if params.is_empty() {
        *style = AnsiStyle::default();
        return;
    }
    let parts: Vec<&str> = params.split(';').collect();
    let mut i = 0;
    while i < parts.len() {
        let code = if parts[i].is_empty() {
            0
        } else {
            parts[i].parse::<u16>().unwrap_or(0)
        };
        match code {
            0 => *style = AnsiStyle::default(),
            1 => style.bold = true,
            2 => style.dim = true,
            3 => style.italic = true,
            4 => style.underline = true,
            22 => {
                style.bold = false;
                style.dim = false;
            }
            23 => style.italic = false,
            24 => style.underline = false,
            30..=37 => style.fg = Some((code - 30) as u8),
            39 => style.fg = None,
            40..=47 => style.bg = Some((code - 40) as u8),
            49 => style.bg = None,
            90..=97 => style.fg = Some((code - 90 + 8) as u8),
            100..=107 => style.bg = Some((code - 100 + 8) as u8),
            38 | 48 => {
                let target = if code == 38 {
                    &mut style.fg
                } else {
                    &mut style.bg
                };
                if let Some(mode) = parts.get(i + 1).copied() {
                    match mode {
                        "5" => {
                            if let Some(index) = parts.get(i + 2).and_then(|s| s.parse::<u8>().ok())
                            {
                                *target = Some(index);
                            }
                            i += 2;
                        }
                        "2" => {
                            if let (Some(r), Some(g), Some(b)) = (
                                parts.get(i + 2).and_then(|s| s.parse::<u8>().ok()),
                                parts.get(i + 3).and_then(|s| s.parse::<u8>().ok()),
                                parts.get(i + 4).and_then(|s| s.parse::<u8>().ok()),
                            ) {
                                let cube = |v: u8| (u16::from(v) * 5 / 255) as u8;
                                *target = Some(16 + 36 * cube(r) + 6 * cube(g) + cube(b));
                            }
                            i += 4;
                        }
                        _ => i += 1,
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
}

/// Parse one redacted log line into styled spans, level and group/step heading.
#[must_use]
pub fn parse_log_line(number: usize, raw: &str) -> LogLine {
    let text = strip_timestamp(raw);
    let mut level = LogLevel::Normal;
    let mut group = None;
    let mut body = text;

    if let Some(rest) = body.strip_prefix("##[group]") {
        level = LogLevel::Command;
        group = Some(format!("##[group]{}", rest.trim()));
        body = rest.trim();
    } else if body.starts_with("##[endgroup]") {
        level = LogLevel::Command;
        group = Some("##[endgroup]".to_owned());
    } else if let Some(tag) = body
        .strip_prefix("##[")
        .and_then(|r| r.split_once(']'))
        .map(|(tag, _)| tag)
    {
        level = match tag {
            "error" => LogLevel::Error,
            "warning" => LogLevel::Warning,
            "notice" => LogLevel::Notice,
            "command" | "debug" => LogLevel::Command,
            _ => LogLevel::Normal,
        };
        body = body
            .split_once(']')
            .map_or(body, |(_, rest)| rest.trim_start_matches(' '));
    } else if let Some(rest) = body.strip_prefix("::")
        && let Some((tag, message)) = rest.split_once("::")
    {
        level = match tag.split_whitespace().next().unwrap_or("") {
            "error" | "error::" => LogLevel::Error,
            "warning" => LogLevel::Warning,
            "notice" => LogLevel::Notice,
            _ => LogLevel::Normal,
        };
        if level != LogLevel::Normal {
            body = message;
        }
    }

    let spans = parse_ansi_line(body);
    if level == LogLevel::Normal && spans.iter().any(|s| s.style.fg == Some(1) && s.style.bold) {
        level = LogLevel::Error;
    }

    LogLine {
        number,
        spans,
        level,
        step: group,
    }
}

fn strip_timestamp(text: &str) -> &str {
    // `2026-12-22T09:00:00Z ` or `2026-12-22T09:00:00.123Z `
    let bytes = text.as_bytes();
    if bytes.len() < 22
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return text;
    }
    let mut idx = 19;
    if bytes.get(idx) == Some(&b'.') {
        idx += 1;
        while bytes.get(idx).is_some_and(u8::is_ascii_digit) {
            idx += 1;
        }
    }
    if bytes.get(idx) != Some(&b'Z') {
        return text;
    }
    idx += 1;
    while bytes.get(idx).is_some_and(|b| *b == b' ') {
        idx += 1;
    }
    &text[idx..]
}

/// Replace known secrets and token-shaped credentials before any log text is stored.
#[must_use]
pub fn redact_tokens(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_owned();
    let mut sorted: Vec<&str> = secrets.iter().copied().filter(|s| !s.is_empty()).collect();
    sorted.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for secret in sorted {
        out = out.replace(secret, "<redacted>");
    }
    // Strip credential-bearing prefixes first so an embedded token-shaped suffix is not
    // redacted twice.
    out = redact_after_prefix(&out, "Bearer ");
    out = redact_after_prefix(&out, "x-access-token:");
    out = redact_after_prefix(&out, "Authorization: token ");
    out = redact_prefixed_tokens(&out, "ghp_", 20);
    for prefix in ["gho_", "ghu_", "ghs_", "ghr_"] {
        out = redact_prefixed_tokens(&out, prefix, 20);
    }
    out = redact_prefixed_tokens(&out, "github_pat_", 24);
    out
}

fn redact_prefixed_tokens(text: &str, prefix: &str, min_len: usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(prefix) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + prefix.len()..];
        let len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        if len >= min_len {
            out.push_str(prefix);
            out.push_str("<redacted>");
            rest = &after[len..];
        } else {
            out.push_str(prefix);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn redact_after_prefix(text: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(prefix) {
        out.push_str(&rest[..pos + prefix.len()]);
        let after = &rest[pos + prefix.len()..];
        let len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-' || *b == b'.')
            .count();
        if len > 0 {
            out.push_str("<redacted>");
            rest = &after[len..];
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// HTTP client built on the shared forge HTTP stack
// ---------------------------------------------------------------------------

/// Options for building a [`ChecksReport`] from GitHub.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckFetchOptions {
    /// Known head SHA; fetched from the PR when absent.
    pub head_sha: Option<String>,
    /// Target branch used for branch-protection required checks; fetched from the PR when absent.
    pub target_branch: Option<String>,
    /// Maximum number of failing checks whose annotations are fetched.
    pub max_annotation_checks: usize,
}

impl CheckFetchOptions {
    /// Default cap of 10 annotation fetches per PR.
    #[must_use]
    pub fn with_defaults() -> Self {
        Self {
            max_annotation_checks: 10,
            ..Self::default()
        }
    }
}

/// Options for a one-shot [`ChecksClient::ci_logs`] request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogOptions {
    /// Additional secrets to redact (e.g. environment variables from the job).
    pub extra_secrets: Vec<String>,
    /// Start with every collapsible step collapsed.
    pub collapse_steps: bool,
}

/// Options for incremental streaming of an in-progress job log.
#[derive(Clone, Debug)]
pub struct LogStreamOptions {
    /// Delay between polls of GitHub's live log endpoint.
    pub poll_interval: Duration,
    /// Upper bound on polls, so a stalled job never hangs the UI.
    pub max_polls: usize,
    /// Finish after this many consecutive polls with no new lines.
    pub stop_when_idle: usize,
    /// Additional secrets to redact before streaming.
    pub extra_secrets: Vec<String>,
}

impl Default for LogStreamOptions {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(2),
            max_polls: 30,
            stop_when_idle: 2,
            extra_secrets: Vec::new(),
        }
    }
}

/// GitHub CI status and log client sharing the provider's config, HTTP stack and credentials.
#[derive(Clone, Debug)]
pub struct ChecksClient {
    config: GitHubConfig,
    http: ForgeHttpClient,
    credentials: Arc<ForgeCredentials>,
    account: AccountId,
}

impl ChecksClient {
    /// Construct a checks client for one signed-in account.
    #[must_use]
    pub fn new(
        config: GitHubConfig,
        http: ForgeHttpClient,
        credentials: Arc<ForgeCredentials>,
        account: AccountId,
    ) -> Self {
        Self {
            config,
            http,
            credentials,
            account,
        }
    }

    /// Shared HTTP client (useful for rate-limit / backoff observability).
    #[must_use]
    pub fn http(&self) -> &ForgeHttpClient {
        &self.http
    }

    /// Fetch the CI status report for PR `number`, including required checks and annotations.
    pub async fn checks_report(
        &self,
        repo: &Remote,
        number: u64,
        options: CheckFetchOptions,
    ) -> Result<ChecksReport> {
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let (head_sha, target_branch) =
            match (options.head_sha.clone(), options.target_branch.clone()) {
                (Some(sha), Some(branch)) => (sha, branch),
                _ => {
                    let pr: HttpResponse<super::rest::PrWire> = self
                        .get_json(
                            &gh_repo.api_path(&format!("pulls/{number}")),
                            &token,
                            CacheMode::Conditional,
                        )
                        .await?;
                    let sha = options.head_sha.unwrap_or_else(|| {
                        pr.body
                            .head
                            .as_ref()
                            .map(|h| h.sha.clone())
                            .unwrap_or_default()
                    });
                    let branch = options.target_branch.unwrap_or_else(|| {
                        pr.body
                            .base
                            .as_ref()
                            .map(|b| b.name.clone())
                            .unwrap_or_default()
                    });
                    (sha, branch)
                }
            };
        if head_sha.is_empty() {
            return Err(CoreError::Backend(
                "GitHub PR has no head commit SHA for CI checks".to_owned(),
            ));
        }
        let cap = if options.max_annotation_checks == 0 {
            10
        } else {
            options.max_annotation_checks
        };

        let checks_path = format!(
            "{}?per_page={}",
            gh_repo.api_path(&format!("commits/{head_sha}/check-runs")),
            self.config.page_size
        );
        let status_path = gh_repo.api_path(&format!("commits/{head_sha}/status"));
        let (runs, status) = tokio::try_join!(
            self.get_json::<CheckRunsWire>(&checks_path, &token, CacheMode::Conditional),
            self.get_json::<CombinedStatusWire>(&status_path, &token, CacheMode::Conditional),
        )?;
        let checks = parse_check_runs(&runs.body, &status.body);

        let required = if target_branch.is_empty() {
            RequiredChecks::default()
        } else {
            self.required_checks(&gh_repo, &target_branch, &token)
                .await?
        };

        let mut annotations = Vec::new();
        for check in checks.iter().filter(|c| is_failing(c.status)).take(cap) {
            if check.id.bytes().all(|b| b.is_ascii_digit()) {
                annotations.extend(
                    self.annotations_for_run(&gh_repo, &check.id, &token)
                        .await?,
                );
            }
        }
        Ok(build_checks_report(&checks, &required, &annotations))
    }

    /// Fetch annotations for one numeric check-run id.
    pub async fn check_annotations(
        &self,
        repo: &Remote,
        check_id: &str,
    ) -> Result<Vec<CheckAnnotation>> {
        if check_id.is_empty() || !check_id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(CoreError::Backend(format!(
                "GitHub check annotations require a numeric check run id, got {check_id}"
            )));
        }
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        self.annotations_for_run(&gh_repo, check_id, &token).await
    }

    /// Fetch and parse a complete job log with ANSI styles, steps and secret redaction.
    pub async fn ci_logs(
        &self,
        repo: &Remote,
        check_id: &str,
        options: LogOptions,
    ) -> Result<CiLogView> {
        let raw = self.fetch_log_bytes(repo, check_id).await?;
        let token = self.token().await?;
        let mut secrets: Vec<&str> = options.extra_secrets.iter().map(String::as_str).collect();
        secrets.push(token.expose());
        Ok(CiLogView::parse(
            check_id,
            &raw,
            &secrets,
            options.collapse_steps,
        ))
    }

    /// Stream an in-progress job log to `sink` as new lines become available.
    ///
    /// Each poll re-fetches GitHub's append-only live plain-text log endpoint, redacts
    /// tokens, parses only newly appended bytes/lines and sends a [`LogChunk`]. Polling is bounded by
    /// [`LogStreamOptions::max_polls`] and [`LogStreamOptions::stop_when_idle`].
    pub async fn stream_logs(
        &self,
        repo: &Remote,
        check_id: &str,
        sink: mpsc::Sender<LogChunk>,
        options: LogStreamOptions,
    ) -> Result<CiLogView> {
        let token = self.token().await?;
        let mut secrets: Vec<&str> = options.extra_secrets.iter().map(String::as_str).collect();
        secrets.push(token.expose());
        let mut accumulator = LogAccumulator::new(check_id);
        let mut consumed_bytes = 0;
        let max_polls = options.max_polls.max(1);
        let mut idle = 0;

        for poll in 0..max_polls {
            let raw = self.fetch_log_bytes(repo, check_id).await?;
            if raw.len() < consumed_bytes {
                accumulator = LogAccumulator::new(check_id);
                consumed_bytes = 0;
            }
            let before = accumulator.snapshot().0.len();
            accumulator.push(&raw[consumed_bytes..], &secrets);
            consumed_bytes = raw.len();
            let (lines, steps) = accumulator.snapshot();
            let new_lines = lines[before.min(lines.len())..].to_vec();
            if new_lines.is_empty() {
                idle += 1;
            } else {
                idle = 0;
            }
            let done = poll + 1 == max_polls || idle >= options.stop_when_idle.max(1);
            let _ = sink.send(LogChunk {
                check_id: check_id.to_owned(),
                lines: new_lines,
                steps,
                done,
            });
            if done {
                break;
            }
            tokio::time::sleep(options.poll_interval).await;
        }
        Ok(accumulator.finish(&secrets))
    }

    /// Stream logs while also checking the job's status via `provider`, stopping once the
    /// check reaches a terminal state.
    pub async fn stream_pr_job_logs(
        &self,
        provider: &dyn ForgeProvider,
        repo: &Remote,
        number: u64,
        check_id: &str,
        sink: mpsc::Sender<LogChunk>,
        options: LogStreamOptions,
    ) -> Result<CiLogView> {
        let token = self.token().await?;
        let mut secrets: Vec<&str> = options.extra_secrets.iter().map(String::as_str).collect();
        secrets.push(token.expose());
        let mut accumulator = LogAccumulator::new(check_id);
        let mut consumed_bytes = 0;
        let max_polls = options.max_polls.max(1);
        let mut idle = 0;

        for poll in 0..max_polls {
            let status = provider.check_runs(repo, number).await.ok().map(|runs| {
                runs.iter()
                    .find(|run| run.id == check_id)
                    .map(|run| !matches!(run.status, CheckStatus::Pending | CheckStatus::Running))
                    .unwrap_or(true)
            });
            let raw = self.fetch_log_bytes(repo, check_id).await?;
            if raw.len() < consumed_bytes {
                accumulator = LogAccumulator::new(check_id);
                consumed_bytes = 0;
            }
            let before = accumulator.snapshot().0.len();
            accumulator.push(&raw[consumed_bytes..], &secrets);
            consumed_bytes = raw.len();
            let (lines, steps) = accumulator.snapshot();
            let new_lines = lines[before.min(lines.len())..].to_vec();
            if new_lines.is_empty() {
                idle += 1;
            } else {
                idle = 0;
            }
            let done = status == Some(true)
                || poll + 1 == max_polls
                || idle >= options.stop_when_idle.max(1);
            let _ = sink.send(LogChunk {
                check_id: check_id.to_owned(),
                lines: new_lines,
                steps,
                done,
            });
            if done {
                break;
            }
            tokio::time::sleep(options.poll_interval).await;
        }
        Ok(accumulator.finish(&secrets))
    }

    async fn required_checks(
        &self,
        gh_repo: &super::provider::GitHubRepo,
        branch: &str,
        token: &SecretToken,
    ) -> Result<RequiredChecks> {
        let path = gh_repo.api_path(&format!(
            "branches/{branch}/protection/required_status_checks"
        ));
        let request = authenticated_request(
            reqwest::Method::GET,
            self.config.api_url(&path),
            token,
            &self.account,
            CacheMode::Conditional,
        );
        match self.http.send::<RequiredChecksWire>(request).await {
            Ok(response) => Ok(RequiredChecks::from_wire(&response.body)),
            Err(crate::http::HttpError::Status { status: 404, .. })
            | Err(crate::http::HttpError::Status { status: 403, .. }) => {
                Ok(RequiredChecks::default())
            }
            Err(err) => Err(map_http_error(err)),
        }
    }

    async fn annotations_for_run(
        &self,
        gh_repo: &super::provider::GitHubRepo,
        check_id: &str,
        token: &SecretToken,
    ) -> Result<Vec<CheckAnnotation>> {
        let path = gh_repo.api_path(&format!("check-runs/{check_id}/annotations"));
        let request = authenticated_request(
            reqwest::Method::GET,
            self.config.api_url(&path),
            token,
            &self.account,
            CacheMode::Conditional,
        );
        match self.http.send::<Vec<AnnotationWire>>(request).await {
            Ok(response) => Ok(map_annotations(&response.body, check_id)),
            Err(crate::http::HttpError::Status { status: 404, .. }) => Ok(Vec::new()),
            Err(err) => Err(map_http_error(err)),
        }
    }

    async fn fetch_log_bytes(&self, repo: &Remote, check_id: &str) -> Result<String> {
        if check_id.is_empty() || !check_id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(CoreError::Backend(format!(
                "GitHub check logs require a numeric Actions job id, got {check_id}"
            )));
        }
        let gh_repo = parse_repo(repo)?;
        let token = self.token().await?;
        let request = authenticated_request(
            reqwest::Method::GET,
            self.config
                .api_url(&gh_repo.api_path(&format!("actions/jobs/{check_id}/logs"))),
            &token,
            &self.account,
            CacheMode::Bypass,
        );
        let response = self
            .http
            .send_bytes(request)
            .await
            .map_err(map_http_error)?;
        Ok(String::from_utf8_lossy(&response.body).into_owned())
    }

    async fn token(&self) -> Result<SecretToken> {
        self.credentials
            .async_store()
            .get_token(self.account.as_str().to_owned())
            .await
            .map_err(|error| CoreError::Backend(format!("credential store error: {error}")))?
            .ok_or_else(|| {
                CoreError::Backend(format!("no token available for account {}", self.account))
            })
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        token: &SecretToken,
        cache: CacheMode,
    ) -> Result<HttpResponse<T>> {
        let request = authenticated_request(
            reqwest::Method::GET,
            self.config.api_url(path),
            token,
            &self.account,
            cache,
        );
        self.http.send(request).await.map_err(map_http_error)
    }
}

impl GitHubProvider {
    /// Build a CI checks/log client scoped to this provider's config, HTTP stack and account.
    #[must_use]
    pub fn checks_client(&self, credentials: Arc<ForgeCredentials>) -> ChecksClient {
        ChecksClient::new(
            self.config().clone(),
            self.http().clone(),
            credentials,
            self.account().clone(),
        )
    }

    /// Convenience: fetch the full CI status report for PR `number`.
    pub async fn pr_checks_report(
        &self,
        credentials: Arc<ForgeCredentials>,
        repo: &Remote,
        number: u64,
    ) -> Result<ChecksReport> {
        self.checks_client(credentials)
            .checks_report(repo, number, CheckFetchOptions::with_defaults())
            .await
    }

    /// Build a [`PullRequest`] + [`ChecksReport`] summary helper result for the diff header.
    #[must_use]
    pub fn checks_for_pr(pr: &PullRequest, required: &RequiredChecks) -> ChecksReport {
        build_checks_report(&pr.checks, required, &[])
    }
}

#[cfg(test)]
mod tests;
