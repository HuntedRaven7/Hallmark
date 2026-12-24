//! Shared diff viewer for Changes, history, PR review and pre-push review.
//!
//! The viewer owns a [`hallmark_core::Diff`], flattens it into virtualizable rows, and exposes
//! side-by-side and unified presentation with word-level highlights, syntax highlighting,
//! whitespace/CRLF toggles, stable hunk/line anchors for comments and risk flags, and
//! rename/move detection. Rendering only reads precomputed row data, so frame work is O(rows in
//! viewport) even for very large diffs.
//!
//! The virtualized viewport uses Rune's required structure: a bounded
//! `.scroll(ScrollSpec::default())` viewport whose child column carries
//! `.growth(GrowthSpec::default()) + .virtual_rows(..)` (see `docs/adr/0001-rune-platform.md`).

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use hallmark_core::{
    Diff, DiffLine as CoreDiffLine, FileDiff, FileStatus, Hunk, LineKind, LineRange,
};
use rune::tok::{space, type_};
use rune::{
    Chord, ChordKey, ChordMod, Color, ColorSpan, Cx, El, GrowthSpec, ScrollSpec, Tx, col, el, row,
    text,
};

use crate::State;
use crate::command::Command;
use crate::syntax::{self, SyntaxTheme};
use crate::theme::PaintTokens;
use crate::word_diff::word_changes;

/// Row height in logical points, matching Rune's `virtual_rows` row height.
///
/// Keeping this constant shared between row construction and `virtual_rows` guarantees that
/// scroll offsets and mounted row windows stay in sync.
pub const ROW_HEIGHT: f32 = 20.0;

/// Presentation mode of the shared diff viewer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DiffMode {
    #[default]
    Unified,
    SideBySide,
}

impl DiffMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unified => "Unified",
            Self::SideBySide => "Side-by-side",
        }
    }
}

/// Whether CRLF line endings are shown with explicit markers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CrlfDisplay {
    #[default]
    Hide,
    Show,
}

impl CrlfDisplay {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Hide => "CRLF hidden",
            Self::Show => "CRLF visible",
        }
    }
}

/// Viewer presentation toggles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffOptions {
    pub mode: DiffMode,
    pub show_whitespace: bool,
    pub crlf: CrlfDisplay,
    pub syntax_highlighting: bool,
    pub word_highlights: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            mode: DiffMode::Unified,
            show_whitespace: false,
            crlf: CrlfDisplay::Hide,
            syntax_highlighting: true,
            word_highlights: true,
        }
    }
}

/// Which side of a diff an anchor refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DiffSide {
    Old,
    New,
}

/// Stable address of a line in a diff, used by comments and risk flags.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LineAnchor {
    pub path: String,
    pub side: DiffSide,
    pub old_line: Option<u64>,
    pub new_line: Option<u64>,
    pub hunk_index: usize,
    pub line_index: usize,
}

impl LineAnchor {
    /// Compares the review target (path + side + line numbers), ignoring hunk/row indices so
    /// forge comments and local risk flags attach to the same line.
    pub fn same_target(&self, other: &Self) -> bool {
        self.path == other.path
            && self.side == other.side
            && self.old_line == other.old_line
            && self.new_line == other.new_line
    }

    /// Stable string key suitable for persisting annotations in fixtures or MCP payloads.
    pub fn key(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.path,
            match self.side {
                DiffSide::Old => "old",
                DiffSide::New => "new",
            },
            self.old_line.unwrap_or(0),
            self.new_line.unwrap_or(0)
        )
    }
}

/// Stable address of a hunk in a diff.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HunkAnchor {
    pub path: String,
    pub hunk_index: usize,
    pub header: Option<String>,
}

/// Kind of inline annotation attached to a [`LineAnchor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnnotationKind {
    Comment,
    Flag,
}

/// An inline review comment or risk flag anchored to a hunk line or file header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Annotation {
    pub anchor: LineAnchor,
    pub kind: AnnotationKind,
    pub label: String,
}

/// How a renamed or moved file was detected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MoveKind {
    /// Git/JJ rename or copy metadata.
    RenameMetadata,
    /// Detected by content similarity between a deletion and an addition.
    ContentMove,
}

/// A detected rename or move between two paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileMove {
    pub from: String,
    pub to: String,
    /// Content similarity in 0..=100.
    pub similarity: u8,
    pub kind: MoveKind,
}

/// One precomputed side-by-side cell.
#[derive(Clone, Debug)]
pub struct DiffCell {
    pub line: u64,
    pub sign: char,
    pub display: String,
    pub spans: Rc<[ColorSpan]>,
    pub highlights: Vec<(u32, u32)>,
    pub anchor: LineAnchor,
}

/// One row of the flattened, virtualized diff view.
#[derive(Clone, Debug)]
pub enum DiffRow {
    FileHeader {
        anchor: LineAnchor,
        path: String,
        status: &'static str,
        badge: Option<String>,
        additions: u64,
        deletions: u64,
    },
    HunkHeader {
        anchor: LineAnchor,
        hunk: HunkAnchor,
        header: String,
    },
    Unified {
        anchor: LineAnchor,
        old_line: Option<u64>,
        new_line: Option<u64>,
        sign: char,
        display: String,
        spans: Rc<[ColorSpan]>,
        highlights: Vec<(u32, u32)>,
    },
    SideBySide {
        left: Option<Box<DiffCell>>,
        right: Option<Box<DiffCell>>,
        anchor: LineAnchor,
    },
}

impl DiffRow {
    /// Anchor exposed when a user selects this row (file/hunk headers anchor to their first line).
    pub fn anchor(&self) -> &LineAnchor {
        match self {
            Self::FileHeader { anchor, .. }
            | Self::HunkHeader { anchor, .. }
            | Self::Unified { anchor, .. }
            | Self::SideBySide { anchor, .. } => anchor,
        }
    }

    /// Unified-diff sign of the row, when it is a changed line.
    pub fn row_sign(&self) -> Option<char> {
        match self {
            Self::Unified { sign, .. } => Some(*sign),
            _ => None,
        }
    }
}

/// State of the shared diff viewer.
#[derive(Clone, Debug)]
pub struct DiffViewerState {
    pub diff: Diff,
    pub options: DiffOptions,
    pub annotations: Vec<Annotation>,
    pub moves: Vec<FileMove>,
    /// `(path, hunk_index)` pairs marked reviewed in the Focus pane (#125).
    pub reviewed: BTreeSet<(String, usize)>,
    rows: Vec<DiffRow>,
    hunks: Vec<HunkAnchor>,
    selected_anchor: Option<LineAnchor>,
    selected_hunk: usize,
    show_file_headers: bool,
    theme: SyntaxTheme,
}

impl Default for DiffViewerState {
    fn default() -> Self {
        Self::new(Diff::default())
    }
}

impl DiffViewerState {
    /// Builds a viewer for a domain [`Diff`].
    pub fn new(diff: Diff) -> Self {
        let moves = detect_moves(&diff);
        let mut state = Self {
            diff,
            options: DiffOptions::default(),
            annotations: Vec::new(),
            moves,
            reviewed: BTreeSet::new(),
            rows: Vec::new(),
            hunks: Vec::new(),
            selected_anchor: None,
            selected_hunk: 0,
            show_file_headers: true,
            theme: SyntaxTheme::default(),
        };
        state.rebuild();
        state
    }

    /// Converts a legacy synthetic unified diff (as used by the M0 shell smoke checks) into a
    /// domain `Diff` so the shared viewer renders it without separate code paths.
    pub fn from_unified_lines(lines: &[crate::DiffLine], hunk_lines: &[usize]) -> Self {
        let mut hunks: Vec<Hunk> = Vec::new();
        let mut current: Option<Hunk> = None;
        let mut old_start = 1_u64;
        let mut new_start = 1_u64;
        for (i, line) in lines.iter().enumerate() {
            if line.kind == '@' || hunk_lines.contains(&i) {
                let (old, new) = parse_hunk_starts(&line.text);
                old_start = old;
                new_start = new;
                if let Some(h) = current.take() {
                    hunks.push(h);
                }
                current = Some(Hunk {
                    old_range: LineRange::new(old_start, 0),
                    new_range: LineRange::new(new_start, 0),
                    header: Some(line.text.clone()),
                    lines: Vec::new(),
                });
                continue;
            }
            let (kind, text) = line
                .text
                .strip_prefix(|c| matches!(c, '+' | '-' | ' '))
                .map(|rest| (line.kind, rest))
                .unwrap_or((line.kind, line.text.as_str()));
            let domain_kind = match kind {
                '+' => LineKind::Added,
                '-' => LineKind::Removed,
                _ => LineKind::Context,
            };
            let h = current.get_or_insert_with(|| Hunk {
                old_range: LineRange::new(old_start, 0),
                new_range: LineRange::new(new_start, 0),
                header: None,
                lines: Vec::new(),
            });
            let (old_line, new_line) = match domain_kind {
                LineKind::Context => {
                    let pair = (Some(old_start), Some(new_start));
                    old_start += 1;
                    new_start += 1;
                    pair
                }
                LineKind::Added => {
                    let pair = (None, Some(new_start));
                    new_start += 1;
                    pair
                }
                LineKind::Removed => {
                    let pair = (Some(old_start), None);
                    old_start += 1;
                    pair
                }
            };
            h.lines.push(CoreDiffLine {
                kind: domain_kind,
                text: text.to_owned(),
                old_line,
                new_line,
            });
        }
        if let Some(h) = current {
            hunks.push(h);
        }
        let file = FileDiff {
            path: "synthetic/diff.rs".to_owned(),
            status: FileStatus::Modified,
            old_mode: None,
            new_mode: None,
            rename: None,
            binary: None,
            hunks,
            mode_change_only: false,
        };
        let mut view = Self::new(Diff {
            files: vec![file],
            truncated: false,
        });
        // Legacy synthetic diffs already carry hunk headers; omit the extra file header so one
        // input line maps to one virtual row.
        view.show_file_headers = false;
        view.rebuild();
        view
    }

    /// Number of virtual rows (one per visual line).
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Row at `index`, if mounted.
    pub fn row(&self, index: usize) -> Option<&DiffRow> {
        self.rows.get(index)
    }

    /// Non-color cue (sign symbol, hatching, accessible label) for a diff row (#140).
    #[must_use]
    pub fn row_cue(&self, index: usize) -> Option<crate::contrast::DiffCue> {
        match self.row(index)? {
            DiffRow::Unified { sign, .. } => Some(crate::contrast::diff_cue(*sign)),
            DiffRow::SideBySide { left, right, .. } => left
                .as_deref()
                .or(right.as_deref())
                .map(|cell| crate::contrast::diff_cue(cell.sign)),
            _ => None,
        }
    }

    /// Hunk anchors in document order.
    pub fn hunks(&self) -> &[HunkAnchor] {
        &self.hunks
    }

    /// Currently selected hunk index (shared with shell hunk navigation commands).
    pub fn selected_hunk(&self) -> usize {
        self.selected_hunk
    }

    /// Selects a hunk by index, clamped to the available hunks.
    pub fn select_hunk(&mut self, index: usize) {
        if !self.hunks.is_empty() {
            self.selected_hunk = index.min(self.hunks.len() - 1);
        }
    }

    /// Currently selected line anchor.
    pub fn selected_anchor(&self) -> Option<&LineAnchor> {
        self.selected_anchor.as_ref()
    }

    /// Selects a line anchor (for example when a row is pressed).
    pub fn select_anchor(&mut self, anchor: LineAnchor) {
        self.selected_anchor = Some(anchor);
    }

    /// Attaches a review comment or risk flag to a hunk/line anchor.
    pub fn annotate(&mut self, annotation: Annotation) {
        self.annotations.push(annotation);
    }

    /// Sets per-hunk "reviewed" marks shown as a non-color gutter cue in the Focus pane (#125).
    pub fn set_reviewed_hunks(&mut self, reviewed: &BTreeSet<(String, usize)>) {
        self.reviewed = reviewed.clone();
    }

    /// Whether `(path, hunk_index)` has been marked reviewed.
    #[must_use]
    pub fn is_hunk_reviewed(&self, path: &str, hunk_index: usize) -> bool {
        self.reviewed.contains(&(path.to_owned(), hunk_index))
    }

    /// All annotations attached to `anchor`'s target.
    pub fn annotations_at(&self, anchor: &LineAnchor) -> Vec<&Annotation> {
        self.annotations
            .iter()
            .filter(|a| a.anchor.same_target(anchor))
            .collect()
    }

    /// Short marker shown in the gutter for annotations on `anchor`.
    pub fn annotation_marker(&self, anchor: &LineAnchor) -> Option<&'static str> {
        let mut comment = false;
        let mut flag = false;
        for a in &self.annotations {
            if a.anchor.same_target(anchor) {
                match a.kind {
                    AnnotationKind::Comment => comment = true,
                    AnnotationKind::Flag => flag = true,
                }
            }
        }
        match (comment, flag) {
            (true, true) => Some("[C/F]"),
            (true, false) => Some("[C]"),
            (false, true) => Some("[F]"),
            (false, false) => None,
        }
    }

    pub fn toggle_mode(&mut self) {
        self.options.mode = match self.options.mode {
            DiffMode::Unified => DiffMode::SideBySide,
            DiffMode::SideBySide => DiffMode::Unified,
        };
        self.rebuild();
    }

    pub fn toggle_whitespace(&mut self) {
        self.options.show_whitespace = !self.options.show_whitespace;
        self.rebuild();
    }

    pub fn toggle_crlf(&mut self) {
        self.options.crlf = match self.options.crlf {
            CrlfDisplay::Hide => CrlfDisplay::Show,
            CrlfDisplay::Show => CrlfDisplay::Hide,
        };
        self.rebuild();
    }

    pub fn toggle_syntax(&mut self) {
        self.options.syntax_highlighting = !self.options.syntax_highlighting;
        self.rebuild();
    }

    pub fn toggle_word_highlights(&mut self) {
        self.options.word_highlights = !self.options.word_highlights;
        self.rebuild();
    }

    /// Recomputes all virtual rows from `self.diff` and `self.options`.
    fn rebuild(&mut self) {
        self.rows.clear();
        self.hunks.clear();
        let options = self.options.clone();
        let theme = self.theme;
        let moves: HashMap<&str, &FileMove> =
            self.moves.iter().map(|m| (m.to.as_str(), m)).collect();

        for file in &self.diff.files {
            let lang = syntax::language_for_path(&file.path);
            let mut additions = 0_u64;
            let mut deletions = 0_u64;
            for hunk in &file.hunks {
                additions += hunk.additions();
                deletions += hunk.deletions();
            }
            let header_anchor = LineAnchor {
                path: file.path.clone(),
                side: DiffSide::New,
                old_line: None,
                new_line: None,
                hunk_index: 0,
                line_index: 0,
            };
            let status = match file.status {
                FileStatus::Added => "added",
                FileStatus::Deleted => "deleted",
                FileStatus::Renamed => "renamed",
                FileStatus::Copied => "copied",
                FileStatus::TypeChange => "type changed",
                FileStatus::Untracked => "untracked",
                FileStatus::Conflicted => "conflicted",
                FileStatus::Modified => "modified",
            };
            let badge = moves.get(file.path.as_str()).map(|m| match m.kind {
                MoveKind::RenameMetadata => {
                    format!("renamed from {} ({}% similar)", m.from, m.similarity)
                }
                MoveKind::ContentMove => {
                    format!("moved from {} ({}% similar)", m.from, m.similarity)
                }
            });
            if self.show_file_headers {
                self.rows.push(DiffRow::FileHeader {
                    anchor: header_anchor,
                    path: file.path.clone(),
                    status,
                    badge,
                    additions,
                    deletions,
                });
            }

            for (hunk_index, hunk) in file.hunks.iter().enumerate() {
                let hunk_anchor = HunkAnchor {
                    path: file.path.clone(),
                    hunk_index,
                    header: hunk.header.clone(),
                };
                self.hunks.push(hunk_anchor.clone());
                let first_line = hunk.lines.first();
                let anchor = LineAnchor {
                    path: file.path.clone(),
                    side: first_line
                        .and_then(|l| l.new_line.map(|_| DiffSide::New))
                        .unwrap_or(DiffSide::Old),
                    old_line: first_line.and_then(|l| l.old_line),
                    new_line: first_line.and_then(|l| l.new_line),
                    hunk_index,
                    line_index: 0,
                };
                self.rows.push(DiffRow::HunkHeader {
                    anchor,
                    hunk: hunk_anchor,
                    header: hunk.header.clone().unwrap_or_else(|| {
                        format!(
                            "@@ -{},{} +{},{} @@",
                            hunk.old_range.start,
                            hunk.old_range.count,
                            hunk.new_range.start,
                            hunk.new_range.count
                        )
                    }),
                });

                let word_map = word_highlight_map(hunk, options.show_whitespace);
                match options.mode {
                    DiffMode::Unified => {
                        for (line_index, line) in hunk.lines.iter().enumerate() {
                            let anchor = anchor_for(&file.path, line, hunk_index, line_index);
                            let (display, byte_map) = format_line(&line.text, &options);
                            let spans = if options.syntax_highlighting {
                                syntax::highlight_line(&display, lang, &theme)
                            } else {
                                Rc::from([])
                            };
                            let highlights = if options.word_highlights {
                                map_ranges(word_map.get(&line_index).map(Vec::as_slice), &byte_map)
                            } else {
                                Vec::new()
                            };
                            self.rows.push(DiffRow::Unified {
                                anchor,
                                old_line: line.old_line,
                                new_line: line.new_line,
                                sign: sign_of(line.kind),
                                display,
                                spans,
                                highlights,
                            });
                        }
                    }
                    DiffMode::SideBySide => {
                        let old: Vec<(usize, &CoreDiffLine)> = hunk
                            .lines
                            .iter()
                            .enumerate()
                            .filter(|(_, l)| l.old_line.is_some())
                            .collect();
                        let new: Vec<(usize, &CoreDiffLine)> = hunk
                            .lines
                            .iter()
                            .enumerate()
                            .filter(|(_, l)| l.new_line.is_some())
                            .collect();
                        for slot in 0..old.len().max(new.len()) {
                            let left: Option<Box<DiffCell>> =
                                old.get(slot).map(|&(index, line)| {
                                    let (display, map) = format_line(&line.text, &options);
                                    let spans = if options.syntax_highlighting {
                                        syntax::highlight_line(&display, lang, &theme)
                                    } else {
                                        Rc::from([])
                                    };
                                    DiffCell {
                                        line: line.old_line.unwrap_or(0),
                                        sign: sign_of(line.kind),
                                        display,
                                        spans,
                                        highlights: if options.word_highlights {
                                            map_ranges(
                                                word_map.get(&index).map(Vec::as_slice),
                                                &map,
                                            )
                                        } else {
                                            Vec::new()
                                        },
                                        anchor: anchor_for(&file.path, line, hunk_index, index),
                                    }
                                    .into()
                                });
                            let right: Option<Box<DiffCell>> =
                                new.get(slot).map(|&(index, line)| {
                                    let (display, map) = format_line(&line.text, &options);
                                    let spans = if options.syntax_highlighting {
                                        syntax::highlight_line(&display, lang, &theme)
                                    } else {
                                        Rc::from([])
                                    };
                                    DiffCell {
                                        line: line.new_line.unwrap_or(0),
                                        sign: sign_of(line.kind),
                                        display,
                                        spans,
                                        highlights: if options.word_highlights {
                                            map_ranges(
                                                word_map.get(&index).map(Vec::as_slice),
                                                &map,
                                            )
                                        } else {
                                            Vec::new()
                                        },
                                        anchor: anchor_for(&file.path, line, hunk_index, index),
                                    }
                                    .into()
                                });
                            let anchor = right
                                .as_deref()
                                .map(|c| c.anchor.clone())
                                .or_else(|| left.as_deref().map(|c| c.anchor.clone()))
                                .unwrap_or_else(|| LineAnchor {
                                    path: file.path.clone(),
                                    side: DiffSide::New,
                                    old_line: None,
                                    new_line: None,
                                    hunk_index,
                                    line_index: slot,
                                });
                            self.rows.push(DiffRow::SideBySide {
                                left,
                                right,
                                anchor,
                            });
                        }
                    }
                }
            }
        }
    }
}

fn sign_of(kind: LineKind) -> char {
    match kind {
        LineKind::Context => ' ',
        LineKind::Added => '+',
        LineKind::Removed => '-',
    }
}

fn anchor_for(path: &str, line: &CoreDiffLine, hunk_index: usize, line_index: usize) -> LineAnchor {
    LineAnchor {
        path: path.to_owned(),
        side: if line.new_line.is_some() {
            DiffSide::New
        } else {
            DiffSide::Old
        },
        old_line: line.old_line,
        new_line: line.new_line,
        hunk_index,
        line_index,
    }
}

fn parse_hunk_starts(header: &str) -> (u64, u64) {
    let rest = header.strip_prefix("@@ -").unwrap_or("");
    let mut parts = rest.split(' ');
    let old = parts
        .next()
        .and_then(|p| p.split(',').next())
        .and_then(|p| p.parse().ok())
        .unwrap_or(1);
    let new = parts
        .nth(1)
        .and_then(|p| p.strip_prefix('+').or(Some(p)))
        .and_then(|p| p.split(',').next())
        .and_then(|p| p.parse().ok())
        .unwrap_or(1);
    (old, new)
}

/// Formats one line for display, returning the text and a map from raw byte offsets to display
/// byte offsets so word-level highlights stay aligned when whitespace/CRLF markers are inserted.
fn format_line(raw: &str, options: &DiffOptions) -> (String, Vec<usize>) {
    let has_cr = raw.ends_with('\r');
    let body = raw.strip_suffix('\r').unwrap_or(raw);
    let mut display = String::with_capacity(body.len() + 8);
    let mut map = Vec::with_capacity(raw.len() + 1);
    for ch in body.chars() {
        map.push(display.len());
        match ch {
            '\t' if options.show_whitespace => display.push('→'),
            ' ' if options.show_whitespace => display.push('·'),
            _ => display.push(ch),
        }
    }
    map.push(display.len());
    if options.crlf == CrlfDisplay::Show && has_cr {
        display.push_str("␍␊");
    }
    (display, map)
}

fn map_ranges(ranges: Option<&[std::ops::Range<usize>]>, map: &[usize]) -> Vec<(u32, u32)> {
    let Some(ranges) = ranges else {
        return Vec::new();
    };
    let max = map.len().saturating_sub(1);
    ranges
        .iter()
        .filter_map(|r| {
            let start = *map.get(r.start.min(max))?;
            let end = *map.get(r.end.min(max))?;
            (start < end).then_some((start as u32, end as u32))
        })
        .collect()
}

/// Computes word-level change byte ranges per hunk line index.
fn word_highlight_map(
    hunk: &Hunk,
    ignore_whitespace: bool,
) -> HashMap<usize, Vec<std::ops::Range<usize>>> {
    let mut out: HashMap<usize, Vec<std::ops::Range<usize>>> = HashMap::new();
    let lines = &hunk.lines;
    let mut i = 0;
    while i < lines.len() {
        if lines[i].kind != LineKind::Removed {
            i += 1;
            continue;
        }
        let old_start = i;
        while i < lines.len() && lines[i].kind == LineKind::Removed {
            i += 1;
        }
        let old_end = i;
        let new_start = i;
        while i < lines.len() && lines[i].kind == LineKind::Added {
            i += 1;
        }
        let new_end = i;
        for offset in 0..(old_end - old_start).max(new_end - new_start) {
            let oi = old_start + offset;
            let ni = new_start + offset;
            if oi < old_end && ni < new_end {
                let (o, n) = word_changes(&lines[oi].text, &lines[ni].text, ignore_whitespace);
                out.insert(oi, o);
                out.insert(ni, n);
            }
        }
    }
    out
}

/// Detects git/JJ rename metadata and content-similar moves between deleted and added files.
pub fn detect_moves(diff: &Diff) -> Vec<FileMove> {
    let mut moves = Vec::new();
    let mut already_matched: HashSet<String> = HashSet::new();
    for file in &diff.files {
        if let Some(rename) = &file.rename {
            moves.push(FileMove {
                from: rename.from.clone(),
                to: rename.to.clone(),
                similarity: rename.similarity.unwrap_or(100),
                kind: MoveKind::RenameMetadata,
            });
            already_matched.insert(file.path.clone());
        }
    }

    let deletions: Vec<&FileDiff> = diff
        .files
        .iter()
        .filter(|f| f.status == FileStatus::Deleted && !f.binary.is_some())
        .collect();
    let additions: Vec<&FileDiff> = diff
        .files
        .iter()
        .filter(|f| {
            f.status == FileStatus::Added
                && !f.binary.is_some()
                && !already_matched.contains(&f.path)
        })
        .collect();

    let mut pairs: Vec<(u8, usize, usize)> = Vec::new();
    for (di, deleted) in deletions.iter().enumerate() {
        for (ai, added) in additions.iter().enumerate() {
            let similarity = line_similarity(deleted, added);
            let same_name = file_name(&deleted.path) == file_name(&added.path);
            if similarity >= 50 || (same_name && similarity >= 25) {
                pairs.push((similarity, di, ai));
            }
        }
    }
    pairs.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));

    let mut used_deleted = HashSet::new();
    let mut used_added = HashSet::new();
    for (similarity, di, ai) in pairs {
        if used_deleted.insert(di) && used_added.insert(ai) {
            moves.push(FileMove {
                from: deletions[di].path.clone(),
                to: additions[ai].path.clone(),
                similarity,
                kind: MoveKind::ContentMove,
            });
        }
    }
    moves.sort_by(|a, b| a.to.cmp(&b.to));
    moves
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Symmetric multiset similarity of non-empty text lines, in 0..=100.
fn line_similarity(old: &FileDiff, new: &FileDiff) -> u8 {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let mut old_total = 0_usize;
    for hunk in &old.hunks {
        for line in &hunk.lines {
            if line.old_line.is_some() && !line.text.trim().is_empty() {
                *counts.entry(line.text.as_str()).or_default() += 1;
                old_total += 1;
            }
        }
    }
    let mut common = 0_usize;
    let mut new_total = 0_usize;
    for hunk in &new.hunks {
        for line in &hunk.lines {
            if line.new_line.is_some() && !line.text.trim().is_empty() {
                new_total += 1;
                let entry = counts.entry(line.text.as_str()).or_default();
                if *entry > 0 {
                    *entry -= 1;
                    common += 1;
                }
            }
        }
    }
    let total = old_total + new_total;
    if total == 0 {
        return 0;
    }
    ((200 * common) / total).min(100) as u8
}

/// Toggle button used in the diff viewer toolbar.
fn toggle_button(
    key: &'static str,
    label: &'static str,
    active: bool,
    run: fn(&mut State, &mut Tx),
    p: &PaintTokens,
) -> El {
    let button = row()
        .key(key)
        .role("button")
        .label(label)
        .checked(active)
        .h(24.0)
        .px(space::S2)
        .gap(space::S2)
        .center_y()
        .radius(p.radius_sm)
        .fill(if active {
            p.accent_selection_bg
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(p.control_hover)
        .press_fill(p.control_press)
        .border(
            1.0,
            if active {
                p.accent_selection_border
            } else {
                p.separator
            },
        )
        .child(text(label).font(type_::MONO_CAPTION).color(if active {
            p.text
        } else {
            p.text_secondary
        }))
        .on_press(run);
    // Tab order is owned by the shell's navigation buttons and command palette (see
    // `tests/shell.rs`); every toggle here is also bound in the command registry.
    button
}

fn on_mode_toggle(s: &mut State, _: &mut Tx) {
    s.diff_view.toggle_mode();
    s.status = format!("Diff mode: {}", s.diff_view.options.mode.label());
}

fn on_whitespace_toggle(s: &mut State, _: &mut Tx) {
    s.diff_view.toggle_whitespace();
    s.status = format!(
        "Whitespace: {}",
        if s.diff_view.options.show_whitespace {
            "visible"
        } else {
            "hidden"
        }
    );
}

fn on_crlf_toggle(s: &mut State, _: &mut Tx) {
    s.diff_view.toggle_crlf();
    s.status = format!("CRLF: {}", s.diff_view.options.crlf.label());
}

fn on_syntax_toggle(s: &mut State, _: &mut Tx) {
    s.diff_view.toggle_syntax();
    s.status = format!(
        "Syntax highlighting: {}",
        if s.diff_view.options.syntax_highlighting {
            "on"
        } else {
            "off"
        }
    );
}

fn on_word_toggle(s: &mut State, _: &mut Tx) {
    s.diff_view.toggle_word_highlights();
    s.status = format!(
        "Word highlights: {}",
        if s.diff_view.options.word_highlights {
            "on"
        } else {
            "off"
        }
    );
}

const fn primary_key(key: ChordKey) -> Chord {
    Chord::new(key).with(ChordMod::Primary)
}

/// Diff presentation commands registered in the shell's command registry.
pub fn commands() -> Vec<Command> {
    vec![
        Command {
            id: "diff.mode_toggle",
            title: "Toggle side-by-side diff",
            category: "Diff",
            chord: primary_key(ChordKey::Char('d')),
            run: on_mode_toggle,
        },
        Command {
            id: "diff.toggle_whitespace",
            title: "Toggle whitespace display",
            category: "Diff",
            chord: primary_key(ChordKey::Char('w')).with(ChordMod::Shift),
            run: on_whitespace_toggle,
        },
        Command {
            id: "diff.toggle_crlf",
            title: "Toggle CRLF markers",
            category: "Diff",
            chord: primary_key(ChordKey::Char('m')).with(ChordMod::Shift),
            run: on_crlf_toggle,
        },
        Command {
            id: "diff.toggle_syntax",
            title: "Toggle syntax highlighting",
            category: "Diff",
            chord: primary_key(ChordKey::Char('s')).with(ChordMod::Shift),
            run: on_syntax_toggle,
        },
        Command {
            id: "diff.toggle_words",
            title: "Toggle word highlights",
            category: "Diff",
            chord: primary_key(ChordKey::Char('e')).with(ChordMod::Shift),
            run: on_word_toggle,
        },
    ]
}

/// Renders the shared diff viewer into the shell's main pane.
pub fn view(s: &State, _: &mut Cx<State>) -> El {
    let p = s.theme.paint();
    let opts = &s.diff_view.options;
    let control = |key, label, active, run| toggle_button(key, label, active, run, &p);
    let controls = row()
        .key("diff-controls")
        .role("toolbar")
        .label("Diff viewer controls")
        .w_full()
        .h(30.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(control(
            "diff-mode-toggle",
            opts.mode.label(),
            true,
            on_mode_toggle,
        ))
        .child(control(
            "diff-whitespace-toggle",
            "Whitespace",
            opts.show_whitespace,
            on_whitespace_toggle,
        ))
        .child(control(
            "diff-crlf-toggle",
            "CRLF",
            opts.crlf == CrlfDisplay::Show,
            on_crlf_toggle,
        ))
        .child(control(
            "diff-syntax-toggle",
            "Syntax",
            opts.syntax_highlighting,
            on_syntax_toggle,
        ))
        .child(control(
            "diff-word-toggle",
            "Word diff",
            opts.word_highlights,
            on_word_toggle,
        ))
        .child(el().grow(1.0));
    // Keep annotation/move counts on their own compact line so the toolbar stays within the
    // main pane even at 640x480 with the sidebar open.
    let meta = row()
        .key("diff-meta")
        .w_full()
        .h(18.0)
        .px(space::S2)
        .items_center()
        .fill(p.card)
        .border(1.0, p.separator)
        .child(
            text(format!(
                "{} annotations · {} moves",
                s.diff_view.annotations.len(),
                s.diff_view.moves.len()
            ))
            .key("diff-annotation-count")
            .font(type_::MONO_CAPTION)
            .color(p.text_secondary),
        );

    let viewport = col()
        .key("diff-viewport")
        .role("region")
        .label(if opts.mode == DiffMode::Unified {
            "Unified diff"
        } else {
            "Side-by-side diff"
        })
        .focusable(true)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .key("diff-rows")
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_rows(
                    s.diff_view.row_count(),
                    ROW_HEIGHT,
                    |_s: &State, i| Cow::Owned(format!("diff-line-{i}")),
                    |s: &State, i| render_row(s, i),
                ),
        );
    // The Focus pane is a keyboard column of its own (#125); show the focus ring only there so
    // existing Changes/Review captures stay visually unchanged.
    let viewport = if s.view == crate::shell::ViewId::Focus {
        crate::theme::focus_ring(viewport, &p)
    } else {
        viewport
    };
    col()
        .key("diff-viewer")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(controls)
        .child(meta)
        .child(viewport)
}

fn render_row(s: &State, i: usize) -> El {
    let tokens = s.theme.tokens();
    let p = s.theme.paint();
    let active_syntax = crate::contrast::syntax_theme_for_state(&s.theme);
    let remap =
        |spans: &Rc<[ColorSpan]>| syntax::remap_spans(spans, &s.diff_view.theme, &active_syntax);
    let high_contrast = tokens.is_high_contrast();
    let opts = &s.diff_view.options;
    let Some(diff_row) = s.diff_view.row(i) else {
        return row().h(ROW_HEIGHT);
    };
    let anchor = diff_row.anchor().clone();
    let marker = s.diff_view.annotation_marker(&anchor);
    let selected = s
        .diff_view
        .selected_anchor()
        .is_some_and(|a| a.same_target(&anchor));
    let line_fill = match diff_row.row_sign() {
        Some('+') => p.diff_add_bg,
        Some('-') => p.diff_remove_bg,
        _ => Color::TRANSPARENT,
    };
    let fill = if selected {
        p.accent_selection_bg
    } else if marker.is_some() {
        p.accent_subtle
    } else {
        line_fill
    };
    let base = row()
        .h(ROW_HEIGHT)
        .w_full()
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(fill)
        .border(
            1.0,
            if selected {
                p.accent_selection_border
            } else {
                Color::TRANSPARENT
            },
        )
        .role("row")
        .label(format!("Diff row {i}"))
        .on_press(move |st: &mut State, _: &mut Tx| st.diff_view.select_anchor(anchor.clone()));

    match diff_row {
        DiffRow::FileHeader {
            path,
            status,
            badge,
            additions,
            deletions,
            ..
        } => {
            let mut r = base.fill(p.card).border(1.0, p.card_border).child(
                text(format!("{status}: {path}"))
                    .font(type_::LABEL)
                    .color(p.text),
            );
            if let Some(badge) = badge {
                r = r.child(
                    text(badge.as_str())
                        .key(format!("diff-move-{i}"))
                        .font(type_::MONO_CAPTION)
                        .color(p.accent),
                );
            }
            r.child(el().grow(1.0)).child(
                text(format!("+{additions} -{deletions}"))
                    .font(type_::MONO_CAPTION)
                    .color(p.diff_add_text),
            )
        }
        DiffRow::HunkHeader { hunk, header, .. } => {
            let active = hunk.hunk_index == s.diff_view.selected_hunk();
            let reviewed = s.diff_view.is_hunk_reviewed(&hunk.path, hunk.hunk_index);
            base.fill(if active {
                p.diff_hunk_header_bg
            } else {
                p.control
            })
            .border(1.0, p.separator)
            .child(
                text(if reviewed { "[✓]" } else { "   " })
                    .key(format!("diff-reviewed-{i}"))
                    .role("label")
                    .label(if reviewed {
                        "Hunk reviewed"
                    } else {
                        "Hunk unreviewed"
                    })
                    .font(type_::MONO_CAPTION)
                    .color(if reviewed {
                        p.success
                    } else {
                        p.text_secondary
                    }),
            )
            .child(
                text(header.as_str())
                    .font(type_::MONO_CAPTION)
                    .color(if active {
                        p.diff_hunk_header_text
                    } else {
                        p.text_secondary
                    }),
            )
        }
        DiffRow::Unified {
            old_line,
            new_line,
            sign,
            display,
            spans,
            highlights,
            anchor: _,
        } => {
            let color = match sign {
                '+' => p.diff_add_text,
                '-' => p.diff_remove_text,
                _ => p.diff_context_text,
            };
            // Non-color cues: explicit sign glyph and High Contrast hatching in the gutter
            // (#140), plus opaque fill + outline ring for changed words.
            let gutter =
                crate::contrast::diff_gutter(*sign, *old_line, *new_line, marker, high_contrast);
            let mut text_el = text(display.as_str())
                .font(type_::MONO_CAPTION)
                .color(color);
            if opts.syntax_highlighting {
                text_el = text_el.color_spans_shared(remap(spans));
            }
            for &(start, end) in highlights {
                if let Some(highlight) =
                    crate::contrast::word_highlight(&tokens, start as usize..end as usize, *sign)
                {
                    text_el = text_el.text_highlight(highlight);
                }
            }
            base.child(
                text(gutter)
                    .key(format!("diff-gutter-{i}"))
                    .font(type_::MONO_CAPTION)
                    .color(p.text_secondary),
            )
            .child(text_el.truncate_fade().key(format!("diff-code-{i}")))
        }
        DiffRow::SideBySide { left, right, .. } => {
            let cell = |cell: Option<&DiffCell>, key: String| -> El {
                let mut c = col().key(key).w(0.5).grow(1.0).min_h(0.0).px(space::S1);
                if let Some(cell) = cell {
                    let color = match cell.sign {
                        '+' => p.diff_add_text,
                        '-' => p.diff_remove_text,
                        _ => p.diff_context_text,
                    };
                    let gutter = crate::contrast::diff_gutter(
                        cell.sign,
                        Some(cell.line),
                        None,
                        None,
                        high_contrast,
                    );
                    let mut text_el = text(cell.display.as_str())
                        .font(type_::MONO_CAPTION)
                        .color(color);
                    if opts.syntax_highlighting {
                        text_el = text_el.color_spans_shared(remap(&cell.spans));
                    }
                    for &(start, end) in &cell.highlights {
                        if let Some(highlight) = crate::contrast::word_highlight(
                            &tokens,
                            start as usize..end as usize,
                            cell.sign,
                        ) {
                            text_el = text_el.text_highlight(highlight);
                        }
                    }
                    c = c
                        .fill(match cell.sign {
                            '+' => p.diff_add_bg,
                            '-' => p.diff_remove_bg,
                            _ => Color::TRANSPARENT,
                        })
                        .child(
                            row()
                                .gap(space::S2)
                                .min_w(0.0)
                                .child(
                                    text(gutter)
                                        .font(type_::MONO_CAPTION)
                                        .color(p.text_secondary),
                                )
                                .child(text_el.truncate_fade()),
                        );
                }
                c
            };
            base.child(
                el().w(46.0).child(
                    text(marker.unwrap_or(" "))
                        .font(type_::MONO_CAPTION)
                        .color(p.warning),
                ),
            )
            .child(cell(left.as_deref(), format!("diff-left-{i}")))
            .child(el().w(1.0).fill(p.separator))
            .child(cell(right.as_deref(), format!("diff-right-{i}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_core::{BinaryDiff, LineRange, Rename};

    fn hunk(raw: &[(LineKind, &str)]) -> Hunk {
        Hunk::from_parts(1, 1, Some("@@ -1,2 +1,2 @@".to_owned()), raw)
    }

    fn file(path: &str, status: FileStatus, hunks: Vec<Hunk>) -> FileDiff {
        FileDiff {
            path: path.to_owned(),
            status,
            old_mode: None,
            new_mode: None,
            rename: None,
            binary: None,
            hunks,
            mode_change_only: false,
        }
    }

    #[test]
    fn unified_and_side_by_side_rows_cover_all_lines() {
        let diff = Diff {
            files: vec![file(
                "src/main.rs",
                FileStatus::Modified,
                vec![hunk(&[
                    (LineKind::Context, "fn main() {}"),
                    (LineKind::Removed, "    let x = 1;"),
                    (LineKind::Added, "    let x = 2;"),
                ])],
            )],
            truncated: false,
        };
        let mut view = DiffViewerState::new(diff);
        assert_eq!(view.options.mode, DiffMode::Unified);
        assert_eq!(view.row_count(), 5); // file header, hunk header, 3 lines
        assert!(matches!(
            view.row(2),
            Some(DiffRow::Unified { sign: ' ', .. })
        ));
        assert!(matches!(
            view.row(3),
            Some(DiffRow::Unified { sign: '-', .. })
        ));
        assert!(matches!(
            view.row(4),
            Some(DiffRow::Unified { sign: '+', .. })
        ));

        view.toggle_mode();
        assert_eq!(view.options.mode, DiffMode::SideBySide);
        assert_eq!(view.row_count(), 4); // file header, hunk header, 2 paired rows
        let Some(DiffRow::SideBySide { left, right, .. }) = view.row(3) else {
            panic!("expected side-by-side row");
        };
        assert_eq!(left.as_ref().unwrap().sign, '-');
        assert_eq!(right.as_ref().unwrap().sign, '+');
        assert!(!left.as_ref().unwrap().highlights.is_empty());
        assert!(!right.as_ref().unwrap().highlights.is_empty());
    }

    #[test]
    fn syntax_word_whitespace_and_crlf_toggles_change_rows() {
        let diff = Diff {
            files: vec![file(
                "src/main.rs",
                FileStatus::Modified,
                vec![hunk(&[
                    (LineKind::Removed, "pub fn go() -> u32 {\r"),
                    (LineKind::Added, "pub fn go() -> i32 {\r"),
                ])],
            )],
            truncated: false,
        };
        let mut view = DiffViewerState::new(diff);
        let Some(DiffRow::Unified {
            spans,
            highlights,
            display,
            ..
        }) = view.row(2)
        else {
            panic!("expected unified row");
        };
        assert!(!spans.is_empty(), "rust syntax spans expected");
        assert!(!highlights.is_empty(), "word-level highlight expected");
        assert!(!display.contains('\r'));

        view.toggle_syntax();
        assert!(matches!(view.row(2), Some(DiffRow::Unified { spans, .. }) if spans.is_empty()));
        view.toggle_word_highlights();
        assert!(
            matches!(view.row(2), Some(DiffRow::Unified { highlights, .. }) if highlights.is_empty())
        );
        view.toggle_crlf();
        assert!(
            matches!(view.row(2), Some(DiffRow::Unified { display, .. }) if display.contains("␍␊"))
        );
        view.toggle_whitespace();
        assert!(
            matches!(view.row(2), Some(DiffRow::Unified { display, .. }) if display.contains('·'))
        );
    }

    #[test]
    fn annotations_attach_to_line_anchors() {
        let diff = Diff {
            files: vec![file(
                "src/lib.rs",
                FileStatus::Modified,
                vec![hunk(&[(LineKind::Added, "pub fn x() {}")])],
            )],
            truncated: false,
        };
        let mut view = DiffViewerState::new(diff);
        let anchor = view.row(2).unwrap().anchor().clone();
        view.annotate(Annotation {
            anchor: anchor.clone(),
            kind: AnnotationKind::Comment,
            label: "Reviewer note".to_owned(),
        });
        view.annotate(Annotation {
            anchor: anchor.clone(),
            kind: AnnotationKind::Flag,
            label: "Possible secret".to_owned(),
        });
        assert_eq!(view.annotations_at(&anchor).len(), 2);
        assert_eq!(view.annotation_marker(&anchor), Some("[C/F]"));
        assert_eq!(anchor.key(), "src/lib.rs:new:0:1");
    }

    #[test]
    fn detects_rename_metadata_and_content_moves() {
        let renamed = FileDiff {
            path: "src/new.rs".to_owned(),
            status: FileStatus::Renamed,
            rename: Some(Rename {
                from: "src/old.rs".to_owned(),
                to: "src/new.rs".to_owned(),
                similarity: Some(92),
            }),
            ..file(
                "src/new.rs",
                FileStatus::Renamed,
                vec![hunk(&[(LineKind::Context, "same")])],
            )
        };
        let deleted = file(
            "src/deleted.rs",
            FileStatus::Deleted,
            vec![Hunk::from_parts(
                1,
                1,
                None,
                &[
                    (LineKind::Removed, "line a"),
                    (LineKind::Removed, "line b"),
                    (LineKind::Removed, "line c"),
                    (LineKind::Removed, "line d"),
                ],
            )],
        );
        let added = file(
            "src/moved.rs",
            FileStatus::Added,
            vec![Hunk::from_parts(
                1,
                1,
                None,
                &[
                    (LineKind::Added, "line a"),
                    (LineKind::Added, "line b"),
                    (LineKind::Added, "line c"),
                    (LineKind::Added, "line d"),
                ],
            )],
        );
        let diff = Diff {
            files: vec![renamed, deleted, added],
            truncated: false,
        };
        let moves = detect_moves(&diff);
        assert!(
            moves
                .iter()
                .any(|m| m.kind == MoveKind::RenameMetadata && m.from == "src/old.rs")
        );
        let moved = moves
            .iter()
            .find(|m| m.kind == MoveKind::ContentMove)
            .expect("content move detected");
        assert_eq!(moved.from, "src/deleted.rs");
        assert_eq!(moved.to, "src/moved.rs");
        assert_eq!(moved.similarity, 100);

        let view = DiffViewerState::new(diff);
        assert_eq!(view.moves.len(), 2);
        assert!(view.rows.iter().any(
            |r| matches!(r, DiffRow::FileHeader { badge: Some(b), .. } if b.contains("moved from"))
        ));
    }

    #[test]
    fn preserves_binary_and_empty_diffs() {
        let mut binary = file("blob.bin", FileStatus::Modified, Vec::new());
        binary.binary = Some(BinaryDiff {
            old_size: Some(4),
            new_size: Some(8),
            content_differs: true,
        });
        let mut view = DiffViewerState::new(Diff {
            files: vec![binary],
            truncated: false,
        });
        assert_eq!(view.row_count(), 1);
        assert!(view.hunks().is_empty());
        view.select_hunk(3);
        assert_eq!(view.selected_hunk(), 0);
    }

    #[test]
    fn legacy_synthetic_diff_builds_2000_virtual_rows() {
        let state = State::new(2_000);
        assert_eq!(state.diff_view.row_count(), 2_000);
        assert_eq!(state.diff_view.hunks().len(), 20);
        let mut view = state.diff_view.clone();
        view.select_hunk(2);
        assert_eq!(view.selected_hunk(), 2);
        assert_eq!(LineRange::new(1, 0).count, 0);
    }
}
