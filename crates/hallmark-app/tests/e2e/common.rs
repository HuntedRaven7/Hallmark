//! Shared deterministic harness for the milestone E2E scenarios.
//!
//! Every scenario uses `hallmark_test::git::GitFixture` (sanitized environment, fixed identity
//! and monotonic timestamps) and passes an equally sanitized environment to the headless
//! `hallmark-app` binary. No real tokens, network access or interactive prompts are involved.
//!
//! PNG baselines are platform-specific because Rune's CPU painter and font smoothing differ
//! between Linux, macOS and Windows (see `docs/adr/0001-rune-platform.md`). A scenario compares
//! byte-for-byte only when a committed baseline exists for the current OS; otherwise it prints a
//! skip reason and still validates PNG dimensions, element-tree keys and accessibility warnings.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use hallmark_test::headless::{
    HeadlessApp, HeadlessRun, InputScript, assert_png_eq, assert_png_size,
};
use hallmark_test::{Result as TestResult, TestError};

/// Fixed fixture identity used for every git/jj commit.
pub const AUTHOR_NAME: &str = "Hallmark Test";
pub const AUTHOR_EMAIL: &str = "test@hallmark.invalid";
/// Fixed commit timestamp (`1700000000 +0000`) for commits written by the app itself.
pub const FIXED_DATE: &str = "1700000000 +0000";

/// Viewport size in points (Rune renders PNGs at scale 2 by default).
pub const VIEW_WIDTH: u32 = 900;
pub const VIEW_HEIGHT: u32 = 640;
pub const PNG_WIDTH: u32 = VIEW_WIDTH * 2;
pub const PNG_HEIGHT: u32 = VIEW_HEIGHT * 2;

/// Stable platform key for platform-specific snapshot baselines and artifacts.
#[must_use]
pub fn os_key() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "other"
    }
}

/// Committed PNG baselines live next to the scenarios, separated by OS.
#[must_use]
pub fn snapshots_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/e2e/snapshots")
}

/// Directory where capture artifacts are written for review in CI.
///
/// Set `HALLMARK_E2E_OUT` to export PNG/tree/script artifacts as CI artifacts; otherwise
/// captures go to a per-process temporary directory.
#[must_use]
pub fn artifact_root(scenario: &str) -> PathBuf {
    match std::env::var_os("HALLMARK_E2E_OUT") {
        Some(dir) => {
            let path = PathBuf::from(dir);
            // HeadlessApp::capture runs the app with cwd = output_dir, so artifact paths
            // must be absolute for --snap/--tree to land where HeadlessRun expects them.
            let path = if path.is_absolute() {
                path
            } else {
                std::env::current_dir().expect("current dir").join(path)
            };
            path.join(scenario).join(os_key())
        }
        None => std::env::temp_dir().join(format!(
            "hallmark-e2e-{}-{scenario}-{}",
            os_key(),
            std::process::id()
        )),
    }
}

fn empty_gitconfig() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let path = std::env::temp_dir().join(format!(
            "hallmark-e2e-empty-gitconfig-{}.gitconfig",
            std::process::id()
        ));
        fs::write(&path, b"").expect("write empty gitconfig");
        path
    })
    .clone()
}

/// Builds a sanitized, deterministic `HeadlessApp` invocation.
///
/// `HALLMARK_REPO` and `HALLMARK_VIEW` are set by the caller via [`HeadlessApp::env`] or
/// [`HeadlessApp::arg`]. Inherited git overrides are stripped by `hallmark-test`'s process
/// helper; fixed identity, UTC timezone and an in-memory Rune credential store are added here.
#[must_use]
pub fn app() -> HeadlessApp {
    HeadlessApp::discover()
        .expect("built hallmark-app binary (cargo build -p hallmark-app)")
        .size(VIEW_WIDTH, VIEW_HEIGHT)
        .settle(true)
        .theme("dark")
        .env("HALLMARK_E2E", "1")
        .env("RUNE_CREDENTIALS", "memory")
        .env("TZ", "UTC")
        .env("NO_COLOR", "1")
        .env("GIT_CONFIG_GLOBAL", empty_gitconfig())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
        .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
        .env("GIT_AUTHOR_DATE", FIXED_DATE)
        .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
        .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
        .env("GIT_COMMITTER_DATE", FIXED_DATE)
}

/// App configured to open `repo` (and optionally start on `view`: `changes`, `review`, `history`).
#[must_use]
pub fn repo_app(repo: &Path, view: Option<&str>) -> HeadlessApp {
    let mut builder = app().env("HALLMARK_REPO", repo);
    if let Some(view) = view {
        builder = builder.env("HALLMARK_VIEW", view);
    }
    builder
}

/// Path of a committed input script under `scripts/e2e/`.
#[must_use]
pub fn script_file(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/e2e")
        .join(name)
}

/// Reads a committed input script under `scripts/e2e/`.
#[must_use]
pub fn script(name: &str) -> InputScript {
    let path = script_file(name);
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    InputScript::from_json(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

/// Recognizes the intermittent Windows Rune headless crash (`0xC0000005`) that the packaging
/// smoke workflow also retries (see `.github/workflows/packaging-smoke.yml`).
fn is_windows_headless_flake(err: &TestError) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let TestError::Command(failure) = err else {
        return false;
    };
    let Some(status) = failure.status else {
        return false;
    };
    let text = format!("{status:?} {status}").to_ascii_lowercase();
    text.contains("0xc0000005") || text.contains("3221225477") || text.contains("-1073741819")
}

/// Runs a headless capture, retrying up to three times on the intermittent Windows Rune crash.
///
/// Shared by all M7 scenarios — including scripts constructed inline in Rust — so the bounded
/// retry applies uniformly across the three-OS CI matrix.
pub fn capture_retry(
    scenario: &str,
    name: &str,
    mut run: impl FnMut() -> TestResult<HeadlessRun>,
) -> HeadlessRun {
    for attempt in 1..=3 {
        match run() {
            Ok(result) => return result,
            Err(err) if attempt < 3 && is_windows_headless_flake(&err) => {
                eprintln!(
                    "RETRY [windows headless flake] {scenario}/{name} (attempt {attempt}): {err}"
                );
            }
            Err(err) => panic!("capture {scenario}/{name}: {err}"),
        }
    }
    unreachable!("capture_retry always returns or panics")
}

/// Captures `--snap` and `--tree` into `<artifact_root>/<scenario>/<os>/<name>/`.
pub fn capture(builder: &HeadlessApp, scenario: &str, name: &str) -> HeadlessRun {
    let dir = artifact_root(scenario).join(name);
    capture_retry(scenario, name, || builder.capture(&dir))
}

/// Captures a committed script under `scripts/e2e/` with `--frames` / `--every`.
pub fn capture_script(
    builder: &HeadlessApp,
    scenario: &str,
    name: &str,
    script_name: &str,
    frames: usize,
    every: usize,
) -> HeadlessRun {
    let dir = artifact_root(scenario).join(name);
    let steps = script(script_name);
    capture_inline(builder, scenario, name, &steps, frames, every)
}

/// Captures an inline `InputScript` into `<artifact_root>/<scenario>/<os>/<name>/`,
/// writing `script.json` alongside `snap.png` and `tree.json` and applying the bounded
/// Windows headless retry.
pub fn capture_inline(
    builder: &HeadlessApp,
    scenario: &str,
    name: &str,
    steps: &InputScript,
    frames: usize,
    every: usize,
) -> HeadlessRun {
    let dir = artifact_root(scenario).join(name);
    steps
        .write(&dir.join("script.json"))
        .expect("write scenario script");
    let app = builder
        .clone()
        .script_file(dir.join("script.json"))
        .frames(frames)
        .every(every);
    capture_retry(scenario, name, || app.capture(&dir))
}

/// Validates a capture (PNG size, no layout warnings) and compares it against the committed
/// baseline for the current OS when one exists.
///
/// Run with `HALLMARK_UPDATE_SNAPSHOTS=1` to regenerate the baseline for the current OS.
pub fn assert_snapshot(run: &HeadlessRun, scenario: &str, name: &str) {
    run.tree()
        .expect("element tree")
        .assert_no_warnings()
        .unwrap_or_else(|e| panic!("{scenario}/{name}: {e}"));
    let png = run.png().expect("PNG snapshot");
    assert_png_size(&png.path, PNG_WIDTH, PNG_HEIGHT)
        .unwrap_or_else(|e| panic!("{scenario}/{name}: {e}"));
    let baseline = snapshots_dir()
        .join(scenario)
        .join(os_key())
        .join(format!("{name}.png"));
    if hallmark_test::headless::update_snapshots_requested() {
        assert_png_eq(&run.snap_path, &baseline).expect("update PNG baseline");
        println!("UPDATED PNG baseline: {}", baseline.display());
    } else if baseline.is_file() {
        assert_png_eq(&run.snap_path, &baseline)
            .unwrap_or_else(|e| panic!("{scenario}/{name} baseline mismatch: {e}"));
    } else {
        eprintln!(
            "SKIP [baseline] {scenario}/{name} on {}: no committed PNG baseline at {}; \
             regenerate with HALLMARK_UPDATE_SNAPSHOTS=1",
            os_key(),
            baseline.display()
        );
    }
}

/// Prints a clear skip reason for a feature whose UI is still planned.
pub fn skip_planned(feature: &str, reason: &str) {
    eprintln!("SKIP [planned] {feature}: {reason}");
}

/// Whether the current app registers a command by id.
#[must_use]
pub fn has_command(id: &'static str) -> bool {
    hallmark_app::State::default().registry.get(id).is_some()
}

/// Dumps a capture's element tree text for readable assertion failures.
#[must_use]
pub fn tree_text(run: &HeadlessRun) -> String {
    run.tree()
        .expect("element tree")
        .elements
        .iter()
        .fold(String::new(), |mut acc, element| {
            if let Some(text) = element.text_content() {
                acc.push_str(text);
                acc.push('\n');
            }
            acc
        })
}
