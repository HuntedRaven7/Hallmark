# ADR 0001: Rune as the Hallmark UI platform

- Status: Accepted (M0 spike verified on Linux, macOS and Windows in CI)
- Date: 2026-12-22
- Pinned dev rev: `c62320682976b6886bfdcc3145913c95ab4bb96e`

## Context

Hallmark is a desktop Git and forge client for Linux, macOS and Windows, built around
reviewing large diffs. `docs/PLAN.md` selects [Rune](https://github.com/anomalyco/rune),
a pre-release GPU-rendered Rust UI framework whose apps can run headlessly for E2E
tests. Issue #9 requires proving a hello-world diff viewer works on all three OSes
before committing to the launch matrix, including windowing, GPU text, scrolling a
large text buffer, file watching, process spawning, licence terms, pre-release
stability risks, and headless PNG + element-tree output in CI.

## Decision

Adopt Rune for `hallmark-app`, pinned to the exact `dev` revision
`c62320682976b6886bfdcc3145913c95ab4bb96e` in `[workspace.dependencies].rune`.
Every Rune crate used by Hallmark inherits that single `(git URL, rev)` pair;
`scripts/check_rune_pins.py` enforces this in CI and checks `Cargo.lock` for a
single resolved Rune git source. Spike app: `crates/hallmark-app` renders a
2,000-line generated unified diff with virtualized rows, a scroll viewport and
keyed elements, and is exercised by `cargo test` plus the headless smoke job in
`.github/workflows/ci.yml`.

## Spike findings

### Windowing and GPU text rendering

- Rune ships first-party backends: `rune-window` (Win32, macOS AppKit, Linux
  Wayland/X11) and `rune-gpu` (Metal on macOS, DX12 on Windows, Vulkan on Linux),
  with no vendored forks and no `[patch.crates-io]` entries required at this rev.
- `cpu-boot` (enabled by default) paints frame 1 on `CpuPainter` and falls back to
  CPU when no Vulkan driver is present, so headless `--snap`/`--tree` runs need no
  display server or GPU. Visible opaque windows fall back to `CpuPainter` unless
  `CpuFirst::Off` or `WGPU_ADAPTER_NAME` is set.
- Text is shaped and wrapped by Parley with a two-tier shape/line-break cache;
  Rune bundles Inter (sans) and IBM Plex Mono fonts via `embedded-fonts`, so the
  `type_::MONO` diff gutter and code lines render consistently across OSes without
  system font registration. Default font smoothing is CoreGraphics `On` on macOS
  and `WindfoilChromium` elsewhere.
- Linux runtime requirement: `libxkbcommon.so.0` and `libwayland-client.so.0` are
  loaded via `dlopen` (no `-dev` headers needed to link); install
  `libxkbcommon0`, `libwayland-client0`, `libxkbcommon-x11-0` and
  `mesa-vulkan-drivers` on hosts that open windows or run keyboard tests.
- macOS: call `rune::prewarm_gpu()` first in `main` to overlap Metal shader startup;
  Rune ships precompiled `.metallib` shaders.
- Windows: use the default MSVC toolchain (`x86_64-pc-windows-msvc`) with Visual
  Studio C++ build tools. The GNU toolchain additionally needs MinGW-w64 binutils
  on `PATH` for `dlltool` (rust-lang/rust#140704).

### Scrolling a large text buffer

- The spike renders a 2,000-line synthetic diff using the exact structure
  `El::virtual_rows` requires: a bounded `.scroll(ScrollSpec::default())`
  viewport (`.w_full().grow(1.0).min_h(0.0)`) whose **child** column carries both
  `.growth(GrowthSpec::default())` and `.virtual_rows(count, 20.0, key, build)`.
  Putting `.growth(..)` on the scroll viewport itself is rejected in debug builds;
  putting `virtual_rows` outside any `.scroll(..)` silently mounts every row
  (8,005 layout nodes on the 2,000-line diff vs **186 layout nodes** once nested
  correctly). Only rows intersecting the viewport plus overscan are built and
  mounted, and pure scroll remounts skip re-running `view`.
- Layout reads should use `Cx::layout_size` / `Cx::layout_with` rather than whole
  rects, and scroll offsets should move through `Live<f32>` / `Tx::live_only()`
  for high-frequency updates.
- Rune's layout differs from browser CSS in two ways that matter for the diff
  view: items do not shrink by default (`flex-shrink: 0`), and text stays
  single-line until `.wrap()` is set. Bound ancestors of `.scroll(..)` with
  `.h(..)` / `.h_full()` and add `.min_h(0.0)` on intermediate flex columns.
- Two headless scroll checks pass locally: `Runtime::wheel(x, y, -4_000.0)`
  (negative `dy` scrolls down; positive scrolls up) followed by `rt.frame(..)`
  advances the mounted virtual row window while keeping <300 rows mounted; and
  `--script scripts/smoke/scroll.json` with a `{"type": "wheel", "key": "diff-viewport",
  "dy": -800}` step produces a visibly different PNG from the initial snapshot.

### File watching

- Rune provides `rune-fs-watch` as a first-party crate at the same git rev
  (`publish = false`, not re-exported by `rune`): Linux uses recursive `inotify`
  with an `eventfd` wakeup; macOS uses `FSEvents` on a serial `libdispatch` queue
  (falling back to `PollWatcher` when `follow_symlinks(true)`); Windows uses
  overlapped `ReadDirectoryChangesW` with `CancelIoEx` teardown. All three use the
  same `Watcher` / `WatchEvent` API.
- `crates/hallmark-app/tests/platform.rs` exercises the native backend via
  `rune-fs-watch` on all three launch OSes: it asserts `Watcher::is_event_driven()`
  and observes a real file-create event. Hallmark should watch `.git/` for
  index/HEAD/ref changes, debounce events through `rune::Latest<T>` or
  `rune::task::serve` off the UI thread, and wake `poll` with a `Waker`.

### Process spawning

- `rune::task::spawn`, `spawn_background`, `spawn_after` and `serve` run work off
  the UI thread on a shared native task pool (or dedicated named thread for
  `serve`), then wake the app via `Waker`/`poll`. `std::process::Command` with an
  explicit argument vector is used for `git` and `jj` writes.
- Rune's own development rules require no file I/O in the frame loop: on Windows,
  each open and `MoveFileExW` rename invokes antivirus filter callbacks and can
  fail with a sharing violation. Hallmark's `hallmark-git` process pool should
  therefore serialize writes, keep open handles bounded and avoid repeating
  diagnostics writes on an idle timer.
- `crates/hallmark-app/tests/platform.rs` verifies this path on all three OSes by
  running `std::process::Command` inside `rune::task::spawn` and collecting the exit
  status over a channel.
- Credentials (OS keyring via `rune::credentials::Credentials::system`, which
  uses Keychain on macOS, Credential Manager on Windows and Secret Service over
  D-Bus on Linux) are blocking and must also be called off the UI thread; headless
  runs automatically get an in-memory store (`RUNE_CREDENTIALS=memory`).

### Licence

- Rune is **MIT** (`MIT License, Copyright (c) 2026 Anomaly`), confirmed from
  `LICENSE` at the pinned rev; `THIRD_PARTY_NOTICES.md` lists bundled third-party
  assets. MIT is permissive and compatible with Hallmark's Apache-2.0 licence;
  distributions must retain the MIT copyright and licence notice and the third-party
  notices. `rune-text-fonts` bundles fonts under **SIL OFL 1.1** (`MIT AND OFL-1.1`),
  which is also permissive but requires shipping the OFL notice alongside the font
  files; `deny.toml` explicitly allows `OFL-1.1` for that reason (and restricts git
  sources to `https://github.com/anomalyco/rune`).

### Pre-release stability risks

- Rune is version `0.0.1` and actively developed on `dev`. Although `dev` is
  never rewritten, APIs, feature flags and defaults can change between revisions.
- Mitigations: pin one exact `dev` rev in `[workspace.dependencies]`; inherit it
  everywhere; verify with `scripts/check_rune_pins.py --rune-manifest <pinned rev>`;
  regenerate `Cargo.lock` deliberately on bumps; keep Rune-specific calls confined
  to `hallmark-app` where possible; update this ADR and run the three-OS headless
  smoke suite on every bump.
- Concrete token names at this rev (useful when writing UI code):
  `tok::type_::{BODY, LABEL, SECTION, TITLE, MONO_CAPTION}`,
  `tok::space::{S1, S2, S3, S6}`, `tok::radius::{SM, MD, LG}`, and
  `tok::Theme` fields `bg`, `card`, `card_border`, `text`, `text_secondary`,
  `separator`, `control_track`, `control_off`, `indicator`, `knob`, `hover`,
  `press`, `shadow`, `shadow_soft`, `edge`, `knob_shadow`.
- Headless CLI flags are always available in debug builds but require
  `features = ["tooling"]` in release builds (CI uses debug builds).
  `--keys` / `--pointer` screencast overlays require `features = ["keys-overlay"]`.
- Upstream does not accept pull requests; bugs must be worked around locally or
  filed as issues, so avoid depending on bleeding-edge features that are hard to
  pin around.

### Verification performed

- Local (Linux, Rust 1.100.1): `cargo fmt --all -- --check`,
  `cargo test --workspace` (10 tests, including headless `Runtime` element-tree and
  virtualized wheel-scroll assertions) and `cargo clippy --workspace --all-targets
  -- -D warnings` pass. `target/debug/hallmark-app --snap smoke/diff.png --settle
  --size 900x640` produces an 1800×1280 PNG (~297 KiB, scale 2), `--tree
  smoke/tree.json --settle` dumps the keyed element tree, and
  `scripts/check_smoke.py` validates both. `--snap` with
  `--script scripts/smoke/scroll.json` produces a distinct scrolled PNG.
  Headless first frame took ~106 ms on CPU with Vulkan init ~684 ms, ~1,276
  instances and 1,274 glyphs; after warm-up, scroll frames ran at ~0.3 ms p50.
  `scripts/check_rune_pins.py --rune-manifest <rev>/Cargo.toml` passes (one Rune
  git URL/rev, no `[patch.crates-io]` entries needed at this rev).
- CI (`.github/workflows/ci.yml`): Linux fast-fail gate first (fmt, clippy
  `-D warnings`, test, Rune pin check, headless PNG + element-tree + scripted-scroll
  smoke), then the macOS/Windows matrix with the same checks, plus `cargo-deny`,
  `cargo audit` and a coverage gate. First PR run: Linux, macOS, Windows and the
  coverage gate all passed; `cargo deny` caught deprecated/removed keys in
  `deny.toml` (fixed for cargo-deny 0.22) and an unallowed `OFL-1.1` licence from
  `rune-text-fonts` (explicitly allowed after verifying the font licence).
- macOS and Windows were not exercised on a local developer machine during this
  spike; their windowing/GPU/text behaviour is verified by the CI matrix above.

## Consequences

- Positive: one idiomatic Rust UI stack across desktop platforms with built-in
  headless PNG/element-tree testing and first-party file watching, text editing
  and OS credential stores.
- Negative: pre-release dependency churn and a large dependency graph; Rune bumps
  must be deliberate, tested on three OSes, and guarded by the pin check.
