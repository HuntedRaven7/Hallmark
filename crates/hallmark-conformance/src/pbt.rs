//! Fixed-seed `proptest` configuration and pure generators for diff/PBT invariants (#71).
//!
//! Every property in this crate uses [`config`], which pins the RNG seed so CI runs on
//! Linux, macOS and Windows generate identical cases. Setting
//! `HALLMARK_PBT_EXTENDED=1` multiplies the case count for the nightly extended run.
//! Failures persist under `proptest-regressions/` so shrinking produces readable,
//! replayable repros.

use hallmark_core::{Hunk, LineKind};
use hallmark_test::strategy::{LineEnding, text_line};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;

/// Stable seed shared by all property tests in this crate.
pub const FIXED_SEED: u64 = 0x4841_4C4D_4152_4B31;

/// Environment variable that enables the extended nightly case count.
pub const EXTENDED_ENV: &str = "HALLMARK_PBT_EXTENDED";

/// Multiplier applied to every property when the extended run is enabled.
pub const EXTENDED_MULTIPLIER: u32 = 8;

/// Whether the extended nightly property run is active.
#[must_use]
pub fn extended() -> bool {
    std::env::var(EXTENDED_ENV).is_ok_and(|value| {
        value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
    })
}

/// Deterministic proptest configuration for `base_cases` generated examples.
#[must_use]
pub fn config(base_cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases: if extended() {
            base_cases.saturating_mul(EXTENDED_MULTIPLIER)
        } else {
            base_cases
        },
        rng_seed: RngSeed::Fixed(FIXED_SEED),
        ..ProptestConfig::default()
    }
}

/// Render core line texts (without LF, but retaining a CR for CRLF lines) into
/// raw file contents, preserving CRLF endings and an optional missing final LF.
///
/// Lines are joined with LF only because a CR from CRLF is already part of each
/// line's `text`, matching [`Hunk::apply_to_text`].
#[must_use]
pub fn render_content(lines: &[String], no_eof: bool) -> String {
    let mut out = lines.join("\n");
    if !no_eof && !lines.is_empty() {
        out.push('\n');
    }
    out
}

/// A generated single-hunk text edit together with the raw old/new file contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub old: String,
    pub new: String,
    pub hunk: Hunk,
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
    pub ending: LineEnding,
    pub no_eof: bool,
}

fn core_line(raw: &str, ending: LineEnding) -> String {
    let mut line = raw.trim_end_matches('\r').to_owned();
    if ending == LineEnding::Crlf {
        line.push('\r');
    }
    line
}

/// Generate a valid `Hunk` plus the exact old/new file contents it transforms.
///
/// Covers LF and CRLF line endings and files with no trailing LF, so both
/// `Hunk::apply_to_text` and real `git` staging can be exercised with the same
/// generated data. Line texts retain the CR of CRLF lines as required by the
/// `hallmark-core` diff invariant.
pub fn text_edit() -> impl Strategy<Value = TextEdit> {
    (
        prop::collection::vec(text_line(), 0..=2),
        prop::collection::vec(text_line(), 0..=3),
        prop::collection::vec(text_line(), 0..=3),
        prop::collection::vec(text_line(), 0..=2),
        ending(),
        any::<bool>(),
    )
        .prop_map(|(prefix, removed, added, suffix, ending, no_eof)| {
            let mut pairs: Vec<(LineKind, String)> = Vec::new();
            for line in &prefix {
                pairs.push((LineKind::Context, core_line(line, ending)));
            }
            for line in &removed {
                pairs.push((LineKind::Removed, core_line(line, ending)));
            }
            for line in &added {
                pairs.push((LineKind::Added, core_line(line, ending)));
            }
            for line in &suffix {
                pairs.push((LineKind::Context, core_line(line, ending)));
            }
            let borrowed: Vec<(LineKind, &str)> = pairs
                .iter()
                .map(|(kind, text)| (*kind, text.as_str()))
                .collect();
            let hunk = Hunk::from_parts(1, 1, None, &borrowed);
            let old_lines: Vec<String> = hunk.old_lines().into_iter().map(str::to_owned).collect();
            let new_lines: Vec<String> = hunk.new_lines().into_iter().map(str::to_owned).collect();
            let old = render_content(&old_lines, no_eof);
            let new = render_content(&new_lines, no_eof);
            TextEdit {
                old,
                new,
                hunk,
                old_lines,
                new_lines,
                ending,
                no_eof,
            }
        })
        .prop_filter("hunk must contain at least one line", |edit| {
            !edit.hunk.lines.is_empty()
        })
        // `Hunk::apply_to_text` treats `""` as zero lines, whereas a trailing LF
        // requires a final empty element in `split('\n')`. Exclude empty sides
        // and single-empty-line sides from text-level properties; line-level
        // properties and real Git staging still cover those edge cases.
        .prop_filter("empty side is ambiguous for apply_to_text", |edit| {
            !edit.old.is_empty()
                && !edit.new.is_empty()
                && !((edit.old_lines.len() == 1 && edit.old_lines[0].is_empty())
                    || (edit.new_lines.len() == 1 && edit.new_lines[0].is_empty()))
        })
}

/// Strategy for `\n` vs `\r\n` line endings.
pub fn ending() -> impl Strategy<Value = LineEnding> {
    prop_oneof![
        3 => Just(LineEnding::Lf),
        1 => Just(LineEnding::Crlf),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    proptest! {
        #![proptest_config(config(32))]

        #[test]
        fn generated_text_edit_round_trips(edit in text_edit()) {
            prop_assert!(edit.hunk.validate().is_ok());
            prop_assert_eq!(
                &edit.hunk.apply_to_lines(&edit.old_lines).expect("apply lines"),
                &edit.new_lines
            );
            prop_assert_eq!(
                &edit.hunk
                    .reversed()
                    .apply_to_lines(&edit.new_lines)
                    .expect("reverse lines"),
                &edit.old_lines
            );
            prop_assert_eq!(
                &edit.hunk.apply_to_text(&edit.old).expect("apply"),
                &edit.new
            );
            prop_assert_eq!(
                &edit.hunk.reversed().apply_to_text(&edit.new).expect("reverse"),
                &edit.old
            );
            prop_assert_eq!(&edit.hunk.reversed().reversed().lines, &edit.hunk.lines);
        }
    }

    #[test]
    fn config_uses_fixed_seed() {
        assert_eq!(config(16).rng_seed, RngSeed::Fixed(FIXED_SEED));
        assert_eq!(config(16).cases, 16);
    }
}
