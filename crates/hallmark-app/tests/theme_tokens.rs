//! Source lint and token-coverage gates for the Yaru skin (#138, ADR 0007).
//!
//! These unit tests guard the migration boundary: no painted UI module outside `theme.rs` may
//! call Rune's default palette (`tok::theme`, `tok::accent`, `tok::radius`) or embed inline
//! alpha tints / black scrim literals, and every [`ThemeTokens`] field must be covered by a
//! paint path, the contrast gate, or the shared [`PaintTokens`] bridge.

use std::fs;
use std::path::{Path, PathBuf};

use hallmark_app::theme::{
    Accent, FONT_MONO_CSS, FONT_SANS_CSS, FontStack, HallmarkTheme, PaintTokens, ThemeMode,
    ThemeTokens,
};

fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn source_files() -> Vec<(String, String)> {
    let mut files = Vec::new();
    for entry in fs::read_dir(src_dir()).expect("read hallmark-app src") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .expect("utf-8 filename")
            .to_owned();
        let text = fs::read_to_string(&path).expect("read source file");
        files.push((name, text));
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

#[test]
fn no_view_module_uses_rune_palette_or_inline_alpha_literals() {
    // `theme.rs` owns the serde-safe palette, the Rune conversion bridge and the shared
    // focus-ring helper; `syntax.rs` / `word_diff.rs` own the syntax/word-diff palette bridge.
    let forbidden = [
        "tok::theme",
        "tok::accent",
        "tok::radius",
        "Color::BLACK.alpha",
        "Color::WHITE.alpha",
        ".alpha(0.",
    ];
    for (name, text) in source_files() {
        if name == "theme.rs" {
            continue;
        }
        for needle in forbidden {
            assert!(
                !text.contains(needle),
                "{name} must read colors, radii, scrim and focus rings from ThemeTokens \
                 via state.theme.paint() (found {needle:?})"
            );
        }
    }
}

#[test]
fn paint_tokens_cover_every_theme_token_field() {
    assert_eq!(
        PaintTokens::field_names(),
        ThemeTokens::field_names(),
        "paint bridge must expose every ThemeTokens field"
    );
    assert_eq!(FONT_SANS_CSS, FontStack::default().css());
    assert_eq!(FONT_MONO_CSS, FontStack::mono().css());

    for mode in ThemeMode::ALL {
        for accent in Accent::ALL {
            for system_dark in [false, true] {
                let tokens = HallmarkTheme::resolve(mode, accent, system_dark).tokens;
                assert_eq!(
                    tokens.paint().to_theme_tokens(),
                    tokens,
                    "{mode:?}/{accent:?}/system_dark={system_dark} did not round-trip through PaintTokens"
                );
            }
        }
    }
}

fn contains_ident(text: &str, ident: &str) -> bool {
    let bytes = text.as_bytes();
    let needle = ident.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    bytes
        .windows(needle.len())
        .enumerate()
        .any(|(start, window)| {
            window == needle
                && (start == 0 || !is_ident(bytes[start - 1]))
                && (start + needle.len() == bytes.len() || !is_ident(bytes[start + needle.len()]))
        })
}

#[test]
fn every_token_is_referenced_by_a_render_path_or_contrast_gate() {
    let files = source_files();
    let paint_sources: String = files
        .iter()
        .filter(|(name, _)| {
            !matches!(
                name.as_str(),
                "theme.rs" | "contrast.rs" | "syntax.rs" | "word_diff.rs"
            )
        })
        .map(|(_, text)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let gate_source = files
        .iter()
        .find(|(name, _)| name == "contrast.rs")
        .map(|(_, text)| text.as_str())
        .expect("contrast.rs");
    let pair_names: Vec<&str> = HallmarkTheme::yaru_light()
        .tokens
        .contrast_pairs()
        .into_iter()
        .map(|pair| pair.name)
        .collect();

    for &field in ThemeTokens::field_names() {
        let in_render_path = contains_ident(&paint_sources, field);
        let in_contrast_gate = contains_ident(gate_source, field);
        let in_contrast_pairs = pair_names.iter().any(|name| name.contains(field));
        let is_typography_data = field.starts_with("font_");
        assert!(
            in_render_path || in_contrast_gate || in_contrast_pairs || is_typography_data,
            "ThemeTokens::{field} is not covered by any render path, contrast pair or font stack"
        );
    }

    // High Contrast shadows are suppressed and every built-in theme passes the token gate.
    assert!(hallmark_app::contrast::contrast_gate_violations().is_empty());
}
