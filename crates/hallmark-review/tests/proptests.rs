//! Property-based tests for the risk engine, fuzz harness and verification store.

use hallmark_core::{Diff, FileDiff, FileMode, FileStatus, Hunk, LineKind};
use hallmark_review::risk::{
    RefUpdate, RepoState, RiskConfig, RiskEngine, RiskThresholds, fuzz_risk_engine,
};
use hallmark_review::verify::{
    Verification, VerificationStatus, VerificationStore, VerifyCommand, VerifyConfig,
    VerifyRequest, VerifyRunner, VerifyTarget, diff_digest,
};
use proptest::prelude::*;

fn secret_strategy() -> impl Strategy<Value = String> {
    "[A-Za-z0-9+/=_-]{32,48}"
}

fn path_strategy() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("Cargo.toml".to_owned()),
        Just("Cargo.lock".to_owned()),
        Just("package.json".to_owned()),
        Just("tests/app.test.ts".to_owned()),
        Just("src/lib.rs".to_owned()),
        Just(".github/workflows/ci.yml".to_owned()),
        Just("scripts/run.sh".to_owned()),
        "[a-z]{1,6}\\.(rs|toml|lock|yml|json|ts)".prop_map(|s| format!("src/{s}")),
    ]
}

fn diff_line_strategy(secret: &str) -> impl Strategy<Value = (LineKind, String)> + use<> {
    let secret = secret.to_owned();
    prop_oneof![
        3 => Just((LineKind::Context, "fn main() {}".to_owned())),
        3 => prop_oneof![
            Just("#[test]".to_owned()),
            Just("#[ignore]".to_owned()),
            Just("it.skip('x');".to_owned()),
            Just("serde = \"1\"".to_owned()),
            Just("run: cargo test".to_owned()),
            Just("api_key = \"example_placeholder_value_000000\"".to_owned()),
        ].prop_map(|text| (LineKind::Added, text)),
        2 => prop_oneof![
            Just("#[test] fn test_a() {}".to_owned()),
            Just("fn previous() {}".to_owned()),
        ].prop_map(|text| (LineKind::Removed, text)),
        2 => Just((LineKind::Added, format!("const TOKEN = \"{secret}\";"))),
    ]
}

fn diff_strategy(secret: &str) -> impl Strategy<Value = Diff> + use<> {
    (
        prop::collection::vec(path_strategy(), 0..6),
        prop::collection::vec(diff_line_strategy(secret), 0..12),
        prop::option::of(prop_oneof![
            Just((Some(FileMode::Regular), Some(FileMode::Executable))),
            Just((Some(FileMode::Regular), Some(FileMode::Symlink))),
            Just((None, None)),
        ]),
    )
        .prop_map(|(paths, lines, modes)| {
            let refs: Vec<(LineKind, &str)> = lines
                .iter()
                .map(|(kind, text)| (*kind, text.as_str()))
                .collect();
            let hunk = Hunk::from_parts(1, 1, None, &refs);
            Diff {
                files: paths
                    .into_iter()
                    .enumerate()
                    .map(|(index, path)| FileDiff {
                        status: match index % 4 {
                            0 => FileStatus::Added,
                            1 => FileStatus::Modified,
                            2 => FileStatus::Deleted,
                            _ => FileStatus::TypeChange,
                        },
                        old_mode: modes.and_then(|(old, _)| old),
                        new_mode: modes.and_then(|(_, new)| new),
                        path,
                        rename: None,
                        binary: None,
                        hunks: vec![hunk.clone()],
                        mode_change_only: false,
                    })
                    .collect(),
                truncated: false,
            }
        })
}

fn config_strategy() -> impl Strategy<Value = RiskConfig> {
    (0_usize..4, 0_u64..12, 0_u64..8).prop_map(|(max_files, max_lines, max_single)| RiskConfig {
        thresholds: RiskThresholds {
            max_files,
            max_lines_changed: max_lines,
            max_single_file_lines: max_single,
        },
        ..RiskConfig::default()
    })
}

fn state_strategy() -> impl Strategy<Value = RepoState> {
    (
        prop::collection::vec((prop::bool::ANY, prop::bool::ANY), 0..3),
        prop::bool::ANY,
    )
        .prop_map(|(flags, published)| {
            let mut state = RepoState::default();
            if published {
                state = state.with_published_ref("refs/heads/main", "aaaaaaaaaaaa");
            }
            for (force, same_oid) in flags {
                state.record_update(RefUpdate {
                    ref_name: "refs/heads/main".to_owned(),
                    old_oid: Some("aaaaaaaaaaaa".to_owned()),
                    new_oid: Some(if same_oid {
                        "aaaaaaaaaaaa".to_owned()
                    } else {
                        "bbbbbbbbbbbb".to_owned()
                    }),
                    non_fast_forward: force,
                });
            }
            state
        })
}

fn assert_no_secret_echoed(serialized: &str, secret: &str) {
    assert!(!serialized.contains(secret), "secret echoed in report");
    for window in secret.as_bytes().windows(8) {
        let fragment = String::from_utf8_lossy(window);
        assert!(
            !serialized.contains(fragment.as_ref()),
            "secret fragment echoed in report: {fragment}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn risk_engine_is_total_deterministic_and_never_echoes_secrets(
        (secret, diff) in secret_strategy().prop_flat_map(|secret| (Just(secret.clone()), diff_strategy(&secret))),
        config in config_strategy(),
        state in state_strategy(),
    ) {
        let engine = RiskEngine::default();
        let report = engine.analyze(&diff, &state, &config);
        let again = engine.analyze(&diff, &state, &config);
        prop_assert_eq!(&report, &again);
        let serialized = serde_json::to_string(&report).unwrap();
        assert_no_secret_echoed(&serialized, &secret);
        for flag in &report.flags {
            prop_assert!(!flag.id.is_empty());
            prop_assert!(!flag.message.is_empty());
            prop_assert!(!flag.rule.is_empty());
            for anchor in &flag.anchors {
                prop_assert!(
                    diff.file(&anchor.path).is_some() || anchor.path.starts_with(".git/refs/"),
                    "anchor points to unknown path: {}",
                    anchor.path
                );
            }
        }
        let mut report = report;
        let suppressed = report.suppress_matching("*", None, "reviewed and accepted");
        prop_assert!(suppressed <= report.flags.len());
        prop_assert!(report.suppressed().all(|f| f.suppression.as_ref().is_some_and(|s| s.reason == "reviewed and accepted")));
    }

    #[test]
    fn fuzz_harness_never_panics_and_never_echoes_secrets(
        secret in secret_strategy(),
        tail in prop::collection::vec(any::<u8>(), 0..64),
    ) {
        let mut input = format!("# path=src/config.rs\n+const TOKEN = \"{secret}\";\n").into_bytes();
        input.extend(tail);
        let report = fuzz_risk_engine(&input);
        let serialized = serde_json::to_string(&report).unwrap();
        assert_no_secret_echoed(&serialized, &secret);
        prop_assert!(report.flags.len() <= 64);
    }

    #[test]
    fn diff_digest_changes_with_content(
        a in diff_strategy("unused_secret_01234567890123456789"),
        b in diff_strategy("unused_secret_01234567890123456789"),
    ) {
        prop_assert_eq!(diff_digest(&a), diff_digest(&a.clone()));
        prop_assert_eq!(diff_digest(&a) == diff_digest(&b), a == b);
        prop_assert!(!diff_digest(&a).is_empty());
    }

    #[test]
    fn verification_store_staleness_tracks_diff_digest(
        a in diff_strategy("unused_secret_01234567890123456789"),
        b in diff_strategy("unused_secret_01234567890123456789"),
    ) {
        let mut store = VerificationStore {
            verifications: vec![Verification {
                id: "v".to_owned(),
                target: VerifyTarget::from_diff(&a),
                root: "repo".to_owned(),
                results: Vec::new(),
                status: VerificationStatus::Passed,
                started_at: 0,
                finished_at: 0,
                stale: false,
            }],
        };
        let changed = diff_digest(&a) != diff_digest(&b);
        prop_assert_eq!(store.invalidate_if_diff_changed(&b), changed);
        prop_assert_eq!(store.latest().unwrap().stale, changed);
        prop_assert_eq!(store.latest_fresh().is_some(), !changed);
    }

    #[test]
    fn verify_runner_config_validation_never_panics(
        program in "\\PC{0,20}",
        cwd in prop::option::of("\\PC{0,20}"),
    ) {
        let config = VerifyConfig::for_command(VerifyCommand {
            cwd,
            ..VerifyCommand::new("test", program, ["--version"])
        });
        let request = VerifyRequest::new(
            std::env::temp_dir(),
            config,
            VerifyTarget::from_commit("abc"),
        );
        let outcome = VerifyRunner::new().run(request);
        prop_assert!(outcome.is_err() || outcome.unwrap().results.len() == 1);
    }
}
