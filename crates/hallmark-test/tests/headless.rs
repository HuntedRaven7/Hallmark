//! Harness self-tests for the headless Rune helper.

use std::fs;

use hallmark_test::git::GitFixture;
use hallmark_test::headless::{
    ElementTree, HeadlessApp, InputScript, PngImage, assert_png_diff, assert_png_eq,
    assert_png_size, hallmark_app_binary,
};

fn minimal_png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(&13u32.to_be_bytes()); // IHDR length
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]); // bit depth, colour type, compression, filter, interlace
    bytes.extend_from_slice(&[0; 4]); // CRC placeholder
    bytes
}

#[test]
fn input_script_builds_rune_compatible_json() {
    let mut script = InputScript::new();
    script
        .focus_key(0.0, "search-input")
        .text(0.05, "abc")
        .key(0.2, "Enter")
        .tap(0.3, "commit-ok")
        .wheel(0.4, "diff-viewport", 0.0, -800.0)
        .shortcut(0.5, "cmd+k");

    assert_eq!(script.steps().len(), 6);
    let json = script.to_json().expect("serialize script");
    let parsed = InputScript::from_json(&json).expect("parse script");
    assert_eq!(parsed, script);
    assert_eq!(script.steps()[4]["type"], "wheel");
    assert_eq!(script.steps()[4]["key"], "diff-viewport");
    assert_eq!(script.steps()[4]["dy"], -800.0);
    assert_eq!(script.steps()[1]["type"], "type");
    assert_eq!(script.steps()[1]["text"], "abc");

    let wrapped = InputScript::from_json(&format!(r#"{{"events": {json}}}"#)).expect("wrapped");
    assert_eq!(wrapped, script);
    assert!(InputScript::from_json("{}").is_err());
}

#[test]
fn element_tree_assertions_check_keys_text_and_warnings() {
    let json = r#"{
      "t": 0.25,
      "viewport": [900, 640],
      "scale": 2,
      "elements": [
        {"path": "/0", "key": "hallmark-window", "role": "window"},
        {"path": "/0/0", "key": "diff-title", "text": "Hallmark — Diff", "rect": [0, 0, 900, 44]},
        {"path": "/0/1", "key": "diff-line-count", "label": "2000 lines", "focused": true}
      ],
      "warnings": []
    }"#;
    let tree = ElementTree::from_json(json).expect("parse tree");
    assert_eq!(tree.t, 0.25);
    assert_eq!(tree.viewport, Some([900.0, 640.0]));
    assert_eq!(tree.scale, Some(2.0));
    assert_eq!(
        tree.keys(),
        vec!["hallmark-window", "diff-title", "diff-line-count"]
    );
    assert_eq!(tree.text_for_key("diff-title"), Some("Hallmark — Diff"));
    assert_eq!(
        tree.by_key("diff-line-count").and_then(|e| e.focused),
        Some(true)
    );
    assert_eq!(
        tree.by_key("diff-title").and_then(|e| e.rect),
        Some([0.0, 0.0, 900.0, 44.0])
    );

    tree.assert_key("hallmark-window").expect("key");
    tree.assert_text("diff-title", "Hallmark — Diff")
        .expect("text");
    tree.assert_text_contains("diff-line-count", "2000")
        .expect("contains");
    tree.assert_any_text("Hallmark").expect("any text");
    tree.assert_no_warnings().expect("no warnings");
    assert!(tree.assert_key("missing").is_err());
    assert!(tree.assert_text("diff-title", "wrong").is_err());
    assert!(tree.assert_text_contains("missing", "x").is_err());
    assert!(tree.assert_any_text("absent").is_err());

    let warned = ElementTree::from_json(r#"{"elements": [], "warnings": ["duplicate key"]}"#)
        .expect("parse warned tree");
    assert!(warned.assert_no_warnings().is_err());
}

#[test]
fn png_validation_and_snapshot_comparison() {
    let fixture = GitFixture::new().expect("fixture");
    let a = fixture.root().join("a.png");
    let b = fixture.root().join("b.png");
    fs::write(&a, minimal_png(900, 640)).expect("write a");
    fs::write(&b, minimal_png(900, 640)).expect("write b");

    let image = PngImage::from_file(&a).expect("parse png");
    assert_eq!((image.width, image.height), (900, 640));
    assert_png_size(&a, 900, 640).expect("size");
    assert!(PngImage::parse("bad.png", b"not a png".to_vec()).is_err());
    assert!(PngImage::parse("zero.png", minimal_png(0, 10)).is_err());

    if !hallmark_test::headless::update_snapshots_requested() {
        assert_png_eq(&a, &b).expect("identical PNGs");
        fs::write(&b, minimal_png(900, 641)).expect("write different b");
        assert!(assert_png_eq(&a, &b).is_err());
        assert!(assert_png_size(&b, 900, 640).is_err());
        assert_png_diff(&a, &b).expect("different PNGs");
    }
}

#[test]
fn headless_app_captures_png_tree_and_scripted_scroll() {
    // The app binary is built by `cargo test --workspace`; skip with a clear message if absent.
    let Ok(app) = HeadlessApp::discover() else {
        eprintln!(
            "skipping headless E2E self-test: {}",
            hallmark_app_binary().unwrap_err()
        );
        return;
    };
    let fixture = GitFixture::new().expect("fixture");
    let baseline_dir = fixture.root().join("baseline");
    let baseline = app
        .clone()
        .size(640, 480)
        .scale(1.0)
        .theme("dark")
        .capture(&baseline_dir)
        .expect("capture baseline");

    let tree = baseline.tree().expect("element tree");
    tree.assert_key("hallmark-window").expect("window key");
    tree.assert_key("diff-header").expect("header key");
    tree.assert_key("diff-viewport").expect("viewport key");
    tree.assert_key("diff-title").expect("title key");
    tree.assert_text_contains("diff-line-count", "lines")
        .expect("line count text");
    tree.assert_any_text("Hallmark").expect("title text");
    tree.assert_no_warnings().expect("no layout warnings");
    assert_png_size(&baseline.snap_path, 640, 480).expect("scaled PNG dimensions");

    let mut script = InputScript::new();
    script.wheel(0.10, "diff-viewport", 0.0, -800.0);
    let scrolled_dir = fixture.root().join("scrolled");
    let scrolled = app
        .size(640, 480)
        .scale(1.0)
        .frames(8)
        .every(2)
        .run_script(&script, &scrolled_dir)
        .expect("capture scrolled");
    assert_eq!(
        scrolled.script_path.as_deref(),
        Some(scrolled_dir.join("script.json").as_path())
    );
    scrolled
        .tree()
        .expect("scrolled tree")
        .assert_no_warnings()
        .expect("no warnings");
    assert_png_diff(&scrolled.snap_path, &baseline.snap_path).expect("scroll changed the PNG");
}
