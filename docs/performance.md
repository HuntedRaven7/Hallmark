# Performance: huge diffs and regression gate

Hallmark targets smooth reviewing of diffs with **100k+ lines / multiple hundred MB** (#63) and
guards the core operations against regressions in CI (#64).

## Huge-diff architecture (#63)

`crates/hallmark-app/src/huge_diff.rs` implements the streaming model and virtualized Rune
viewport. The full diff is never materialized as a `Vec<DiffRow>` or scanned in the frame loop:

1. **Streaming ingestion from gix**: `HugeDiffBuilder` implements gix's `ConsumeHunk`
   (`from_gix_diff`), and `from_unified_bytes` performs a single-pass scan of raw unified diff
   bytes. Each hunk's rows are written straight to a disk spool file; only compact file/hunk
   metadata and one `u64` byte offset per row are kept in RAM.
2. **Byte-range lazy loading**: `HugeDiffModel::row(index)` loads at most `WINDOW_ROWS = 256`
   rows around the visible window (plus `OVERSCAN_ROWS = 8`) via one `seek` + `read_exact` over
   the contiguous byte range `[offsets[start]..offsets[end]]`. The synthetic headless source
   (`generated`) derives fixed 64-byte rows analytically with O(1) source memory.
3. **Fixed-height virtualization with overscan**: the Rune viewport
   (`.scroll(ScrollSpec::default())` on `.grow(1.0).min_h(0.0)`, child column with
   `.growth(GrowthSpec::default())` + `.virtual_overscan(0.25, 0.15)` +
   `.virtual_rows(row_count, 20.0, ..)`) mounts only rows intersecting the viewport plus
   overscan (~7 rows on each side; Rune's `virtual_overscan` is in viewport-height multiples).
   See `docs/adr/0001-rune-platform.md` for the required Rune structure.
4. **Lazy syntax highlighting**: `HugeDiffModel::spans(index)` computes `ColorSpan`s only for
   rows actually mounted, caching them inside the bounded window.
5. **File/hunk jump index**: `HugeDiffModel` keeps sorted `files` and `hunks` tables queried by
   binary search (`file_at_row`, `hunk_at_row`, `jump_to_file`, `jump_to_hunk`), exposed as a
   bounded jump toolbar in the UI that scrolls directly to a row via
   `Tx::scroll_to_instant`.

### Targets

| Metric | Target |
|---|---|
| Frame time (one bounded window load + row build) | `FRAME_BUDGET` = 16 ms (60 fps) |
| Mounted virtual rows at 640 pt viewport | `MAX_MOUNTED_ROWS` = 48 (unit-tested; E2E asserts < 300 tree nodes) |
| Index memory | `MAX_INDEX_BYTES_PER_ROW` = 24 bytes/row |
| Decoded row + highlight cache | `WINDOW_ROWS` = 256 rows, `MAX_WINDOW_BYTES` = 1 MiB |
| Minimum benchmarked diff size | `MIN_HUGE_DIFF_LINES` = 100,000 rows |

The headless E2E test `huge_diff_e2e_produces_bounded_tree_and_png_snapshots` runs on **Linux,
macOS and Windows** via `cargo test --workspace`: it renders a generated 120,000-row diff with
`--hallmark-huge-diff=120000`, asserts the element tree stays below 300 nodes and PNG snapshots
(1800×1280, scale 2) are produced, then verifies scripted deep scroll and jump-index navigation
change the pixels without mounting the full diff.

## Benchmark suite (#64)

`crates/hallmark-git/benches/huge_diff.rs` is a zero-extra-dependency benchmark harness
(`harness = false`, similar to `benches/history.rs`). It emits both timings and **deterministic
operation counts / byte totals**:

| Case | Workload |
|---|---|
| `huge_diff_parse_gix` | 100k-line blob diff streamed from `gix::diff::blob::diff_with_slider_heuristics` + `UnifiedDiff` into a spooled row index, plus one 48-row byte-range read |
| `huge_diff_render_window` | 3 bounded 48-row window loads at offsets 0 / 50k / 99,952 over 100k rows with lazy lexical tokenization |
| `staging_patch_synthesis` | real `PartialStaging::unstaged_diff` + synthesized hunk patch + `stage` / `unstage` on a generated 2k-line git fixture |
| `status_refresh` | in-process `gix` `status_at` on a 200-file working tree |
| `history_graph_120k` | 120k-commit `HistoryGraph::synthetic` lane layout, author/path/message filter and virtual window (extends `benches/history.rs`) |

### Running benchmarks

```sh
# Human-readable table (3 timed iterations by default)
cargo bench -p hallmark-git --bench huge_diff

# More iterations for a quiet-machine baseline
cargo bench -p hallmark-git --bench huge_diff -- --iterations 5

# Write a baseline JSON and check against the stored Linux baseline.
# Note: `cargo bench` runs the binary with CWD = crate directory, so use repo-absolute paths.
cargo bench -p hallmark-git --bench huge_diff -- \
  --iterations 5 \
  --json "$PWD/crates/hallmark-git/benches/baselines/linux.json" \
  --check "$PWD/crates/hallmark-git/benches/baselines/linux.json"

# Existing 120k history benchmark
cargo bench -p hallmark-git --bench history
```

Headless huge-diff E2E (same assertions as CI on three OSes):

```sh
cargo build -p hallmark-app
cargo test -p hallmark-app huge_diff_e2e -- --nocapture
target/debug/hallmark-app --snap /tmp/huge.png --tree /tmp/huge-tree.json \
  --settle --size 900x640 --hallmark-huge-diff=120000
```

### Regression gate design

`.github/workflows/benchmarks.yml` runs on every PR and push to `main` (ubuntu-latest, pinned
Rust 1.100.1, `cargo bench ... --locked`):

1. `cargo bench -p hallmark-git --bench huge_diff -- --iterations 3 --json <artifact> --check "$GITHUB_WORKSPACE/crates/hallmark-git/benches/baselines/linux.json"`
2. `cargo bench -p hallmark-git --bench history --locked` (existing absolute topology/latency gate)
3. `cargo bench -p hallmark-app --bench lane_board --locked` (virtualized lane cards and
   commit rails with 80 lanes / 150 commits).
4. `cargo bench -p hallmark-app --bench tab_performance --locked` (36 tabs, 80 lanes,
   150 commits, 72 tab switches, inactive diff eviction and 100k-row focus-pane streaming).
5. Uploads the measured JSON as the `perf-report-linux` artifact.

The stored baseline is `crates/hallmark-git/benches/baselines/linux.json`. Gate rules:

* **Deterministic metrics** (`hunks`, `additions`, `window_rows`, `bytes_loaded`, `entries`,
  `porcelain_bytes`, `nodes`, ...) must match the baseline with `count_delta = 0`. These are
  compiler- and runner-independent operation counts that catch algorithmic regressions
  (e.g. loading the full diff instead of a window).
* **Timing** must satisfy `median_ms <= min(baseline.median_ms * timing_factor, max_ms)` with
  `timing_factor = 2.0` and a per-case absolute `max_ms` budget. Using a *relative* factor plus
  deterministic counts (and generous absolute budgets) avoids flaky absolute timing failures on
  shared GitHub runners while still failing gross O(N) frame-loop regressions.
* New benchmark cases must be added to the baseline JSON before CI passes; this forces an
  explicit review of the performance envelope.

### M7 lane board, tab memory and focus-pane streaming (#135)

- **Bounded virtualization (ADR 0001 nesting)**: lane columns, unassigned cards, Git commit
  rails, focus-pane columns and the tab strip use `.scroll(..)` / `.scroll_x()` viewports whose
  child carries `.growth(GrowthSpec::default())` (vertical) plus `.virtual_rows(..)` or
  `.virtual_cols(..)` with `.virtual_overscan(..)`. `cargo bench -p hallmark-app --bench lane_board`
  and `crates/hallmark-app/src/lane_board.rs` unit tests assert that only visible lane cards,
  commit cards and unassigned rows are mounted.
- **Tab-bound memory eviction**: `tabs::save_active` and `tabs::load_active` call
  `tabs::evict_inactive_caches`, which clears each inactive tab's `PrePushState` diff, outgoing
  commits, risk report and verification store (`PrePushState::evict_expensive`). Lightweight
  `TabState` selection, scroll offsets, reviewed marks and badge projections survive in
  `TabsState::states`, and `tabs::inactive_diff_cache_bytes` stays zero with 30+ tabs.
  `tabs::ensure_active_diff` rehydrates the active tab's outgoing diff off the frame loop when
  needed, preserving marks via the digest.
- **Huge diffs in the Focus pane**: `focus_pane::sync_view` switches to `HugeDiffModel` once
  the selected diff reaches `MIN_HUGE_DIFF_LINES`, leaving `State::diff_view` empty;
  `huge_diff::view_model` mounts only the visible `virtual_rows` window and its stats assert
  `within_targets`.
- **Regression checks**: `crates/hallmark-app/benches/tab_performance.rs` enforces construction,
  72 tab switches, zero inactive diff bytes and bounded mounted elements; the headless E2E suite
  `crates/hallmark-app/tests/e2e/m7_performance.rs` asserts PNG dimensions, zero layout warnings,
  bounded mounted nodes and node counts after tab switching and huge-diff scrolling on all
  three OSes (no committed host PNG baselines).

### Updating baselines

Only update baselines after verifying the change is an intentional improvement, on a quiet
machine (or from a clean `ubuntu-latest` CI run's `perf-report-linux` artifact):

```sh
cargo bench -p hallmark-git --bench huge_diff -- --iterations 5 \
  --json "$PWD/crates/hallmark-git/benches/baselines/linux.json"
git diff crates/hallmark-git/benches/baselines/linux.json
```

Review changes to both `deterministic` counts and `median_ms` / `max_ms`, then commit the
baseline alongside the code change. Keep `timing_factor = 2.0` so shared-runner noise does not
produce false failures.
