# Headless E2E snapshots

The milestone E2E suite lives in `crates/hallmark-app/tests/e2e/` with replayable Rune input
scripts in `scripts/e2e/`. Every scenario drives the real `hallmark-app` binary through
`--snap`, `--tree` and `--script` against real git/jj repositories or recorded forge fixtures.
See [docs/PLAN.md](PLAN.md) and [docs/adr/0001-rune-platform.md](adr/0001-rune-platform.md) for
the headless Rune setup.

## Running locally

```sh
cargo build -p hallmark-app
HALLMARK_E2E_OUT=/tmp/opencode/e2e-artifacts \
  cargo test -p hallmark-app --test e2e -- --nocapture
```

Each capture writes `<HALLMARK_E2E_OUT>/<scenario>/<os>/<name>/{snap.png,tree.json,script.json}`.
Without `HALLMARK_E2E_OUT`, captures go to a per-process temporary directory. `tree.json` is
Rune's keyed accessibility tree; `snap.png` is a real CPU-painted Rune frame. Both are checked
for validity, a populated element tree and zero layout/duplicate-key warnings. `scripts/e2e/
check_snapshots.py <HALLMARK_E2E_OUT>` validates the whole artifact tree.

Determinism comes from:

- `hallmark_test::git::GitFixture`: sanitized environment, fixed identity
  (`Hallmark Test <test@hallmark.invalid>`), monotonic timestamps starting at `1700000000 +0000`,
  empty global git config and no inherited `GIT_*` overrides.
- `crates/hallmark-app/tests/e2e/common.rs`: sanitized app environment (`RUNE_CREDENTIALS=memory`,
  `TZ=UTC`, `NO_COLOR=1`, fixed author/committer identity and date, empty `GIT_CONFIG_GLOBAL`),
  fixed viewport `900x640` with Rune's default scale 2 (`1800x1280` PNG) and Rune's dark system
  appearance (`--theme dark`). Theme scenarios additionally set `HALLMARK_THEME` and
  `HALLMARK_SYSTEM_DARK` explicitly so Yaru Light, Dark, Mixed, System and High Contrast
  (including both High Contrast polarities) are deterministic on every OS.
- Recorded forge fixtures with example-only tokens served by local wiremock servers and an
  in-memory credential store — no real credentials, network calls or keyring access.

Scenarios whose UI is still marked planned print `SKIP [planned] <feature>: <reason>` with
`--nocapture` instead of failing. M2 additionally skips with `SKIP [planned] M2 jj scenario` when
`jj` is not on `PATH`. On Windows, every headless capture retries up to three times on the
intermittent Rune `0xC0000005` startup crash (printing `RETRY [windows headless flake]`), matching
the retry in `.github/workflows/packaging-smoke.yml`. The retry lives in
`crates/hallmark-app/tests/e2e/common.rs::capture_retry` and is shared by `capture`, `capture_script`
and `capture_inline`, so no scenario bypasses it.

## Regenerating PNG baselines

Committed PNG baselines live under `crates/hallmark-app/tests/e2e/snapshots/<scenario>/<os>/
<name>.png`. A scenario compares its freshly rendered PNG byte-for-byte with the baseline **only
when a baseline exists for the current OS**; otherwise it prints `SKIP [baseline]` and still
asserts PNG dimensions, element-tree keys, text and warnings.

To create or update the baselines for your current OS:

```sh
HALLMARK_UPDATE_SNAPSHOTS=1 \
  cargo test -p hallmark-app --test e2e -- --nocapture
```

`hallmark_test::headless::assert_png_eq` copies the actual PNG over the baseline whenever
`HALLMARK_UPDATE_SNAPSHOTS` is `1`, `true`, `yes` or `on`. Inspect `git status` and `git diff`
before committing. The workflow `.github/workflows/e2e.yml` also has a `snapshot-baselines`
job across the Linux, macOS and Windows runners that regenerates that OS's baselines with
`HALLMARK_UPDATE_SNAPSHOTS=1` and uploads them as an artifact, which is useful when reviewing a PR
without local access to every platform.

Never commit a baseline generated on a different OS into another OS's directory.

**M7 workspace-session scenarios intentionally commit no host-specific PNG baselines.** Their
assertions are portable across Linux, macOS and Windows: 1800×1280 PNG dimensions, zero Rune
layout/duplicate-key warnings, stable element-tree keys/text/labels and dynamic properties, plus
on-disk Git/jj state and recorded forge fixtures. `assert_snapshot` prints `SKIP [baseline]` when
no baseline exists for the current OS while still performing all of those checks. Use
`HALLMARK_UPDATE_SNAPSHOTS=1` and the `snapshot-baselines` CI artifacts for visual review only;
do not check generated M7 PNGs into `crates/hallmark-app/tests/e2e/snapshots/`.

## M7 theme scenarios and contrast gate

`crates/hallmark-app/tests/e2e/m7_theme.rs` drives the real `hallmark-app` binary (including
command-palette replays of `theme.cycle_mode`, `theme.select_accent` and `theme.reset`) and checks:

- **PNG captures** for Yaru Light, Dark, Mixed, High Contrast (both polarities), `System`
  light/dark resolution, accent switches, custom JSON/TOML theme files, corrupt config recovery and
  valid/invalid custom-theme handling. Committed baselines under
  `crates/hallmark-app/tests/e2e/snapshots/m7-theme/<os>/` are compared byte-for-byte only when
  generated on the matching runner; otherwise `SKIP [baseline]` still validates PNG size,
  element-tree keys/text and zero Rune warnings.
- **Element-tree tokens** via keyed `status-message` assertions (`Theme: <mode> · <accent>`,
  `(custom theme ignored)`), `diff-gutter-*` sign glyphs and `///` / `\\\` High Contrast hatching,
  plus `.hallmark/theme.json` persistence assertions on disk.
- **System preference overrides** (`HALLMARK_SYSTEM_DARK`, `HALLMARK_COLOR_SCHEME`) and ephemeral
  startup overrides (`HALLMARK_THEME=<mode>[:<accent>]`).

Regenerate the theme baselines for your OS with `HALLMARK_UPDATE_SNAPSHOTS=1` as shown above, or
download the matching `e2e-baselines-<os>` artifacts from `snapshot-baselines` (PNG bytes depend
on the runner's font rasterization, so never copy a baseline between hosts or OSes). In addition,
`.github/workflows/contrast.yml` runs the `contrast::tests` unit gate (WCAG AA ≥4.5:1 text,
≥3:1 UI boundaries and Yaru High Contrast ≥5.5:1 over every `ThemeTokens` pair, syntax and
word-diff palette) together with headless High Contrast PNG/tree checks.

## M7 desktop chrome scenarios and capability gating

`crates/hallmark-app/tests/e2e/m7_desktop_chrome.rs` drives the real `hallmark-app` binary on all
three OSes without committing host-generated PNG baselines. Every capture asserts 1800×1280 PNG
dimensions, zero layout warnings and the headerbar element-tree keys (`headerbar`, `diff-header`,
`session-tab-strip`, `top-target-branch`, `top-upstream-pill`, `top-repo-switcher`,
`top-new-session`). Window controls are asserted from Rune's reported `chrome_insets`: leading
traffic-light space on macOS, trailing caption-button space on Windows, and the in-app Ubuntu
minimize/maximize/close fallback on headless Linux (where Rune draws no OS caption buttons).
Scenarios cover the Yaru Mixed headerbar variant, `System` mode with `HALLMARK_GTK_THEME` /
`HALLMARK_SYSTEM_ACCENT` / `HALLMARK_SYSTEM_DARK` / `HALLMARK_SYSTEM_HIGH_CONTRAST`, Settings panel
desktop-integration status and capability-gated file dialogs (headless runs report
`File chooser unavailable in headless mode` instead of requesting a portal dialog).

## M7 workspace-session coverage matrix

Every scenario below drives the real headless `hallmark-app` binary via `common::app()` (fixed
identity `Hallmark Test <test@hallmark.invalid>`, `GIT_AUTHOR_DATE`/`GIT_COMMITTER_DATE`
`1700000000 +0000`, `TZ=UTC`, `NO_COLOR=1`, `RUNE_CREDENTIALS=memory`, empty `GIT_CONFIG_GLOBAL`,
no inherited `GIT_*` overrides), fixed `900x640` viewport at Rune scale 2 (`1800x1280` PNG), and
`--theme dark`. Replays come from `scripts/e2e/` or inline `InputScript`s written beside the PNG
and element tree in `HALLMARK_E2E_OUT`.

| Issue #134 acceptance scenario | Headless E2E module(s) | Representative replays / assertions |
|---|---|---|
| Create / switch / close / reorder tabs | `m7_tabs.rs`, `m7_keyboard_a11y.rs`, `m7_workspace_bar.rs` | `m7_tabs_switch.json`, `m7_tabs_new_menu.json`, `m7_tabs_close.json`, `m7_tabs_pin.json`, `m7_tabs_overflow.json`, `m7_keyboard_tab_reorder.json`, `m7_top_new_session.json`; `tabs.switch_*`, `tabs.move_left/right`, preserved worktree notice, bounded `virtual_cols` mounting |
| PR / agent session tabs | `m7_tabs.rs`, `m7_workspace_bar.rs` | `m7_tabs_pr_session.json`, `m7_tabs_agent_session.json`, `m7_tabs_agent_panel.json`, `m7_badge_jump.json`, `m7_rail_agent.json`; `#` / `*` kind icons, CI/review/agent-findings badge cues and jump targets, capability skip reasons |
| Assign file / hunk / line to lane (drag + keyboard) | `m7_assignment.rs`, `m7_unassigned.rs`, `m7_keyboard_a11y.rs` | `m7_assignment_drag_file.json`, `m7_assignment_drag_hunk.json`, `m7_assignment_drag_line.json`, `m7_assignment_palette_assign.json`, `m7_assignment_palette_unassign.json`, `m7_unassigned_keyboard_alt.json`, `m7_keyboard_assign.json`; exact working-tree byte preservation and conflict surfacing |
| Absorb into commit | `m7_absorb.rs`, `m7_unassigned.rs` | `m7_absorb_drag_preview.json`, `m7_absorb_drag_apply.json`, `m7_absorb_conflict_resolve.json`, `m7_absorb_undo.json`, `m7_unassigned_drag_hunk_absorb.json`, `m7_keyboard_absorb.json`; exact diff preview, restacked commits, published-history approval, one-click undo |
| Create dependent stack | `m7_stacked_lanes.rs`, `m7_workspace_bar.rs` | `m7_stack_create_child.json`, `m7_stack_confirm_child.json`, `m7_stack_drag_move.json`, `m7_stack_keyboard_restack.json`, `m7_stack_pr_badges.json`; child-branch approval, backup ref, wiremock stacked PR badges |
| Commit rubbing (edit / uncommit / squash / split / reorder) | `m7_commit_card_actions.rs` | `m7_commit_card_expand.json`, `m7_commit_card_edit.json`, `m7_commit_card_edit_apply.json`, `m7_commit_card_uncommit.json`, `m7_commit_card_squash.json`, `m7_commit_card_split.json`, `m7_commit_card_reorder.json`, `m7_commit_card_drag_squash.json`, `m7_commit_card_undo.json`; card action keys, rewrite previews, applied Git state, `lane-undo-rewrite` |
| Edit mode enter / save / cancel | `m7_edit_mode.rs`, `m7_keyboard_a11y.rs` | `m7_edit_mode_enter.json`, `m7_edit_mode_save.json`, `m7_edit_mode_cancel.json`, `m7_edit_mode_undo.json`, `m7_keyboard_edit_mode.json`; exact working-tree restoration on cancel, conflict resolver, dependent rebase |
| Apply / unapply lane | `m7_apply_unapply.rs`, `m7_lane_cards.rs` | `m7_apply_lane_preview.json`, `m7_apply_lane_confirm.json`, `m7_unapply_lane_preview.json`, `m7_unapply_lane_confirm.json`, `m7_apply_two_lanes.json`; stock-Git safety notice, exact bytes, overlap refusal, timeline undo |
| Pre-push risk + verify gate per session | `m7_prepush.rs`, `m7_tabs.rs` | Inline replays (`badges`, `drawer`, `blocked`, `session-marks`, `warned`, `pushed`) over bare remotes; `risk` / `verify` tab badges, `review-*` drawer keys, failed verify blocks push, session-scoped reviewed marks, two-step confirm |
| Timeline undo | `m7_operations_timeline.rs`, `m7_absorb.rs`, `m7_apply_unapply.rs`, `m7_commit_card_actions.rs`, `m7_edit_mode.rs` | `m7_keyboard_timeline.json`, `m7_rail_operations.json`, inline timeline scripts; preview, session filter, keyboard navigation, plain-language revert, unsafe-revert refusal, exact restored Git/jj state |
| jj lane adaptation | `m7_jj_capabilities.rs`, `m7_assignment.rs`, `m7_operations_timeline.rs` | `m7_jj_split.json`, `m7_assignment_jj_file.json`, `m7_assignment_jj_roundtrip.json`; `@` / local bookmarks, no fake Git staging UI, split/restore/squash/absorb mapping, op-log undo (skips cleanly when `jj` is unavailable) |
| Split view | `m7_focus_pane.rs`, `m7_keyboard_a11y.rs` | `m7_keyboard_split.json`, inline focus-pane scripts, `m7_focus_huge_scroll.json`; focused split pane, staged/unstaged/outgoing sources, side-by-side review, reviewed marks, bounded huge-diff streaming |

Supporting M7 scenarios cover theme/contrast (`m7_theme.rs`), Ubuntu headerbar and desktop
integration (`m7_desktop_chrome.rs`), lane cards and commit rails (`m7_lane_cards.rs`), unassigned
changes column (`m7_unassigned.rs`), session persistence/restore (`m7_persist.rs`), agent task tabs
with approvals and checkpoints (`m7_agent_task.rs`), virtualization/memory node-count bounds
(`m7_performance.rs`), workspace bar and navigation rail (`m7_workspace_bar.rs`), and grouped
keyboard map/accessibility (`m7_keyboard_a11y.rs`).

## Reviewing snapshot diffs in PRs

1. Run the suite locally with `HALLMARK_E2E_OUT` and `HALLMARK_UPDATE_SNAPSHOTS=1` when changing
   UI rendering, input scripts or fixtures.
2. Review `git diff --stat` and the binary PNG diffs in `tests/e2e/snapshots/<scenario>/<os>/`.
   Confirm that changes match the intended UI change and that element-tree assertions still hold.
3. In the PR, check the `e2e (<os>)` jobs in `.github/workflows/e2e.yml`. Each job uploads
   `e2e-snapshots-<os>` containing all generated PNGs, element trees and scripts. Download the
   artifact to inspect any unexpected render directly.
4. If only one OS's PNG changes (for example font smoothing or DPI), regenerate that OS's
   baseline on the matching runner and commit it under that OS's directory only.

## Platform-specific baselines

| OS | Baseline directory | Notes |
|---|---|---|
| Linux | `snapshots/<scenario>/linux/` | CI runner `ubuntu-latest`; Rune CPU painter with `WindfoilChromium` font smoothing. |
| macOS | `snapshots/<scenario>/macos/` | CI runner `macos-15-intel`; CoreGraphics font smoothing, Metal/CPU fallback. |
| Windows | `snapshots/<scenario>/windows/` | CI runner `windows-latest`; `WindfoilChromium` smoothing, CRLF-sensitive fixtures. |

Rune's CPU painter is used in headless mode, so no display server or GPU is required, but PNG
bytes are **not** portable between platforms: font smoothing, line metrics and OS text shaping
differ (see ADR 0001). Element-tree assertions and PNG dimensions are cross-platform; PNG byte
comparison is intentionally scoped to the matching `<os>` baseline. `docs/PLAN.md` tracks the
platform-specific rendering budget (CRLF, case sensitivity, symlinks, keyring, sockets/named
pipes).

## CI

`.github/workflows/e2e.yml` runs on every pull request and on pushes to `main`:

- Three-OS matrix (`ubuntu-latest`, `macos-15-intel`, `windows-latest`), each installing
  `jj` v0.48.0 via `.github/actions/setup-jj` and Linux runtime libraries where required.
- `cargo build -p hallmark-app --locked` followed by
  `cargo test -p hallmark-app --test e2e --locked -- --nocapture` with `HALLMARK_E2E_OUT` set.
- `python3 scripts/e2e/check_snapshots.py "$HALLMARK_E2E_OUT"` and artifact upload of all
  generated PNG/tree/script captures for review.
- A `snapshot-baselines` job on all three OSes that regenerates per-OS PNG baselines with
  `HALLMARK_UPDATE_SNAPSHOTS=1` and uploads `e2e-baselines-<os>` for review.
- `.github/workflows/contrast.yml` additionally enforces the automated contrast gate and
  High Contrast headless snapshots on every PR and push to `main`.
