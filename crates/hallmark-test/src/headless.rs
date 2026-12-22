//! Headless Rune E2E helper built on `hallmark-app`'s `--snap`, `--tree`, `--script` flags.
//!
//! See `docs/adr/0001-rune-platform.md` for the verified Rune headless behaviour: `--snap`
//! renders to PNG and `--tree` dumps the keyed element tree without a display server or GPU;
//! `--script` replays timestamped input events from JSON (for example
//! `[{"t": 0.1, "type": "wheel", "key": "diff-viewport", "dy": -800}]`).

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Result, TestError};
use crate::process;

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Finds the built `hallmark-app` executable (debug or release, including `.exe` on Windows).
///
/// Run `cargo build -p hallmark-app` first if the binary has not been built yet.
pub fn hallmark_app_binary() -> Result<PathBuf> {
    if let Some(bin) = std::env::var_os("CARGO_BIN_EXE_hallmark-app") {
        let path = PathBuf::from(bin);
        if path.is_file() {
            return Ok(path);
        }
    }
    let exe_name = format!("hallmark-app{}", std::env::consts::EXE_SUFFIX);
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR") {
        roots.push(PathBuf::from(dir));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(deps) = exe.parent()
        && let Some(profile) = deps.parent()
    {
        roots.push(profile.to_path_buf());
    }
    if let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") {
        for ancestor in Path::new(&manifest_dir).ancestors() {
            roots.push(ancestor.join("target"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd.join("target"));
    }
    for root in roots {
        for profile in ["debug", "release"] {
            let candidate = root.join(profile).join(&exe_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(TestError::MissingTool(
        "hallmark-app binary; run `cargo build -p hallmark-app`".to_owned(),
    ))
}

/// A timestamped Rune input script (serialized as the JSON array expected by `--script`).
///
/// Convenience builders cover the common gestures; [`InputScript::step`] accepts any raw Rune
/// event object for less common input types.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputScript(Vec<Value>);

impl InputScript {
    /// Empty script.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Parses a JSON script (array of events, or `{"events": [...]}`).
    pub fn from_json(text: &str) -> Result<Self> {
        let value: Value = serde_json::from_str(text)?;
        let steps = match value {
            Value::Array(steps) => steps,
            Value::Object(mut map) => match map.remove("events") {
                Some(Value::Array(steps)) => steps,
                _ => {
                    return Err(TestError::Snapshot(
                        "script object needs an events array".into(),
                    ));
                }
            },
            _ => {
                return Err(TestError::Snapshot(
                    "script must be a JSON array of events".into(),
                ));
            }
        };
        Ok(Self(steps))
    }

    /// Appends a raw Rune script event object.
    pub fn step(&mut self, event: Value) -> &mut Self {
        self.0.push(event);
        self
    }

    /// Taps the element with `key` at time `t` seconds.
    pub fn tap(&mut self, t: f64, key: &str) -> &mut Self {
        self.step(json!({"t": t, "type": "tap", "key": key}))
    }

    /// Sends a wheel delta at the element with `key` (negative `dy` scrolls down in Rune).
    pub fn wheel(&mut self, t: f64, key: &str, dx: f64, dy: f64) -> &mut Self {
        self.step(json!({"t": t, "type": "wheel", "key": key, "dx": dx, "dy": dy}))
    }

    /// Presses a named key (for example `"Escape"` or `"Enter"`).
    pub fn key(&mut self, t: f64, name: &str) -> &mut Self {
        self.step(json!({"t": t, "type": "key", "name": name}))
    }

    /// Types `text` into the currently focused element.
    pub fn text(&mut self, t: f64, text: &str) -> &mut Self {
        self.step(json!({"t": t, "type": "type", "text": text}))
    }

    /// Triggers a shortcut chord (for example `"cmd+k"`).
    pub fn shortcut(&mut self, t: f64, chord: &str) -> &mut Self {
        self.step(json!({"t": t, "type": "shortcut", "chord": chord}))
    }

    /// Focuses the element with `key` before typing.
    pub fn focus_key(&mut self, t: f64, key: &str) -> &mut Self {
        self.step(json!({"t": t, "type": "focus_key", "key": key}))
    }

    /// Script steps in order.
    #[must_use]
    pub fn steps(&self) -> &[Value] {
        &self.0
    }

    /// Serialized JSON (pretty-printed).
    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(&self.0)?)
    }

    /// Writes the script to `path` for `--script`.
    pub fn write(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, self.to_json()?)?;
        Ok(())
    }
}

/// One element of Rune's `--tree` JSON dump.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Element {
    /// Hierarchical element path.
    pub path: String,
    /// Stable `.key(..)` assigned by the app, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Accessibility role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Rendered text content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Accessibility label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Test id.
    #[serde(default, rename = "testId", skip_serializing_if = "Option::is_none")]
    pub test_id: Option<String>,
    /// `[x, y, width, height]` in points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<[f64; 4]>,
    /// Whether the element currently has keyboard focus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused: Option<bool>,
}

impl Element {
    /// Text or label carried by this element, if any.
    #[must_use]
    pub fn text_content(&self) -> Option<&str> {
        self.text.as_deref().or(self.label.as_deref())
    }
}

/// Parsed Rune `--tree` element tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ElementTree {
    /// Capture time in seconds.
    #[serde(default)]
    pub t: f64,
    /// Viewport `[width, height]` in points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport: Option<[f64; 2]>,
    /// Device scale factor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    /// Mounted elements.
    #[serde(default)]
    pub elements: Vec<Element>,
    /// Layout/key warnings emitted by Rune.
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl ElementTree {
    /// Loads and parses a `--tree` JSON file.
    pub fn from_file(path: &Path) -> Result<Self> {
        Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
    }

    /// Parses `--tree` JSON text.
    pub fn from_json(text: &str) -> Result<Self> {
        Ok(serde_json::from_str(text)?)
    }

    /// Finds the first element carrying `key`.
    #[must_use]
    pub fn by_key(&self, key: &str) -> Option<&Element> {
        self.elements.iter().find(|e| e.key.as_deref() == Some(key))
    }

    /// All assigned keys in tree order.
    #[must_use]
    pub fn keys(&self) -> Vec<&str> {
        self.elements
            .iter()
            .filter_map(|e| e.key.as_deref())
            .collect()
    }

    /// Returns the text (or label) of the element with `key`.
    #[must_use]
    pub fn text_for_key(&self, key: &str) -> Option<&str> {
        self.by_key(key).and_then(Element::text_content)
    }

    /// Asserts that a keyed element is mounted; returns it for further checks.
    pub fn assert_key(&self, key: &str) -> Result<&Element> {
        self.by_key(key).ok_or_else(|| {
            let mut keys: Vec<&str> = self.keys();
            keys.sort_unstable();
            keys.dedup();
            TestError::Tree(format!(
                "missing element key {key:?}; mounted keys: {:?}",
                &keys[..keys.len().min(24)]
            ))
        })
    }

    /// Asserts that the keyed element's text/label equals `expected`.
    pub fn assert_text(&self, key: &str, expected: &str) -> Result<()> {
        let element = self.assert_key(key)?;
        let actual = element.text_content().unwrap_or("");
        if actual == expected {
            Ok(())
        } else {
            Err(TestError::Tree(format!(
                "element {key:?} text was {actual:?}, expected {expected:?}"
            )))
        }
    }

    /// Asserts that the keyed element's text/label contains `needle`.
    pub fn assert_text_contains(&self, key: &str, needle: &str) -> Result<()> {
        let element = self.assert_key(key)?;
        let actual = element.text_content().unwrap_or("");
        if actual.contains(needle) {
            Ok(())
        } else {
            Err(TestError::Tree(format!(
                "element {key:?} text {actual:?} does not contain {needle:?}"
            )))
        }
    }

    /// Asserts that any mounted element's text/label contains `needle`.
    pub fn assert_any_text(&self, needle: &str) -> Result<()> {
        if self
            .elements
            .iter()
            .any(|e| e.text_content().is_some_and(|t| t.contains(needle)))
        {
            Ok(())
        } else {
            Err(TestError::Tree(format!(
                "no element text contains {needle:?}"
            )))
        }
    }

    /// Asserts that Rune emitted no layout or duplicate-key warnings.
    pub fn assert_no_warnings(&self) -> Result<()> {
        if self.warnings.is_empty() {
            Ok(())
        } else {
            Err(TestError::Tree(format!(
                "element tree warnings: {:?}",
                self.warnings
            )))
        }
    }
}

/// A validated PNG image (signature, IHDR dimensions and raw bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PngImage {
    /// Path the PNG was loaded from.
    pub path: PathBuf,
    /// Complete PNG bytes.
    pub bytes: Vec<u8>,
    /// Pixel width from the IHDR chunk.
    pub width: u32,
    /// Pixel height from the IHDR chunk.
    pub height: u32,
}

impl PngImage {
    /// Validates and loads a PNG from `bytes` (associated with `path` for diagnostics).
    pub fn parse(path: impl Into<PathBuf>, bytes: Vec<u8>) -> Result<Self> {
        let path = path.into();
        if !bytes.starts_with(PNG_SIGNATURE) {
            return Err(TestError::Snapshot(format!(
                "{} is not a PNG (bad signature)",
                path.display()
            )));
        }
        if bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
            return Err(TestError::Snapshot("PNG is missing its IHDR chunk".into()));
        }
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if width == 0 || height == 0 {
            return Err(TestError::Snapshot("PNG has zero width or height".into()));
        }
        Ok(Self {
            path,
            bytes,
            width,
            height,
        })
    }

    /// Loads and validates a PNG file.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        Self::parse(path, fs::read(path)?)
    }
}

/// Returns `true` when `HALLMARK_UPDATE_SNAPSHOTS` requests overwriting PNG baselines.
#[must_use]
pub fn update_snapshots_requested() -> bool {
    std::env::var("HALLMARK_UPDATE_SNAPSHOTS").is_ok_and(|v| {
        let v = v.to_ascii_lowercase();
        matches!(v.as_str(), "1" | "true" | "yes" | "on")
    })
}

/// Asserts that `actual` and `baseline` PNGs are byte-identical.
///
/// Set `HALLMARK_UPDATE_SNAPSHOTS=1` to copy `actual` over `baseline` instead of comparing.
pub fn assert_png_eq(actual: &Path, baseline: &Path) -> Result<()> {
    if update_snapshots_requested() {
        if let Some(parent) = baseline.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(actual, baseline)?;
        return Ok(());
    }
    let actual = PngImage::from_file(actual)?;
    let baseline = PngImage::from_file(baseline)?;
    if actual.bytes == baseline.bytes {
        return Ok(());
    }
    let first_diff = actual
        .bytes
        .iter()
        .zip(&baseline.bytes)
        .position(|(a, b)| a != b);
    Err(TestError::Snapshot(format!(
        "PNG mismatch: {} ({}x{}, {} bytes) vs {} ({}x{}, {} bytes); first differing byte: {first_diff:?}",
        actual.path.display(),
        actual.width,
        actual.height,
        actual.bytes.len(),
        baseline.path.display(),
        baseline.width,
        baseline.height,
        baseline.bytes.len(),
    )))
}

/// Asserts that `actual` and `baseline` PNGs differ (for example after scripted input).
pub fn assert_png_diff(actual: &Path, baseline: &Path) -> Result<()> {
    let actual = PngImage::from_file(actual)?;
    let baseline = PngImage::from_file(baseline)?;
    if actual.bytes != baseline.bytes {
        Ok(())
    } else {
        Err(TestError::Snapshot(format!(
            "expected {} to differ from {}, but both are {} bytes",
            actual.path.display(),
            baseline.path.display(),
            actual.bytes.len()
        )))
    }
}

/// Asserts that a PNG has the expected pixel dimensions (remember Rune's default scale is 2).
pub fn assert_png_size(path: &Path, width: u32, height: u32) -> Result<()> {
    let png = PngImage::from_file(path)?;
    if png.width == width && png.height == height {
        Ok(())
    } else {
        Err(TestError::Snapshot(format!(
            "{} was {}x{}, expected {}x{}",
            path.display(),
            png.width,
            png.height,
            width,
            height
        )))
    }
}

/// Output of one headless `hallmark-app` capture.
#[derive(Clone, Debug)]
pub struct HeadlessRun {
    /// Parsed PNG snapshot, if `--snap` was requested.
    pub png: Option<PngImage>,
    /// Parsed element tree, if `--tree` was requested.
    pub tree: Option<ElementTree>,
    /// Path of the written PNG.
    pub snap_path: PathBuf,
    /// Path of the written element tree.
    pub tree_path: PathBuf,
    /// Path of the input script, if one was supplied.
    pub script_path: Option<PathBuf>,
    /// Captured standard output.
    pub stdout: String,
    /// Captured standard error.
    pub stderr: String,
}

impl HeadlessRun {
    /// Returns the element tree, or an error if no tree was written.
    pub fn tree(&self) -> Result<&ElementTree> {
        self.tree
            .as_ref()
            .ok_or_else(|| TestError::Tree("no element tree was captured".into()))
    }

    /// Returns the PNG image, or an error if no snapshot was written.
    pub fn png(&self) -> Result<&PngImage> {
        self.png
            .as_ref()
            .ok_or_else(|| TestError::Snapshot("no PNG snapshot was captured".into()))
    }
}

/// Builder that drives `hallmark-app --snap --tree [--script]` headlessly.
#[derive(Clone, Debug)]
pub struct HeadlessApp {
    binary: PathBuf,
    size: Option<(u32, u32)>,
    frames: Option<usize>,
    every: Option<usize>,
    script: Option<PathBuf>,
    settle: bool,
    scale: Option<f32>,
    theme: Option<String>,
    extra_args: Vec<OsString>,
    envs: Vec<(OsString, OsString)>,
}

impl HeadlessApp {
    /// Uses [`hallmark_app_binary`] to locate the built app executable.
    pub fn discover() -> Result<Self> {
        Ok(Self::new(hallmark_app_binary()?))
    }

    /// Uses an explicit `hallmark-app` executable path.
    #[must_use]
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            size: None,
            frames: None,
            every: None,
            script: None,
            settle: true,
            scale: None,
            theme: None,
            extra_args: Vec::new(),
            envs: Vec::new(),
        }
    }

    /// Sets the viewport size in points (`--size WxH`).
    #[must_use]
    pub fn size(mut self, width: u32, height: u32) -> Self {
        self.size = Some((width, height));
        self
    }

    /// Number of frames to capture (`--frames`).
    #[must_use]
    pub fn frames(mut self, frames: usize) -> Self {
        self.frames = Some(frames);
        self
    }

    /// Sample every `k`-th frame (`--every`).
    #[must_use]
    pub fn every(mut self, k: usize) -> Self {
        self.every = Some(k);
        self
    }

    /// Path to a Rune input script (`--script`).
    #[must_use]
    pub fn script_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.script = Some(path.into());
        self
    }

    /// Enables or disables `--settle` (enabled by default for deterministic captures).
    #[must_use]
    pub fn settle(mut self, enabled: bool) -> Self {
        self.settle = enabled;
        self
    }

    /// Device scale factor (`--scale`; Rune defaults to 2).
    #[must_use]
    pub fn scale(mut self, scale: f32) -> Self {
        self.scale = Some(scale);
        self
    }

    /// System appearance (`--theme dark|light`).
    #[must_use]
    pub fn theme(mut self, theme: impl Into<String>) -> Self {
        self.theme = Some(theme.into());
        self
    }

    /// Adds an extra CLI flag/value pair.
    #[must_use]
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.extra_args.push(arg.as_ref().to_os_string());
        self
    }

    /// Sets an extra environment variable for the app process.
    #[must_use]
    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.envs
            .push((key.as_ref().to_os_string(), value.as_ref().to_os_string()));
        self
    }

    /// Runs the app once with `--snap <dir>/snap.png --tree <dir>/tree.json` and returns both.
    pub fn capture(&self, output_dir: &Path) -> Result<HeadlessRun> {
        fs::create_dir_all(output_dir)?;
        let snap_path = output_dir.join("snap.png");
        let tree_path = output_dir.join("tree.json");
        let mut args: Vec<OsString> = vec![
            OsString::from("--snap"),
            snap_path.as_os_str().to_os_string(),
            OsString::from("--tree"),
            tree_path.as_os_str().to_os_string(),
        ];
        if self.settle {
            args.push(OsString::from("--settle"));
        }
        if let Some((w, h)) = self.size {
            args.push(OsString::from("--size"));
            args.push(OsString::from(format!("{w}x{h}")));
        }
        if let Some(frames) = self.frames {
            args.push(OsString::from("--frames"));
            args.push(OsString::from(frames.to_string()));
        }
        if let Some(every) = self.every {
            args.push(OsString::from("--every"));
            args.push(OsString::from(every.to_string()));
        }
        if let Some(script) = &self.script {
            args.push(OsString::from("--script"));
            args.push(script.as_os_str().to_os_string());
        }
        if let Some(scale) = self.scale {
            args.push(OsString::from("--scale"));
            args.push(OsString::from(scale.to_string()));
        }
        if let Some(theme) = &self.theme {
            args.push(OsString::from("--theme"));
            args.push(OsString::from(theme));
        }
        args.extend(self.extra_args.iter().cloned());

        let output = process::run_exe(&self.binary, output_dir, args, &self.envs)?;
        let png = if snap_path.is_file() {
            Some(PngImage::from_file(&snap_path)?)
        } else {
            None
        };
        let tree = if tree_path.is_file() {
            Some(ElementTree::from_file(&tree_path)?)
        } else {
            None
        };
        Ok(HeadlessRun {
            png,
            tree,
            snap_path,
            tree_path,
            script_path: self.script.clone(),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    /// Captures just the PNG snapshot.
    pub fn snapshot(&self, output_dir: &Path) -> Result<PngImage> {
        self.capture(output_dir)?.png().cloned()
    }

    /// Captures just the element tree.
    pub fn element_tree(&self, output_dir: &Path) -> Result<ElementTree> {
        self.capture(output_dir)?.tree().cloned()
    }

    /// Writes `steps` to `<output_dir>/script.json` and replays them during capture.
    pub fn run_script(&self, steps: &InputScript, output_dir: &Path) -> Result<HeadlessRun> {
        fs::create_dir_all(output_dir)?;
        let script_path = output_dir.join("script.json");
        steps.write(&script_path)?;
        self.clone().script_file(script_path).capture(output_dir)
    }
}
