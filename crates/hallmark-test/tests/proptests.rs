//! Property-based self-tests over the harness strategies.

use hallmark_test::git::GitFixture;
use hallmark_test::proptest::prelude::*;
use hallmark_test::strategy::{
    DiffLineKind, binary_content, diff_spec, history_spec, text_content, unified_diff,
};

proptest! {
    #[test]
    fn unified_diff_render_is_well_formed(spec in diff_spec()) {
        let rendered = spec.unified();
        let eol = spec.line_ending.as_str();
        if spec.binary {
            let expected = format!(
                "Binary files a/{} and b/{} differ{}",
                spec.old_path, spec.new_path, eol
            );
            prop_assert_eq!(rendered, expected);
        } else {
            let header = format!(
                "--- a/{}{}+++ b/{}{}",
                spec.old_path, eol, spec.new_path, eol
            );
            prop_assert!(rendered.starts_with(&header), "missing diff header: {}", rendered);
            let old_count = spec
                .lines
                .iter()
                .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Removed))
                .count();
            let new_count = spec
                .lines
                .iter()
                .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Added))
                .count();
            let hunk = format!("@@ -1,{} +1,{} @@{}", old_count, new_count, eol);
            prop_assert!(rendered.contains(&hunk), "missing hunk header: {}", rendered);
            for line in &spec.lines {
                if line.kind != DiffLineKind::HunkHeader {
                    let body = format!("{}{}", line.kind.prefix(), line.text);
                    prop_assert!(rendered.contains(&body), "missing diff line: {}", body);
                }
            }
            if spec.no_newline_at_eof && !spec.lines.is_empty() {
                prop_assert!(!rendered.ends_with(eol));
            } else if !spec.lines.is_empty() {
                prop_assert!(rendered.ends_with(eol));
            }
        }
    }

    #[test]
    fn unified_diff_strategy_produces_diff_headers(diff in unified_diff()) {
        prop_assert!(
            diff.starts_with("--- a/") || diff.starts_with("Binary files a/"),
            "unexpected diff: {}",
            diff
        );
    }

    #[test]
    fn text_content_has_consistent_line_endings(text in text_content(), binary in binary_content()) {
        prop_assert!(binary.len() <= 64);
        prop_assert!(text.iter().all(|&b| b == b'\r' || b == b'\n' || (0x20..=0x7e).contains(&b)));
        if text.contains(&b'\r') {
            for (i, &byte) in text.iter().enumerate() {
                if byte == b'\r' {
                    prop_assert_eq!(text.get(i + 1), Some(&b'\n'));
                } else if byte == b'\n' {
                    prop_assert_eq!((i > 0).then(|| text.get(i - 1)), Some(Some(&b'\r')));
                }
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    #[test]
    fn generated_histories_materialize_to_clean_repositories(spec in history_spec(2)) {
        let fixture = GitFixture::new().expect("fixture");
        let result = fixture.scripted_history("pbt", &spec);
        prop_assert!(result.is_ok(), "materialize failed: {:?}", result.err());
        let repo = result.expect("repo");
        prop_assert_eq!(repo.commit_oids().expect("oids").len(), 1 + spec.commits.len());
        prop_assert_eq!(repo.log().expect("log").len(), 1 + spec.commits.len());
        prop_assert!(repo.status().expect("status").is_empty());
    }
}
