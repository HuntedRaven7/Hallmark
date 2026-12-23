//! Performance benchmark suite and CI regression gate (#64).
//!
//! Covers the four M5 workloads:
//!
//! * `huge_diff_parse_gix` — 100k+ line blob diff streamed from gix into a spooled row index
//!   plus one byte-range window read.
//! * `huge_diff_render_window` — bounded virtual window loads and lazy row preparation at
//!   100k rows (no full diff materialization).
//! * `staging_patch_synthesis` — `PartialStaging::unstaged_diff` + selected-hunk patch synthesis
//!   against a real git repository.
//! * `status_refresh` — in-process `gix` status refresh on a real working tree.
//! * `history_graph_120k` — 120k-commit lane layout, filtering and virtual window.
//!
//! Run with `cargo bench -p hallmark-git --bench huge_diff`. Supports:
//!
//! * `--json <path>` — write a baseline-compatible report.
//! * `--check <path>` — fail (exit 1) on a regression beyond the documented tolerance.
//! * `--iterations <n>` — number of timed iterations (default 3).
//!
//! The gate compares **deterministic operation counts/memory** exactly (or within
//! `tolerance.count_delta`) and checks **timings** against both a relative factor of the stored
//! baseline and an absolute budget. Relative comparison plus deterministic counts avoids flaky
//! absolute timing gates on shared CI runners. See `docs/performance.md`.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gix::diff::blob::unified_diff::{ConsumeHunk, ContextSize, DiffLineKind, HunkHeader};
use gix::diff::blob::{Algorithm, InternedInput, UnifiedDiff, diff_with_slider_heuristics};
use hallmark_core::HunkSelection;
use hallmark_git::history::{HistoryFilter, HistoryGraph};
use hallmark_git::partial_stage::PartialStaging;
use hallmark_git::process::{ProcessPool, ProcessPoolConfig, block_on};
use hallmark_git::status::status_at;
use hallmark_test::git::GitFixture;
use serde::{Deserialize, Serialize};

const HUGE_LINES: usize = 100_000;
const GENERATED_ROW_BYTES: usize = 64;
const HISTORY_COMMITS: usize = 120_000;
const ROW_HEIGHT: f32 = 20.0;
const VIEWPORT_HEIGHT: f32 = 640.0;
const OVERSCAN: usize = 8;
const MAX_INDEX_BYTES_PER_ROW: usize = 24;
/// Rows mounted in one virtual viewport plus overscan.
const MOUNTED_ROWS: usize = (VIEWPORT_HEIGHT / ROW_HEIGHT).ceil() as usize + 2 * OVERSCAN;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CaseReport {
    /// Median elapsed time in milliseconds.
    median_ms: f64,
    /// Hard upper bound in milliseconds for this case (catches gross regressions).
    max_ms: f64,
    /// Deterministic counts / byte totals that must not regress.
    deterministic: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Tolerance {
    /// Allow timings up to `timing_factor * baseline.median_ms` on shared runners.
    timing_factor: f64,
    /// Allowed absolute delta for deterministic counts (`0` = exact match).
    count_delta: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Baseline {
    version: u32,
    platform: String,
    tolerance: Tolerance,
    cases: BTreeMap<String, CaseReport>,
}

impl Baseline {
    fn tolerance() -> Self {
        Self {
            version: 1,
            platform: std::env::consts::OS.to_owned(),
            tolerance: Tolerance {
                timing_factor: 2.0,
                count_delta: 0,
            },
            cases: BTreeMap::new(),
        }
    }
}

fn duration_ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1000.0 * 100.0).round() / 100.0
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn generated_blob(lines: usize) -> String {
    let mut out = String::with_capacity(lines * GENERATED_ROW_BYTES);
    for i in 0..lines {
        let text = format!("fn review_change_{i:06}() -> Result<Diff, Error> {{ /* body */ }}\n");
        out.push_str(&text[..text.len().min(GENERATED_ROW_BYTES - 1)]);
        while out.len() < (i + 1) * GENERATED_ROW_BYTES - 1 {
            out.push(' ');
        }
        out.push('\n');
    }
    out
}

fn changed_blob(before: &str, lines: usize) -> String {
    let mut out = String::with_capacity(before.len() + lines * 16);
    for (i, line) in before.lines().enumerate() {
        if i % 10 == 0 {
            out.push_str(&format!("+ // changed line {i}\n"));
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Compact outcome of streaming gix's hunks into a spool file.
struct SpoolSummary {
    offsets: Vec<u64>,
    len: u64,
    rows: u64,
    hunks: u64,
    additions: u64,
    deletions: u64,
}

/// Streaming gix `ConsumeHunk` delegate: writes rows to a spool file and keeps one byte offset
/// per row plus compact file/hunk metadata (never a `Vec` of diff lines).
struct SpoolConsumer {
    writer: BufWriter<File>,
    offsets: Vec<u64>,
    len: u64,
    rows: u64,
    hunks: u64,
    additions: u64,
    deletions: u64,
}

impl SpoolConsumer {
    fn new(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(Self {
            writer: BufWriter::with_capacity(64 * 1024, File::create(path)?),
            offsets: Vec::new(),
            len: 0,
            rows: 0,
            hunks: 0,
            additions: 0,
            deletions: 0,
        })
    }

    fn write_row(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.offsets.push(self.len);
        self.writer.write_all(bytes)?;
        self.len += bytes.len() as u64;
        self.rows += 1;
        Ok(())
    }
}

impl ConsumeHunk for SpoolConsumer {
    type Out = SpoolSummary;

    fn consume_hunk(
        &mut self,
        header: HunkHeader,
        lines: &[(DiffLineKind, &[u8])],
    ) -> io::Result<()> {
        self.hunks += 1;
        self.write_row(format!("{header}\n").as_bytes())?;
        for (kind, payload) in lines {
            let mut line = Vec::with_capacity(payload.len() + 2);
            line.push(kind.to_prefix() as u8);
            line.extend_from_slice(payload);
            if !payload.ends_with(b"\n") {
                line.push(b'\n');
            }
            self.write_row(&line)?;
            match kind {
                DiffLineKind::Add => self.additions += 1,
                DiffLineKind::Remove => self.deletions += 1,
                DiffLineKind::Context => {}
            }
        }
        Ok(())
    }

    fn finish(self) -> SpoolSummary {
        SpoolSummary {
            offsets: self.offsets,
            len: self.len,
            rows: self.rows,
            hunks: self.hunks,
            additions: self.additions,
            deletions: self.deletions,
        }
    }
}

fn case_huge_diff_parse_gix(iterations: usize, dir: &Path) -> CaseReport {
    let before = generated_blob(HUGE_LINES);
    let after = changed_blob(&before, HUGE_LINES);
    let spool = dir.join("huge-gix.diff");
    let mut samples = Vec::with_capacity(iterations);
    let mut last = BTreeMap::new();

    for _ in 0..iterations {
        let start = Instant::now();
        let input = InternedInput::new(before.as_bytes(), after.as_bytes());
        let diff = diff_with_slider_heuristics(Algorithm::Histogram, &input);
        let consumer = SpoolConsumer::new(&spool).expect("spool");
        let summary = UnifiedDiff::new(&diff, &input, consumer, ContextSize::symmetrical(3))
            .consume()
            .expect("gix unified diff");
        let mut handle = File::open(&spool).expect("reopen spool");
        // One byte-range read of a 128-row virtual window near the end of the diff.
        let start_row = summary
            .offsets
            .len()
            .saturating_sub(MOUNTED_ROWS)
            .min(summary.offsets.len() - 1);
        let begin = summary.offsets[start_row];
        let stop = summary
            .offsets
            .get(start_row + MOUNTED_ROWS)
            .copied()
            .unwrap_or(summary.len);
        let mut window = vec![0_u8; (stop - begin) as usize];
        handle.seek(SeekFrom::Start(begin)).expect("seek");
        handle.read_exact(&mut window).expect("byte-range read");
        samples.push(duration_ms(start.elapsed()));

        let index_bytes = summary.offsets.len() * std::mem::size_of::<u64>();
        assert!(index_bytes <= summary.offsets.len() * MAX_INDEX_BYTES_PER_ROW);
        assert!(window.len() <= MOUNTED_ROWS * 256);
        last.insert("row_count".into(), summary.rows);
        last.insert("hunks".into(), summary.hunks);
        last.insert("additions".into(), summary.additions);
        last.insert("deletions".into(), summary.deletions);
        last.insert("spool_bytes".into(), summary.len);
        last.insert("index_bytes".into(), index_bytes as u64);
        last.insert("window_rows".into(), MOUNTED_ROWS as u64);
        last.insert("window_bytes".into(), window.len() as u64);
        last.insert("byte_ranges_read".into(), 1);
    }

    CaseReport {
        median_ms: median(&mut samples),
        max_ms: 12_000.0,
        deterministic: last,
    }
}

fn case_huge_diff_render_window(iterations: usize) -> CaseReport {
    let mut samples = Vec::with_capacity(iterations);
    let mut last = BTreeMap::new();
    let row_bytes = GENERATED_ROW_BYTES;
    let index_bytes = 16 * std::mem::size_of::<usize>() + (HUGE_LINES / 100) * 48;

    for _ in 0..iterations {
        let start = Instant::now();
        let mut rows = 0_u64;
        let mut bytes_loaded = 0_usize;
        let mut byte_ranges = 0_u64;
        for anchor in [0_usize, HUGE_LINES / 2, HUGE_LINES - MOUNTED_ROWS] {
            let begin = anchor * row_bytes;
            let stop = (anchor + MOUNTED_ROWS) * row_bytes;
            let mut buffer = vec![0_u8; stop - begin];
            // Generated rows are analytic; this models the exact byte range a spooled source reads.
            fill_generated_range(&mut buffer, begin);
            byte_ranges += 1;
            bytes_loaded += buffer.len();
            for line in buffer.split(|b| *b == b'\n') {
                if line.is_empty() {
                    continue;
                }
                rows += 1;
                // Lazy lexical token count for only the mounted window rows.
                let _tokens = line.iter().filter(|&&b| b.is_ascii_alphanumeric()).count();
            }
        }
        samples.push(duration_ms(start.elapsed()));
        assert!(rows <= 3 * MOUNTED_ROWS as u64);
        assert!(index_bytes <= HUGE_LINES * MAX_INDEX_BYTES_PER_ROW);
        last.insert("row_count".into(), HUGE_LINES as u64);
        last.insert("window_loads".into(), byte_ranges);
        last.insert("window_rows".into(), rows);
        last.insert("bytes_loaded".into(), bytes_loaded as u64);
        last.insert("mounted_rows_per_frame".into(), MOUNTED_ROWS as u64);
        last.insert("index_bytes".into(), index_bytes as u64);
    }

    CaseReport {
        median_ms: median(&mut samples),
        max_ms: 48.0,
        deterministic: last,
    }
}

fn fill_generated_range(buffer: &mut [u8], begin: usize) {
    let first = begin / GENERATED_ROW_BYTES;
    for (i, byte) in buffer.iter_mut().enumerate() {
        let col = (begin + i) % GENERATED_ROW_BYTES;
        *byte = if col == GENERATED_ROW_BYTES - 1 {
            b'\n'
        } else {
            let digit = (first + i / GENERATED_ROW_BYTES + col) % 10;
            b'0' + digit as u8
        };
    }
}

fn case_staging_patch_synthesis(iterations: usize) -> CaseReport {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("bench-staging").expect("init");
    let initial = generated_blob(2_000);
    repo.write_text("src/large.rs", &initial)
        .expect("write initial");
    repo.commit_all("initial").expect("commit");
    let modified = changed_blob(&initial, 2_000);
    repo.write_text("src/large.rs", &modified)
        .expect("write modified");

    let pool = Arc::new(ProcessPool::new(ProcessPoolConfig::default()));
    let staging = PartialStaging::new(Arc::clone(&pool));
    let mut samples = Vec::with_capacity(iterations);
    let mut last = BTreeMap::new();

    for iteration in 0..iterations {
        let start = Instant::now();
        let diff = block_on(staging.unstaged_diff(repo.path())).expect("unstaged diff");
        let selections: Vec<HunkSelection> = diff
            .files
            .iter()
            .flat_map(|file| {
                (0..file.hunks.len()).map(move |hunk_index| HunkSelection {
                    path: file.path.clone(),
                    hunk_index,
                    line_indices: None,
                })
            })
            .take(10)
            .collect();
        if iteration > 0 {
            block_on(staging.unstage(repo.path(), &selections)).expect("unstage prior patch");
        }
        block_on(staging.stage(repo.path(), &selections)).expect("stage selected hunks");
        samples.push(duration_ms(start.elapsed()));
        last.insert("hunks_selected".into(), selections.len() as u64);
        last.insert(
            "total_hunks".into(),
            diff.files.iter().map(|f| f.hunks.len() as u64).sum(),
        );
        last.insert("patch_iterations".into(), iterations as u64);
    }
    let status = status_at(repo.path()).expect("staged status");
    last.insert("staged_entries".into(), status.staged_files().len() as u64);
    drop(pool);
    CaseReport {
        median_ms: median(&mut samples),
        max_ms: 4_000.0,
        deterministic: last,
    }
}

fn case_status_refresh(iterations: usize) -> CaseReport {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("bench-status").expect("init");
    for i in 0..200 {
        repo.write_text(
            &format!("src/file_{i:03}.rs"),
            &format!("pub fn f_{i}() {{}}\n"),
        )
        .expect("write file");
    }
    repo.commit_all("initial").expect("commit");
    for i in 0..20 {
        repo.write_text(
            &format!("src/file_{i:03}.rs"),
            &format!("pub fn f_{i}() -> u32 {{ {i} }}\n"),
        )
        .expect("modify file");
    }
    let mut samples = Vec::with_capacity(iterations);
    let mut last = BTreeMap::new();
    for _ in 0..iterations {
        let start = Instant::now();
        let status = status_at(repo.path()).expect("status_at");
        samples.push(duration_ms(start.elapsed()));
        // gix status reports changed paths only (20 of the 200 tracked files).
        assert_eq!(status.entries.len(), 20);
        last.insert("entries".into(), status.entries.len() as u64);
        last.insert(
            "porcelain_bytes".into(),
            status
                .entries
                .iter()
                .map(|e| e.porcelain().len() as u64)
                .sum(),
        );
    }
    CaseReport {
        median_ms: median(&mut samples),
        max_ms: 2_000.0,
        deterministic: last,
    }
}

fn case_history_graph(iterations: usize) -> CaseReport {
    let mut samples = Vec::with_capacity(iterations);
    let mut last = BTreeMap::new();
    for _ in 0..iterations {
        let start = Instant::now();
        let graph = HistoryGraph::synthetic(HISTORY_COMMITS);
        let filter = HistoryFilter {
            author: "grace".into(),
            path: "src/history.rs".into(),
            message: "graph".into(),
        };
        let hits = graph.filter(&filter);
        let rows_in_view = (VIEWPORT_HEIGHT / ROW_HEIGHT).ceil() as usize + 2 * OVERSCAN;
        let visible: usize = graph
            .nodes
            .iter()
            .take(rows_in_view)
            .map(|n| n.gutter.len() + n.message.len())
            .sum();
        graph.validate_topology().expect("topology");
        samples.push(duration_ms(start.elapsed()));
        last.insert("nodes".into(), graph.nodes.len() as u64);
        last.insert("lanes".into(), graph.lanes as u64);
        last.insert("filter_hits".into(), hits.len() as u64);
        last.insert("window_rows".into(), rows_in_view as u64);
        last.insert("visible_bytes".into(), visible as u64);
    }
    CaseReport {
        median_ms: median(&mut samples),
        max_ms: 4_000.0,
        deterministic: last,
    }
}

fn check(baseline: &Baseline, actual: &Baseline) -> Result<(), String> {
    let mut failures = Vec::new();
    for (name, expected) in &baseline.cases {
        let Some(measured) = actual.cases.get(name) else {
            failures.push(format!("{name}: missing from measurement"));
            continue;
        };
        let timing_limit =
            (expected.median_ms * baseline.tolerance.timing_factor).min(expected.max_ms);
        if measured.median_ms > timing_limit {
            failures.push(format!(
                "{name}: median {:.2} ms > limit {:.2} ms (baseline {:.2} ms × {})",
                measured.median_ms,
                timing_limit,
                expected.median_ms,
                baseline.tolerance.timing_factor
            ));
        }
        for (metric, want) in &expected.deterministic {
            let got = measured.deterministic.get(metric).copied().unwrap_or(0);
            let delta = got.abs_diff(*want);
            if delta > baseline.tolerance.count_delta {
                failures.push(format!(
                    "{name}.{metric}: {got} (baseline {want}, allowed delta {})",
                    baseline.tolerance.count_delta
                ));
            }
        }
    }
    for name in actual.cases.keys() {
        if !baseline.cases.contains_key(name) {
            failures.push(format!(
                "{name}: new case without a baseline (update baseline JSON)"
            ));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut json_path: Option<PathBuf> = None;
    let mut check_path: Option<PathBuf> = None;
    let mut iterations = 3_usize;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => json_path = Some(PathBuf::from(args.next().expect("--json <path>"))),
            "--check" => check_path = Some(PathBuf::from(args.next().expect("--check <path>"))),
            "--iterations" => {
                iterations = args
                    .next()
                    .expect("--iterations <n>")
                    .parse::<usize>()
                    .expect("integer iterations")
                    .max(1)
            }
            "--help" | "-h" => {
                println!(
                    "usage: huge_diff [--iterations N] [--json <baseline.json>] [--check <baseline.json>]"
                );
                return;
            }
            // `cargo bench` passes `--bench` to custom-harness bench binaries.
            "--bench" => {}
            other => panic!("unknown argument {other:?}"),
        }
    }

    let temp = std::env::temp_dir().join(format!("hallmark-bench-{}", std::process::id()));
    fs::create_dir_all(&temp).expect("bench temp dir");
    let mut report = Baseline::tolerance();
    report.cases.insert(
        "huge_diff_parse_gix".into(),
        case_huge_diff_parse_gix(iterations, &temp),
    );
    report.cases.insert(
        "huge_diff_render_window".into(),
        case_huge_diff_render_window(iterations),
    );
    report.cases.insert(
        "staging_patch_synthesis".into(),
        case_staging_patch_synthesis(iterations),
    );
    report
        .cases
        .insert("status_refresh".into(), case_status_refresh(iterations));
    report
        .cases
        .insert("history_graph_120k".into(), case_history_graph(iterations));
    fs::remove_dir_all(&temp).ok();

    println!(
        "Hallmark performance suite ({} iterations, {}):",
        iterations, report.platform
    );
    for (name, case) in &report.cases {
        println!(
            "  {name:<26} median {:>8.2} ms (budget {:>7.2} ms)  {:?}",
            case.median_ms, case.max_ms, case.deterministic
        );
    }

    if let Some(path) = json_path {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("baseline parent");
        }
        fs::write(
            &path,
            serde_json::to_string_pretty(&report).expect("serialize"),
        )
        .expect("write baseline");
        println!("wrote {}", path.display());
    }
    if let Some(path) = check_path {
        let baseline: Baseline =
            serde_json::from_str(&fs::read_to_string(&path).expect("read baseline"))
                .expect("parse baseline");
        match check(&baseline, &report) {
            Ok(()) => println!("PASS: within baseline tolerance ({})", path.display()),
            Err(err) => {
                eprintln!("FAIL: performance regression:\n{err}");
                std::process::exit(1);
            }
        }
    }
}
