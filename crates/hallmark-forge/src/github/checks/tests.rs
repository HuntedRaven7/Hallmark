//! Unit tests for CI status/annotations (#48) and the CI logs viewer (#49).

use hallmark_core::{CheckRun, CheckStatus, Diff, FileDiff, FileStatus, Hunk, LineKind};

use super::*;

fn check(
    id: &str,
    name: &str,
    status: CheckStatus,
    start: Option<i64>,
    end: Option<i64>,
) -> CheckRun {
    CheckRun {
        id: id.to_owned(),
        name: name.to_owned(),
        status,
        conclusion: None,
        url: Some(format!("https://github.com/acme/widget/actions/runs/{id}")),
        started_at: start,
        completed_at: end,
    }
}

fn annotation(check_id: &str, path: &str, line: u64, level: AnnotationLevel) -> CheckAnnotation {
    CheckAnnotation {
        check_id: check_id.to_owned(),
        path: path.to_owned(),
        start_line: line,
        end_line: line,
        level,
        message: format!("problem in {path} at {line}"),
        title: None,
    }
}

fn sample_diff() -> Diff {
    Diff {
        files: vec![FileDiff {
            path: "src/http/cache.rs".to_owned(),
            status: FileStatus::Modified,
            old_mode: None,
            new_mode: None,
            rename: None,
            binary: None,
            hunks: vec![Hunk::from_parts(
                1,
                1,
                Some("@@ -1,3 +1,3 @@".to_owned()),
                &[
                    (LineKind::Context, "fn get() {"),
                    (LineKind::Added, "    return cached;"),
                    (LineKind::Context, "}"),
                ],
            )],
            mode_change_only: false,
        }],
        truncated: false,
    }
}

#[test]
fn duration_and_check_status_classification() {
    assert_eq!(
        duration_secs(&check(
            "1",
            "unit",
            CheckStatus::Success,
            Some(100),
            Some(145)
        )),
        Some(45)
    );
    assert_eq!(
        duration_secs(&check("1", "unit", CheckStatus::Running, Some(100), None)),
        None
    );
    assert_eq!(
        duration_secs(&check(
            "1",
            "unit",
            CheckStatus::Success,
            Some(200),
            Some(100)
        )),
        None
    );
    assert!(is_failing(CheckStatus::Failure));
    assert!(is_failing(CheckStatus::TimedOut));
    assert!(!is_failing(CheckStatus::Cancelled));
    assert!(is_blocking(CheckStatus::Running));
    assert!(!is_blocking(CheckStatus::Skipped));
}

#[test]
fn required_checks_distinguish_required_and_optional() {
    let required = RequiredChecks::from_wire(&RequiredChecksWire {
        strict: Some(true),
        contexts: vec!["unit".to_owned(), "lint".to_owned()],
    });
    assert!(required.available);
    assert!(required.strict);
    assert!(required.is_required("unit"));
    assert!(required.is_required("UNIT"));
    assert!(required.is_required("lint (GitHub Actions)"));
    assert!(!required.is_required("optional-e2e"));

    let unavailable = RequiredChecks::default();
    assert!(!unavailable.is_required("unit"));
}

#[test]
fn report_counts_states_durations_and_required_readiness() {
    let required = RequiredChecks::from_wire(&RequiredChecksWire {
        strict: None,
        contexts: vec!["unit".to_owned(), "lint".to_owned()],
    });
    let checks = vec![
        check("1", "unit", CheckStatus::Success, Some(10), Some(70)),
        check("2", "lint", CheckStatus::Running, Some(20), None),
        check("3", "optional", CheckStatus::Failure, Some(20), Some(30)),
        check("4", "skipped", CheckStatus::Skipped, None, None),
    ];
    let annotations = vec![
        annotation("3", "src/http/cache.rs", 2, AnnotationLevel::Failure),
        annotation("3", "src/http/cache.rs", 99, AnnotationLevel::Warning),
        annotation("1", "src/http/cache.rs", 1, AnnotationLevel::Notice),
    ];
    let report = build_checks_report(&checks, &required, &annotations);
    assert_eq!(report.total, 4);
    assert_eq!(report.passed, 2);
    assert_eq!(report.failed, 1);
    assert_eq!(report.running, 1);
    assert_eq!(report.required, 2);
    assert_eq!(report.optional, 2);
    assert!(!report.required_passed, "required lint is still running");
    assert_eq!(report.checks[0].duration_secs, Some(60));
    assert_eq!(report.checks[0].requirement, CheckRequirement::Required);
    assert_eq!(report.checks[2].requirement, CheckRequirement::Optional);
    assert!(report.checks[2].failing);
    assert_eq!(
        report.checks[2].url(),
        Some("https://github.com/acme/widget/actions/runs/3")
    );

    let links = report.diff_links(&sample_diff());
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].path, "src/http/cache.rs");
    assert_eq!(links[0].line, 2);
    assert_eq!(links[0].check_name, "optional");
    assert_eq!(
        links[0].url.as_deref(),
        Some("https://github.com/acme/widget/actions/runs/3")
    );

    let required_ok = build_checks_report(
        &[
            check("1", "unit", CheckStatus::Success, Some(0), Some(1)),
            check("3", "optional", CheckStatus::Failure, Some(0), Some(1)),
        ],
        &required,
        &annotations,
    );
    assert!(required_ok.required_passed);
}

#[test]
fn maps_wire_annotations_defensively() {
    let raw = vec![
        AnnotationWire {
            path: "src/http/cache.rs".to_owned(),
            start_line: Some(0),
            end_line: Some(5),
            annotation_level: Some("FAILURE".to_owned()),
            message: Some("bad cache".to_owned()),
            title: Some("Cache".to_owned()),
            raw_details: None,
        },
        AnnotationWire {
            path: String::new(),
            start_line: Some(1),
            ..Default::default()
        },
    ];
    let mapped = map_annotations(&raw, "77");
    assert_eq!(mapped.len(), 1);
    assert_eq!(mapped[0].start_line, 1);
    assert_eq!(mapped[0].end_line, 5);
    assert_eq!(mapped[0].level, AnnotationLevel::Failure);
    assert_eq!(mapped[0].message, "bad cache");
}

#[test]
fn extracts_file_line_references_from_log_text() {
    let text = "src/http/cache.rs:42: error[E0308]: mismatched types\n  --> tests/ui.rs:7:3\nno ref here: nope\n";
    assert_eq!(
        extract_file_lines(text),
        vec![
            ("src/http/cache.rs".to_owned(), 42),
            ("tests/ui.rs".to_owned(), 7),
        ]
    );
}

#[test]
fn ansi_parser_produces_styled_spans_and_strips_other_escapes() {
    let line = "\x1b[32;1mgreen bold\x1b[0m plain \x1b[38;5;208morange\x1b[39m \x1b[38;2;255;0;0mred\x1b[0m\x1b[2K";
    let spans = parse_ansi_line(line);
    assert_eq!(spans.len(), 5);
    assert_eq!(spans[0].text, "green bold");
    assert_eq!(spans[0].style.fg, Some(2));
    assert!(spans[0].style.bold);
    assert_eq!(spans[1].text, " plain ");
    assert!(spans[1].style.is_plain());
    assert_eq!(spans[2].text, "orange");
    assert_eq!(spans[2].style.fg, Some(208));
    assert_eq!(spans[3].text, " ");
    assert!(spans[3].style.is_plain());
    assert_eq!(spans[4].text, "red");
    assert_eq!(spans[4].style.fg, Some(196));
    assert_eq!(strip_ansi(line), "green bold plain orange red");
}

#[test]
fn redaction_covers_secrets_tokens_and_auth_headers() {
    let raw = "Authorization: Bearer ghu_e2e_alice_example\n\
               ghp_0123456789abcdefghijklmnopqrstuvwxyz\n\
               x-access-token:github_pat_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
               custom: my-super-secret-value\n";
    let secrets = ["my-super-secret-value", "ghu_e2e_alice_example"];
    let safe = redact_tokens(raw, &secrets);
    assert!(!safe.contains("my-super-secret-value"));
    assert!(!safe.contains("ghu_e2e_alice_example"));
    assert!(!safe.contains("ghp_0123456789"));
    assert!(!safe.contains("github_pat_"));
    assert_eq!(safe.matches("<redacted>").count(), 4);

    let view = CiLogView::parse("5001", raw, &secrets, false);
    let serialized = format!("{:?} {}", view, serde_json::to_string(&view).unwrap());
    assert!(!serialized.contains("my-super-secret-value"));
    assert!(!serialized.contains("ghu_e2e_alice_example"));
}

#[test]
fn steps_search_and_viewport_handle_large_logs() {
    let mut text = String::new();
    for i in 0..1000 {
        text.push_str(&format!("line {i} alpha\n"));
    }
    let raw = format!(
        "2026-12-22T09:00:00Z ##[group]Run cargo test\n{text}2026-12-22T09:01:00Z ##[endgroup]\n2026-12-22T09:01:01Z ##[error]2 tests failed\n"
    );
    let mut view = CiLogView::parse("5001", &raw, &[], false);
    assert_eq!(view.lines.len(), 1003);
    assert_eq!(view.steps.len(), 2);
    assert!(view.steps[1].failed);
    assert_eq!(view.steps[0].title, "Run cargo test");
    assert_eq!(view.steps[1].line_start, 1003);
    assert_eq!(view.lines[0].step.as_deref(), Some("Run cargo test"));

    let hits = view.search("alpha", SearchOptions::default());
    assert_eq!(hits.len(), 1000);
    assert_eq!(hits[0].line, 2);
    assert_eq!(hits[0].column, 7);
    let limited = view.search(
        "ALPHA",
        SearchOptions {
            case_sensitive: true,
            max_matches: 3,
        },
    );
    assert!(limited.is_empty());

    // Collapsing the first step leaves only the step header and trailing error.
    assert!(view.toggle_step(0, true));
    assert_eq!(view.visible_rows().len(), 3);
    assert!(matches!(view.visible_rows()[0], LogRow::StepHeader(_)));
    assert!(matches!(view.visible_rows()[1], LogRow::StepHeader(_)));

    // Viewport renders only the requested window, regardless of total log size.
    view.toggle_step(0, false);
    let rows = view.viewport_rows(LogViewport::new(5, 10));
    assert_eq!(rows.len(), 10);
    assert!(matches!(rows[0], LogRow::Line(_)));
}

#[test]
fn accumulator_streams_partial_lines_across_chunks() {
    let mut acc = LogAccumulator::new("5001");
    acc.push("##[group]Build\nfirst line\npart", &[]);
    let (lines, steps) = acc.snapshot();
    assert_eq!(lines.len(), 2);
    assert_eq!(steps.len(), 1);

    acc.push("ial second\n##[endgroup]\n", &["secret-token"]);
    let view = acc.finish(&[]);
    assert_eq!(view.lines.len(), 4);
    assert_eq!(view.lines[2].plain_text(), "partial second");
    assert_eq!(view.steps.len(), 1);
    assert_eq!(view.steps[0].line_end, 4);
}
