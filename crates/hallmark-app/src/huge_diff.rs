//! Huge-diff streaming model and fixed-height virtualized Rune viewport (#63).
//!
//! A 100k+ line (or multi-hundred-MB) diff must never be turned into a `Vec<DiffRow>` or scanned
//! in the frame loop. This module keeps three strict bounds:
//!
//! * **Streaming index**: [`HugeDiffBuilder`] implements gix's
//!   [`gix::diff::blob::unified_diff::ConsumeHunk`] and writes unified-diff bytes to a spool file
//!   hunk-by-hunk, recording only per-file/per-hunk metadata and one byte offset per row
//!   ([`MAX_INDEX_BYTES_PER_ROW`]).
//! * **Byte-range lazy loading**: [`HugeDiffSource::Spooled`] reads only the byte range covering
//!   the currently visible window (plus overscan) from disk; [`HugeDiffSource::Generated`] derives
//!   fixed-width rows analytically in O(row length) with O(1) source memory.
//! * **Bounded window + lazy highlighting**: [`HugeDiffWindow`] caches at most [`WINDOW_ROWS`] /
//!   [`MAX_WINDOW_BYTES`] decoded rows, and syntax spans are computed only for rows that Rune
//!   actually mounts ([`MAX_MOUNTED_ROWS`]).
//!
//! ## Targets
//!
//! | Metric | Target |
//! |---|---|
//! | Frame time (window load + row build) | <= [`FRAME_BUDGET`] (16 ms, 60 fps) |
//! | Mounted virtual rows | <= [`MAX_MOUNTED_ROWS`] at 640 pt height |
//! | Index memory | <= [`MAX_INDEX_BYTES_PER_ROW`] per row |
//! | Cache memory | <= [`MAX_WINDOW_BYTES`] |
//!
//! See `docs/performance.md` for the benchmark suite and CI regression gate.

#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gix::diff::blob::unified_diff::{ConsumeHunk, ContextSize, DiffLineKind, HunkHeader};
use rune::tok::{space, type_};
use rune::{ColorSpan, Cx, El, GrowthSpec, ScrollSpec, Tx, col, el, row, text};

use crate::State;
use crate::syntax::{self, SyntaxTheme};
use crate::theme::PaintTokens;

/// Fixed height of every virtual row in logical points.
pub const ROW_HEIGHT: f32 = 20.0;
/// Rows loaded beyond the visible window on each side for cache locality.
pub const OVERSCAN_ROWS: usize = 8;
/// Virtual overscan in multiples of viewport height (~7 rows each side at 640 pt / 20 pt).
/// Rune's `virtual_overscan` takes viewport multiples, not row counts.
const OVERSCAN_VIEWPORTS: f32 = 0.25;
const OVERSCAN_EDGE: f32 = 0.15;
/// Hard cap on rows mounted in one frame at the reference 640 pt viewport.
pub const MAX_MOUNTED_ROWS: usize = 128;
/// Maximum number of decoded rows held in the lazy window cache.
pub const WINDOW_ROWS: usize = 256;
/// Maximum bytes of decoded row text held in the window cache (1 MiB).
pub const MAX_WINDOW_BYTES: usize = 1 << 20;
/// Memory budget for the compact file/hunk/offset index, per row.
pub const MAX_INDEX_BYTES_PER_ROW: usize = 24;
/// Frame-time target for loading one window and building mounted rows (60 fps budget).
pub const FRAME_BUDGET: Duration = Duration::from_millis(16);
/// Minimum row count that qualifies as a "huge" diff for #63.
pub const MIN_HUGE_DIFF_LINES: usize = 100_000;
/// Fixed byte width of generated rows, so byte ranges are analytic (O(1) index memory).
pub const GENERATED_ROW_BYTES: usize = 64;
/// Reference viewport height used to derive [`MAX_MOUNTED_ROWS`].
const REFERENCE_VIEWPORT_HEIGHT: f32 = 640.0;
/// Hunk interval in generated diffs.
const GENERATED_HUNK_STRIDE: usize = 100;
/// File interval in generated diffs.
const GENERATED_FILE_STRIDE: usize = 10_000;

/// Compact metadata for one file in a huge diff.
#[derive(Clone, Debug)]
pub struct HugeDiffFile {
    pub path: String,
    pub status: &'static str,
    pub first_row: usize,
    pub row_count: usize,
    pub hunks: usize,
    pub additions: u64,
    pub deletions: u64,
}

/// Compact metadata for one hunk in a huge diff.
#[derive(Clone, Debug)]
pub struct HugeDiffHunk {
    pub file: usize,
    pub header: String,
    pub first_row: usize,
    pub row_count: usize,
}

/// Metrics used by unit tests, headless E2E assertions and benchmarks.
#[derive(Clone, Debug, Default)]
pub struct HugeDiffStats {
    pub window_loads: u64,
    pub cache_hits: u64,
    pub byte_ranges_read: u64,
    pub bytes_loaded: usize,
    pub highlighted_rows: u64,
    pub last_window_load: Duration,
}

/// One decoded row from the bounded window cache.
#[derive(Clone, Debug)]
pub struct HugeDiffRow {
    pub sign: char,
    pub old_line: Option<u64>,
    pub new_line: Option<u64>,
    pub display: String,
}

/// Bounded cache of decoded rows and lazily computed syntax highlighting.
#[derive(Debug)]
struct HugeDiffWindow {
    start: usize,
    rows: VecDeque<HugeDiffRow>,
    bytes: usize,
    highlights: HashMap<usize, Rc<[ColorSpan]>>,
    highlight_bytes: usize,
}

impl HugeDiffWindow {
    fn new() -> Self {
        Self {
            start: 0,
            rows: VecDeque::with_capacity(WINDOW_ROWS),
            bytes: 0,
            highlights: HashMap::new(),
            highlight_bytes: 0,
        }
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.bytes = 0;
        self.highlights.clear();
        self.highlight_bytes = 0;
    }

    fn contains(&self, index: usize) -> bool {
        index >= self.start && self.rows.get(index - self.start).is_some()
    }

    fn cache_bytes(&self) -> usize {
        self.bytes + self.highlight_bytes
    }
}

/// Storage backing a huge diff.
#[derive(Debug)]
enum HugeDiffSource {
    /// Deterministic fixed-width generated diff: rows are derived on demand in O(row length).
    Generated { line_count: usize },
    /// Unified diff spooled to disk, read only in bounded byte ranges.
    Spooled {
        /// Byte start of every row, so a window maps to one contiguous byte range.
        offsets: Vec<u64>,
        /// Total length of the spool file.
        len: u64,
        handle: RefCell<File>,
        path: PathBuf,
    },
}

/// Streaming index + bounded window over a huge diff.
#[derive(Debug)]
pub struct HugeDiffModel {
    source: HugeDiffSource,
    files: Vec<HugeDiffFile>,
    hunks: Vec<HugeDiffHunk>,
    window: RefCell<HugeDiffWindow>,
    stats: RefCell<HugeDiffStats>,
    theme: SyntaxTheme,
    selected_hunk: Cell<usize>,
}

impl HugeDiffModel {
    /// Syntax palette used when cached row highlights were computed.
    #[must_use]
    pub fn syntax_theme(&self) -> &SyntaxTheme {
        &self.theme
    }

    /// Total number of virtual rows.
    pub fn row_count(&self) -> usize {
        match &self.source {
            HugeDiffSource::Generated { line_count } => *line_count,
            HugeDiffSource::Spooled { offsets, .. } => offsets.len(),
        }
    }

    /// Number of files in the jump index.
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Number of hunks in the jump index.
    pub fn hunk_count(&self) -> usize {
        self.hunks.len()
    }

    pub fn files(&self) -> &[HugeDiffFile] {
        &self.files
    }

    pub fn hunks(&self) -> &[HugeDiffHunk] {
        &self.hunks
    }

    pub fn stats(&self) -> HugeDiffStats {
        self.stats.borrow().clone()
    }

    /// Currently selected hunk used by the jump index.
    pub fn selected_hunk(&self) -> usize {
        self.selected_hunk.get()
    }

    /// Selects a hunk by index, clamped to the available hunks.
    pub fn select_hunk(&self, index: usize) {
        if !self.hunks.is_empty() {
            self.selected_hunk.set(index.min(self.hunks.len() - 1));
        }
    }

    /// Byte offset range of `index` in the underlying source, when byte-addressable.
    pub fn byte_range(&self, index: usize) -> Option<(u64, u64)> {
        if index >= self.row_count() {
            return None;
        }
        match &self.source {
            HugeDiffSource::Generated { .. } => Some((
                (index as u64) * GENERATED_ROW_BYTES as u64,
                GENERATED_ROW_BYTES as u64,
            )),
            HugeDiffSource::Spooled { offsets, len, .. } => Some((
                offsets[index],
                offsets.get(index + 1).copied().unwrap_or(*len) - offsets[index],
            )),
        }
    }

    /// Index of the file containing `row`, via binary search over the compact file index.
    pub fn file_at_row(&self, row: usize) -> Option<usize> {
        let idx = self.files.partition_point(|f| f.first_row <= row);
        idx.checked_sub(1)
    }

    /// Index of the hunk containing `row`, via binary search over the compact hunk index.
    pub fn hunk_at_row(&self, row: usize) -> Option<usize> {
        let idx = self.hunks.partition_point(|h| h.first_row <= row);
        idx.checked_sub(1)
    }

    /// First row of file `index`, for jump navigation.
    pub fn jump_to_file(&self, index: usize) -> Option<usize> {
        self.files.get(index).map(|f| f.first_row)
    }

    /// First row of hunk `index`, for jump navigation.
    pub fn jump_to_hunk(&self, index: usize) -> Option<usize> {
        self.hunks.get(index).map(|h| h.first_row)
    }

    /// Returns one row, loading at most [`WINDOW_ROWS`] via a single bounded byte-range read when
    /// the visible window moves. Never scans the full diff.
    pub fn row(&self, index: usize) -> Option<HugeDiffRow> {
        if index >= self.row_count() {
            return None;
        }
        {
            let window = self.window.borrow();
            if window.contains(index) {
                self.stats.borrow_mut().cache_hits += 1;
                return window.rows.get(index - window.start).cloned();
            }
        }
        let started = Instant::now();
        let start = index
            .saturating_sub(OVERSCAN_ROWS)
            .min(self.row_count().saturating_sub(1));
        let end = (start + WINDOW_ROWS).min(self.row_count());
        let raw = self.load_range(start, end);
        let mut window = self.window.borrow_mut();
        window.clear();
        window.start = start;
        window.bytes = 0;
        for (offset, line) in raw.iter().enumerate() {
            let decoded = decode_row(start + offset, line);
            window.bytes += decoded.display.len() + std::mem::size_of::<HugeDiffRow>();
            window.rows.push_back(decoded);
        }
        let mut stats = self.stats.borrow_mut();
        stats.window_loads += 1;
        stats.bytes_loaded += raw
            .iter()
            .map(|s| s.len())
            .sum::<usize>()
            .min(MAX_WINDOW_BYTES);
        stats.last_window_load = started.elapsed();
        window.rows.get(index - start).cloned()
    }

    /// Syntax spans for a row in the current window, computed on first use only.
    pub fn spans(&self, index: usize) -> Rc<[ColorSpan]> {
        let mut window = self.window.borrow_mut();
        if let Some(spans) = window.highlights.get(&index) {
            return Rc::clone(spans);
        }
        let Some(row) = index
            .checked_sub(window.start)
            .and_then(|offset| window.rows.get(offset))
        else {
            return Rc::from([]);
        };
        let lang = self
            .file_at_row(index)
            .and_then(|f| self.files.get(f))
            .map_or("rs", |f| f.path.as_str());
        let spans: Rc<[ColorSpan]> = syntax::highlight_line(&row.display, lang, &self.theme);
        window.highlight_bytes += spans.len() * std::mem::size_of::<ColorSpan>();
        window.highlights.insert(index, Rc::clone(&spans));
        self.stats.borrow_mut().highlighted_rows += 1;
        spans
    }

    /// Compact index size in bytes (excluding the spool file on disk).
    pub fn index_bytes(&self) -> usize {
        let files = self.files.len() * std::mem::size_of::<HugeDiffFile>()
            + self
                .files
                .iter()
                .map(|f| f.path.len() + f.header_bytes())
                .sum::<usize>();
        let hunks = self.hunks.len() * std::mem::size_of::<HugeDiffHunk>()
            + self.hunks.iter().map(|h| h.header.len()).sum::<usize>();
        let offsets = match &self.source {
            HugeDiffSource::Generated { .. } => 0,
            HugeDiffSource::Spooled { offsets, .. } => offsets.len() * std::mem::size_of::<u64>(),
        };
        files + hunks + offsets
    }

    /// Bytes held in RAM (compact index + bounded row/highlight cache).
    pub fn memory_bytes(&self) -> usize {
        self.index_bytes() + self.window.borrow().cache_bytes()
    }

    /// Asserts the documented frame-time and memory targets.
    pub fn within_targets(&self, window_load: Duration) -> bool {
        let mounted = (REFERENCE_VIEWPORT_HEIGHT / ROW_HEIGHT).ceil() as usize + 2 * OVERSCAN_ROWS;
        let index_budget = self.row_count() * MAX_INDEX_BYTES_PER_ROW;
        mounted <= MAX_MOUNTED_ROWS
            && self.window.borrow().rows.len() <= WINDOW_ROWS
            && self.window.borrow().cache_bytes() <= MAX_WINDOW_BYTES
            && self.index_bytes() <= index_budget
            && window_load <= FRAME_BUDGET
    }

    fn load_range(&self, start: usize, end: usize) -> Vec<String> {
        let mut stats = self.stats.borrow_mut();
        stats.byte_ranges_read += 1;
        drop(stats);
        match &self.source {
            HugeDiffSource::Generated { .. } => (start..end).map(generated_row).collect(),
            HugeDiffSource::Spooled {
                offsets,
                len,
                handle,
                path,
            } => {
                let begin = offsets[start];
                let stop = offsets.get(end).copied().unwrap_or(*len).min(*len);
                let mut buf = vec![0_u8; (stop - begin) as usize];
                let mut file = handle.borrow_mut();
                file.seek(SeekFrom::Start(begin))
                    .unwrap_or_else(|e| panic!("seek {}: {e}", path.display()));
                file.read_exact(&mut buf).unwrap_or_else(|e| {
                    panic!("read byte range {begin}..{stop} of {}: {e}", path.display())
                });
                split_spooled_lines(&buf)
                    .into_iter()
                    .map(|slice| String::from_utf8_lossy(slice).into_owned())
                    .collect()
            }
        }
    }
}

impl HugeDiffFile {
    fn header_bytes(&self) -> usize {
        16 + self.status.len()
    }
}

/// Deterministic fixed-width generated row (exactly [`GENERATED_ROW_BYTES`] bytes).
fn generated_row(index: usize) -> String {
    let num = index % 100_000;
    let raw = if index.is_multiple_of(GENERATED_HUNK_STRIDE) {
        format!("@@ -{num:05},100 +{num:05},100 @@ synthetic huge diff")
    } else {
        let sign = match index % 7 {
            0 | 1 => '+',
            2 | 3 => '-',
            _ => ' ',
        };
        format!("{sign}{num:05}  fn review_change_{num:05}() -> Result<Diff, Error> {{}}")
    };
    let mut line = String::with_capacity(GENERATED_ROW_BYTES);
    line.push_str(&raw[..raw.len().min(GENERATED_ROW_BYTES - 1)]);
    while line.len() < GENERATED_ROW_BYTES - 1 {
        line.push(' ');
    }
    line.push('\n');
    debug_assert_eq!(line.len(), GENERATED_ROW_BYTES);
    line
}

/// Builds an O(1)-source-memory huge diff with a compact file/hunk jump index.
pub fn generated(line_count: usize) -> HugeDiffModel {
    let mut files = Vec::new();
    let mut hunks = Vec::new();
    let mut file_index = 0_usize;
    for i in 0..line_count {
        if i.is_multiple_of(GENERATED_FILE_STRIDE) {
            let path = format!("generated/file_{file_index:04}.rs");
            files.push(HugeDiffFile {
                path,
                status: "modified",
                first_row: i,
                row_count: 0,
                hunks: 0,
                additions: 0,
                deletions: 0,
            });
            file_index += 1;
        }
        let file_index = files.len() - 1;
        let file = &mut files[file_index];
        file.row_count += 1;
        if i.is_multiple_of(GENERATED_HUNK_STRIDE) {
            hunks.push(HugeDiffHunk {
                file: file_index,
                header: generated_row(i).trim_end().to_owned(),
                first_row: i,
                row_count: 0,
            });
            let hunk_index = hunks.len() - 1;
            let hunk = &mut hunks[hunk_index];
            let file_index = hunk.file;
            let file = &mut files[file_index];
            file.hunks += 1;
            hunk.row_count += 1;
        } else if let Some(hunk) = hunks.last_mut() {
            hunk.row_count += 1;
            let sign = generated_row(i).chars().next().unwrap_or(' ');
            if sign == '+' {
                files[hunk.file].additions += 1;
            } else if sign == '-' {
                files[hunk.file].deletions += 1;
            }
        }
    }
    HugeDiffModel {
        source: HugeDiffSource::Generated { line_count },
        files,
        hunks,
        window: RefCell::new(HugeDiffWindow::new()),
        stats: RefCell::new(HugeDiffStats::default()),
        theme: SyntaxTheme::default(),
        selected_hunk: Cell::new(0),
    }
}

/// Streaming builder that writes unified-diff rows to a spool file and records a compact index.
///
/// Only one row's bytes and one offset per row live in memory; the full `Diff` / `Vec<DiffRow>`
/// is never materialized.
#[derive(Debug)]
pub struct HugeDiffBuilder {
    writer: BufWriter<File>,
    offsets: Vec<u64>,
    len: u64,
    files: Vec<HugeDiffFile>,
    hunks: Vec<HugeDiffHunk>,
    path: PathBuf,
}

impl HugeDiffBuilder {
    /// Creates a spool file at `path` for streaming diff ingestion.
    pub fn new(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = File::create(&path)?;
        Ok(Self {
            writer: BufWriter::with_capacity(64 * 1024, file),
            offsets: Vec::new(),
            len: 0,
            files: Vec::new(),
            hunks: Vec::new(),
            path,
        })
    }

    /// Starts a new file section in the jump index, writing its `diff --git` header row.
    pub fn begin_file(&mut self, path: &str, status: &'static str) -> io::Result<usize> {
        let first_row = self.offsets.len();
        let header = format!("diff --git a/{path} b/{path}\n");
        self.write_row(header.as_bytes())?;
        self.files.push(HugeDiffFile {
            path: path.to_owned(),
            status,
            first_row,
            row_count: 0,
            hunks: 0,
            additions: 0,
            deletions: 0,
        });
        Ok(self.files.len() - 1)
    }

    /// Begins one hunk from a raw header line, streaming it directly to the spool.
    pub fn begin_hunk(&mut self, header_line: &[u8]) -> io::Result<usize> {
        let Some(file) = self.files.len().checked_sub(1) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hunk before begin_file",
            ));
        };
        let first_row = self.offsets.len();
        self.write_row(header_line)?;
        let header_text = String::from_utf8_lossy(header_line).trim_end().to_owned();
        let hunk_index = self.hunks.len();
        self.hunks.push(HugeDiffHunk {
            file,
            header: header_text,
            first_row,
            row_count: 0,
        });
        self.files[file].hunks += 1;
        Ok(hunk_index)
    }

    /// Appends one gix hunk, streaming its header and lines directly to the spool.
    pub fn consume_hunk(
        &mut self,
        header: HunkHeader,
        lines: &[(DiffLineKind, &[u8])],
    ) -> io::Result<()> {
        let first_row = self.offsets.len();
        let header_text = format!("{header}\n");
        let hunk_index = self.begin_hunk(header_text.as_bytes())?;
        let file = self.hunks[hunk_index].file;
        for (kind, payload) in lines {
            let mut line = Vec::with_capacity(payload.len() + 2);
            line.push(kind.to_prefix() as u8);
            line.extend_from_slice(payload);
            if !payload.ends_with(b"\n") {
                line.push(b'\n');
            }
            self.write_row(&line)?;
            self.hunks[hunk_index].row_count += 1;
            match kind {
                DiffLineKind::Add => self.files[file].additions += 1,
                DiffLineKind::Remove => self.files[file].deletions += 1,
                DiffLineKind::Context => {}
            }
        }
        let rows = self.offsets.len() - first_row;
        self.files[file].row_count += rows;
        Ok(())
    }

    fn write_row(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.offsets.push(self.len);
        self.writer.write_all(bytes)?;
        self.len += bytes.len() as u64;
        Ok(())
    }

    /// Flushes the spool and returns the queryable model.
    pub fn finish(mut self) -> io::Result<HugeDiffModel> {
        self.writer.flush()?;
        // The spool was created write-only; reopen read-only for byte-range reads.
        let path = self.path.clone();
        drop(self.writer);
        let handle = File::open(&path)?;
        Ok(HugeDiffModel {
            source: HugeDiffSource::Spooled {
                offsets: self.offsets,
                len: self.len,
                handle: RefCell::new(handle),
                path: self.path,
            },
            files: self.files,
            hunks: self.hunks,
            window: RefCell::new(HugeDiffWindow::new()),
            stats: RefCell::new(HugeDiffStats::default()),
            theme: SyntaxTheme::default(),
            selected_hunk: Cell::new(0),
        })
    }
}

/// Adapter feeding gix's [`UnifiedDiff::consume`](gix::diff::blob::UnifiedDiff::consume)
/// callbacks directly into [`HugeDiffBuilder`].
pub struct GixHunkConsumer<'a> {
    pub builder: &'a mut HugeDiffBuilder,
}

impl ConsumeHunk for GixHunkConsumer<'_> {
    type Out = ();

    fn consume_hunk(
        &mut self,
        header: HunkHeader,
        lines: &[(DiffLineKind, &[u8])],
    ) -> io::Result<()> {
        self.builder.consume_hunk(header, lines)
    }

    fn finish(self) {}
}

/// Streams gix's computed blob diff into a spool-backed [`HugeDiffModel`].
///
/// Gix calls [`ConsumeHunk`] hunk-by-hunk; Hallmark never constructs a `hallmark_core::Diff`
/// with a `Vec` of every line.
pub fn from_gix_diff(
    path: &str,
    diff: &gix::diff::blob::Diff,
    input: &gix::diff::blob::InternedInput<&[u8]>,
    spool_path: impl AsRef<Path>,
) -> io::Result<HugeDiffModel> {
    let mut builder = HugeDiffBuilder::new(spool_path)?;
    builder.begin_file(path, "modified")?;
    let consumer = GixHunkConsumer {
        builder: &mut builder,
    };
    gix::diff::blob::UnifiedDiff::new(diff, input, consumer, ContextSize::symmetrical(3))
        .consume()?;
    builder.finish()
}

/// Streams raw unified-diff bytes into a spool-backed [`HugeDiffModel`] in a single pass.
///
/// Neither the input nor the row list is cloned into a `Vec<String>`; each line slice is written
/// straight to the spool file and only its byte offset is retained.
pub fn from_unified_bytes(data: &[u8], spool_path: impl AsRef<Path>) -> io::Result<HugeDiffModel> {
    let mut builder = HugeDiffBuilder::new(spool_path)?;
    let mut pos = 0_usize;
    while pos < data.len() {
        let end = data[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(data.len(), |offset| pos + offset + 1);
        let line = &data[pos..end];
        pos = end;
        if line.starts_with(b"diff --git ") {
            let text = String::from_utf8_lossy(line);
            let path = text
                .strip_prefix("diff --git a/")
                .and_then(|rest| rest.rsplit_once(" b/"))
                .map_or("unknown", |(_, dest)| dest.trim_end());
            let status = if line.starts_with(b"diff --git a/dev/null") {
                "added"
            } else {
                "modified"
            };
            builder.begin_file(path, status)?;
            continue;
        }
        if line.starts_with(b"@@ ") {
            builder.begin_hunk(line)?;
        } else if !builder.files.is_empty()
            && let Some(h) = builder.hunks.len().checked_sub(1)
        {
            let file = builder.hunks[h].file;
            builder.write_row(line)?;
            builder.hunks[h].row_count += 1;
            builder.files[file].row_count += 1;
            match line.first().copied().unwrap_or(b' ') {
                b'+' => builder.files[file].additions += 1,
                b'-' => builder.files[file].deletions += 1,
                _ => {}
            }
        }
    }
    builder.finish()
}

/// Splits a contiguous byte range into `\n`-terminated line slices without copying.
fn split_spooled_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, &b) in data.iter().enumerate() {
        if b == b'\n' {
            out.push(&data[start..=i]);
            start = i + 1;
        }
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    out
}

fn decode_row(index: usize, raw: &str) -> HugeDiffRow {
    let line = raw.trim_end_matches(['\r', '\n']);
    let (sign, body) = match line.as_bytes().first() {
        Some(b'+' | b'-' | b' ') => (line.chars().next().unwrap_or(' '), &line[1..]),
        _ => (' ', line),
    };
    let hunk = index / GENERATED_HUNK_STRIDE;
    let offset = index % GENERATED_HUNK_STRIDE;
    let old_line = (sign != '+').then_some((hunk * GENERATED_HUNK_STRIDE + offset) as u64);
    let new_line = (sign != '-').then_some((hunk * GENERATED_HUNK_STRIDE + offset) as u64);
    HugeDiffRow {
        sign,
        old_line,
        new_line,
        display: body.trim_end().to_owned(),
    }
}

fn jump_button(
    key: String,
    label: &'static str,
    target: Option<usize>,
    viewport_key: String,
    p: &PaintTokens,
) -> El {
    let enabled = target.is_some();
    row()
        .key(key)
        .role("button")
        .label(label)
        .h(22.0)
        .px(space::S2)
        .gap(space::S2)
        .center_y()
        .radius(p.radius_sm)
        .fill(if enabled { p.control } else { p.bg })
        .border(1.0, p.separator)
        .child(text(label).font(type_::MONO_CAPTION).color(if enabled {
            p.text
        } else {
            p.text_disabled
        }))
        .on_press(move |s: &mut State, tx: &mut Tx| {
            if let Some(row) = target {
                tx.scroll_to_instant(viewport_key.as_str(), 0.0, row as f32 * ROW_HEIGHT);
                s.status = format!("{label} → row {row}");
            }
        })
}

/// Renders the huge-diff viewport with a fixed-height virtualized row list, bounded overscan,
/// lazy syntax highlighting and a compact file/hunk jump index.
///
/// `key_prefix` lets the M7 Focus pane reuse the streaming viewer while keeping its element-tree
/// keys distinct from the standalone huge-diff view (#125).
pub fn view(s: &State, _: &mut Cx<State>) -> El {
    let Some(model) = &s.huge_diff else {
        return el();
    };
    view_model(s, model, "huge-diff")
}

/// Renders a specific [`HugeDiffModel`] with element keys derived from `key_prefix`.
pub fn view_model(s: &State, model: &HugeDiffModel, key_prefix: &str) -> El {
    let p = s.theme.paint();
    let viewport_key = format!("{key_prefix}-viewport");
    let stats = model.stats();
    let rows = model.row_count();
    let selected_hunk = model.selected_hunk();
    let hunk_jump = |delta: isize| -> Option<usize> {
        let next = (selected_hunk as isize + delta)
            .clamp(0, model.hunk_count().saturating_sub(1) as isize);
        model.jump_to_hunk(next as usize)
    };
    let compact = key_prefix == "focus-huge-diff";
    let mut jump_index = row()
        .key(format!("{key_prefix}-jump-index"))
        .role("toolbar")
        .label("File and hunk jump index")
        .w_full()
        .h(26.0)
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(p.header_bg)
        .border(1.0, p.separator)
        .child(jump_button(
            format!("{key_prefix}-jump-first"),
            "First",
            model.jump_to_hunk(0),
            viewport_key.clone(),
            &p,
        ))
        .child(jump_button(
            format!("{key_prefix}-jump-prev"),
            if compact { "Prev" } else { "Prev hunk" },
            hunk_jump(-1),
            viewport_key.clone(),
            &p,
        ))
        .child(jump_button(
            format!("{key_prefix}-jump-next"),
            if compact { "Next" } else { "Next hunk" },
            hunk_jump(1),
            viewport_key.clone(),
            &p,
        ))
        .child(jump_button(
            format!("{key_prefix}-jump-last"),
            "Last",
            model.jump_to_hunk(model.hunk_count().saturating_sub(1)),
            viewport_key.clone(),
            &p,
        ));
    // Compact, bounded file jump strip so the toolbar never overflows the Focus column.
    for index in 0..model.file_count().min(if compact { 2 } else { 3 }) {
        let target = model.jump_to_file(index);
        let Some(file) = model.files().get(index) else {
            continue;
        };
        let name = file.path.rsplit('/').next().unwrap_or(&file.path);
        let label = name.get(..10).unwrap_or(name).to_owned();
        let key = format!("{key_prefix}-jump-file-{index}");
        let scroll_target = viewport_key.clone();
        jump_index = jump_index.child(
            row()
                .key(key)
                .role("button")
                .label(label.as_str())
                .h(22.0)
                .px(space::S2)
                .center_y()
                .radius(p.radius_sm)
                .fill(p.control)
                .border(1.0, p.separator)
                .child(
                    text(label.as_str())
                        .font(type_::MONO_CAPTION)
                        .color(p.accent),
                )
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    if let Some(row) = target {
                        tx.scroll_to_instant(scroll_target.as_str(), 0.0, row as f32 * ROW_HEIGHT);
                        s.status = format!("Jump: {label} (row {row})");
                    }
                }),
        );
    }
    let meta = row()
        .key(format!("{key_prefix}-meta"))
        .w_full()
        .h(18.0)
        .px(space::S2)
        .items_center()
        .fill(p.card)
        .border(1.0, p.separator)
        .child(
            text(format!(
                "{} rows · {} files · {} hunks · {} KiB index · {} window loads",
                rows,
                model.file_count(),
                model.hunk_count(),
                model.index_bytes() / 1024,
                stats.window_loads
            ))
            .key(format!("{key_prefix}-stats"))
            .font(type_::MONO_CAPTION)
            .color(p.text_secondary),
        );

    let row_prefix = key_prefix.to_owned();
    let key_prefix_for_rows = key_prefix.to_owned();
    let viewport = col()
        .key(viewport_key.clone())
        .role("region")
        .label("Huge diff")
        .focusable(true)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .key(format!("{key_prefix}-rows"))
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_overscan(OVERSCAN_VIEWPORTS, OVERSCAN_EDGE)
                .virtual_rows(
                    rows,
                    ROW_HEIGHT,
                    move |_s: &State, i| Cow::Owned(format!("{row_prefix}-line-{i}")),
                    move |s: &State, i| {
                        render_row_for(
                            s,
                            active_model(s, &key_prefix_for_rows),
                            &key_prefix_for_rows,
                            i,
                        )
                    },
                ),
        );
    let viewport = if key_prefix == "focus-huge-diff" {
        crate::theme::focus_ring(viewport, &p)
    } else {
        viewport
    };

    col()
        .key(format!("{key_prefix}-viewer"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(jump_index)
        .child(meta)
        .child(viewport)
}

fn active_model(s: &State, key_prefix: &str) -> Option<&HugeDiffModel> {
    if key_prefix == "huge-diff" {
        s.huge_diff.as_ref()
    } else {
        s.focus_pane
            .huge_diff
            .as_ref()
            .or(s.huge_diff.as_ref())
    }
}

fn render_row_for(s: &State, model: Option<&HugeDiffModel>, key_prefix: &str, i: usize) -> El {
    let p = s.theme.paint();
    let Some(model) = model else {
        return row().h(ROW_HEIGHT);
    };
    let Some(decoded) = model.row(i) else {
        return row().h(ROW_HEIGHT);
    };
    let color = match decoded.sign {
        '+' => p.diff_add_text,
        '-' => p.diff_remove_text,
        _ => p.diff_context_text,
    };
    let fill = match decoded.sign {
        '+' => p.diff_add_bg,
        '-' => p.diff_remove_bg,
        _ => rune::Color::TRANSPARENT,
    };
    let gutter = format!(
        "{:>6} {:>6} {}",
        decoded.old_line.map_or(String::new(), |n| n.to_string()),
        decoded.new_line.map_or(String::new(), |n| n.to_string()),
        decoded.sign
    );
    let spans = syntax::remap_spans(
        &model.spans(i),
        model.syntax_theme(),
        &crate::contrast::syntax_theme_for_state(&s.theme),
    );
    let mut code = text(decoded.display.as_str())
        .font(type_::MONO_CAPTION)
        .color(color);
    if !spans.is_empty() {
        code = code.color_spans_shared(spans);
    }
    row()
        .key(format!("{key_prefix}-line-{i}"))
        .h(ROW_HEIGHT)
        .w_full()
        .px(space::S2)
        .gap(space::S2)
        .items_center()
        .fill(fill)
        .role("row")
        .label(format!("Huge diff row {i}"))
        .child(
            text(gutter)
                .key(format!("{key_prefix}-gutter-{i}"))
                .font(type_::MONO_CAPTION)
                .color(p.text_secondary),
        )
        .child(code.key(format!("{key_prefix}-code-{i}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless_runtime;
    use hallmark_test::headless::{HeadlessApp, InputScript, assert_png_diff, assert_png_size};
    use rune::Runtime;

    fn mounted_row_keys(rt: &Runtime<State>) -> Vec<usize> {
        let mut indices: Vec<usize> = rt
            .elements()
            .iter()
            .filter_map(|e| e.key.as_deref())
            .filter_map(|k| k.strip_prefix("huge-diff-line-"))
            .filter_map(|n| n.parse().ok())
            .collect();
        indices.sort_unstable();
        indices.dedup();
        indices
    }

    #[test]
    fn generated_huge_diff_has_bounded_index_and_analytic_byte_ranges() {
        let model = generated(MIN_HUGE_DIFF_LINES);
        assert_eq!(model.row_count(), MIN_HUGE_DIFF_LINES);
        assert_eq!(
            model.file_count(),
            MIN_HUGE_DIFF_LINES / GENERATED_FILE_STRIDE
        );
        assert_eq!(
            model.hunk_count(),
            MIN_HUGE_DIFF_LINES / GENERATED_HUNK_STRIDE
        );
        assert_eq!(generated_row(0).len(), GENERATED_ROW_BYTES);
        assert_eq!(generated_row(99_999).len(), GENERATED_ROW_BYTES);
        assert_eq!(model.byte_range(0), Some((0, GENERATED_ROW_BYTES as u64)));
        assert_eq!(
            model.byte_range(1000),
            Some((
                1000 * GENERATED_ROW_BYTES as u64,
                GENERATED_ROW_BYTES as u64
            ))
        );
        assert!(model.index_bytes() <= MIN_HUGE_DIFF_LINES * MAX_INDEX_BYTES_PER_ROW);
        assert_eq!(model.jump_to_file(2), Some(20_000));
        assert_eq!(model.jump_to_hunk(50), Some(5_000));
        assert_eq!(model.file_at_row(20_005), Some(2));
        assert_eq!(model.hunk_at_row(5_005), Some(50));
    }

    #[test]
    fn window_cache_is_bounded_and_lazy_across_deep_scrolls() {
        let model = generated(250_000);
        assert!(model.row(0).is_some());
        assert_eq!(model.stats().byte_ranges_read, 1);
        assert_eq!(
            model.stats().bytes_loaded,
            WINDOW_ROWS * GENERATED_ROW_BYTES
        );
        assert!(model.within_targets(model.stats().last_window_load));
        let spans = model.spans(0);
        assert!(!spans.is_empty());
        assert_eq!(model.stats().highlighted_rows, 1);

        for index in [1, 50, 120, 1_000, 100_000, 249_999] {
            assert!(model.row(index).is_some(), "row {index}");
            assert!(model.window.borrow().rows.len() <= WINDOW_ROWS);
            assert!(model.window.borrow().cache_bytes() <= MAX_WINDOW_BYTES);
            assert!(model.index_bytes() <= 250_000 * MAX_INDEX_BYTES_PER_ROW);
        }
        // Deep scroll in one jump loads one bounded window (never the full 250k rows),
        // and an immediate re-read of the same row is a pure cache hit.
        let loads = model.stats().window_loads;
        assert!(model.row(249_999).is_some());
        assert_eq!(model.stats().window_loads, loads);
        assert!(model.stats().bytes_loaded > 0);
        assert!(model.stats().bytes_loaded <= loads as usize * WINDOW_ROWS * GENERATED_ROW_BYTES);
        assert!(loads <= 6, "unexpected number of window loads: {loads}");
    }

    #[test]
    fn spooled_byte_range_loading_matches_streaming_index() {
        let dir = std::env::temp_dir().join(format!("hallmark-huge-spool-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("spool dir");
        let spool = dir.join("huge.diff");
        let mut expected = String::new();
        expected.push_str("diff --git a/generated/stream.rs b/generated/stream.rs\n");
        for i in 0..12_000 {
            expected.push_str(&generated_row(i));
        }
        let model = from_unified_bytes(expected.as_bytes(), &spool).expect("streaming index");
        assert_eq!(model.row_count(), 12_001);
        assert!(model.hunk_count() >= 100);
        // Row 0 is the `diff --git` header, so hunk 10 begins at row 1001.
        assert_eq!(model.jump_to_hunk(10), Some(1_001));
        let first = model.row(0).expect("first row");
        let deep = model.row(11_999).expect("deep row");
        assert!(first.display.contains("diff --git"));
        assert!(deep.display.contains("review_change_"));
        assert_eq!(model.stats().byte_ranges_read, 2);
        assert!(model.stats().bytes_loaded > 0);
        assert!(model.stats().bytes_loaded <= 2 * WINDOW_ROWS * GENERATED_ROW_BYTES);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn headless_runtime_mounts_only_a_bounded_window_on_100k_rows() {
        let mut state = State::new(0);
        state.huge_diff = Some(generated(MIN_HUGE_DIFF_LINES));
        let mut rt = headless_runtime(state);
        assert!(rt.find("huge-diff-viewport").is_some());
        assert!(rt.find("huge-diff-jump-index").is_some());
        let initial = mounted_row_keys(&rt);
        assert!(!initial.is_empty());
        assert!(
            initial.len() <= MAX_MOUNTED_ROWS,
            "mounted {} rows",
            initial.len()
        );
        assert_eq!(initial[0], 0);

        let (x, y) = rt.find("huge-diff-viewport").expect("viewport");
        rt.wheel(x, y, -1_000_000.0);
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let scrolled = mounted_row_keys(&rt);
        assert!(
            scrolled[0] > 10_000,
            "expected deep scroll, got row {}",
            scrolled[0]
        );
        assert!(scrolled.len() <= MAX_MOUNTED_ROWS);
        assert!(
            rt.state
                .huge_diff
                .as_ref()
                .unwrap()
                .stats()
                .byte_ranges_read
                <= 4
        );
    }

    #[test]
    fn huge_diff_e2e_produces_bounded_tree_and_png_snapshots() {
        // `cargo llvm-cov` invokes `cargo test --tests` in a separate target dir without building
        // the app binary; the normal `cargo test --workspace` CI matrix always builds it.
        let Ok(app) = HeadlessApp::discover() else {
            eprintln!("skipping headless E2E: hallmark-app binary not built");
            return;
        };
        let root =
            std::env::temp_dir().join(format!("hallmark-huge-diff-e2e-{}", std::process::id()));
        let base = app
            .clone()
            .size(900, 640)
            .arg("--hallmark-huge-diff=120000")
            .capture(&root.join("base"))
            .expect("huge diff capture");
        assert_png_size(&base.png().expect("huge diff PNG").path, 1800, 1280).expect("scale 2 PNG");
        let tree = base.tree().expect("huge diff element tree");
        tree.assert_no_warnings().expect("no layout warnings");
        for key in [
            "huge-diff-viewer",
            "huge-diff-jump-index",
            "huge-diff-jump-first",
            "huge-diff-jump-next",
            "huge-diff-viewport",
            "huge-diff-rows",
            "huge-diff-line-0",
            "huge-diff-stats",
        ] {
            tree.assert_key(key).expect("key present");
        }
        tree.assert_text_contains("huge-diff-stats", "120000 rows")
            .expect("huge row count");
        assert!(
            tree.elements.len() < 300,
            "element tree must stay bounded for 120k rows, got {}",
            tree.elements.len()
        );
        let mounted: Vec<&str> = tree
            .keys()
            .into_iter()
            .filter(|k| k.starts_with("huge-diff-line-"))
            .collect();
        assert!(mounted.len() <= MAX_MOUNTED_ROWS);
        assert!(!mounted.contains(&"huge-diff-line-119999"));

        // Deep scroll keeps the tree bounded and changes the rendered pixels.
        let mut scroll = InputScript::new();
        scroll
            .wheel(0.1, "huge-diff-viewport", 0.0, -1_000_000.0)
            .wheel(0.2, "huge-diff-viewport", 0.0, -1_000_000.0)
            .wheel(0.3, "huge-diff-viewport", 0.0, -1_000_000.0)
            .wheel(0.4, "huge-diff-viewport", 0.0, -1_000_000.0)
            .wheel(0.5, "huge-diff-viewport", 0.0, -1_000_000.0)
            .wheel(0.6, "huge-diff-viewport", 0.0, -1_000_000.0)
            .wheel(0.7, "huge-diff-viewport", 0.0, -1_000_000.0)
            .wheel(0.8, "huge-diff-viewport", 0.0, -1_000_000.0);
        let scrolled = app
            .clone()
            .size(900, 640)
            .arg("--hallmark-huge-diff=120000")
            .run_script(&scroll, &root.join("scrolled"))
            .expect("scrolled capture");
        let scrolled_tree = scrolled.tree().expect("scrolled tree");
        assert!(scrolled_tree.elements.len() < 300);
        let first_scrolled = scrolled_tree
            .keys()
            .into_iter()
            .filter_map(|k| k.strip_prefix("huge-diff-line-"))
            .filter_map(|n| n.parse::<usize>().ok())
            .min()
            .unwrap_or(0);
        assert!(first_scrolled > 0, "scroll did not advance rows");
        assert_png_diff(&scrolled.snap_path, &base.snap_path).expect("scroll changes pixels");

        // Jump-index navigation produces a bounded, distinct snapshot.
        let mut jump = InputScript::new();
        jump.tap(0.1, "huge-diff-jump-file-2");
        let jumped = app
            .size(900, 640)
            .arg("--hallmark-huge-diff=120000")
            .run_script(&jump, &root.join("jumped"))
            .expect("jump capture");
        let jumped_tree = jumped.tree().expect("jump tree");
        assert!(jumped_tree.elements.len() < 300);
        assert_png_diff(&jumped.snap_path, &base.snap_path).expect("jump changes pixels");
    }
}
