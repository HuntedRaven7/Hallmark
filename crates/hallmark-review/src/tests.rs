//! Unit tests for the risk flag engine and verification runner.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use hallmark_core::{Diff, FileDiff, FileMode, FileStatus, Hunk, LineKind};
use hallmark_test::git::GitFixture;

use crate::risk::{
    Anchor, BUILTIN_RULE_IDS, FlagKind, RefUpdate, RepoState, RiskConfig, RiskContext, RiskEngine,
    RiskFlag, RiskRule, RiskThresholds, RuleSet, SecretOptions, Severity, SuppressionRule,
    fuzz_risk_engine, wildcard_match,
};
use crate::verify::{
    CancelToken, CommandOutcome, OutputEvent, OutputStream, VerificationStore, VerifyCommand,
    VerifyConfig, VerifyRequest, VerifyRunner, VerifyTarget, diff_digest,
};

fn file(
    path: &str,
    status: FileStatus,
    old_mode: Option<FileMode>,
    new_mode: Option<FileMode>,
    raw: &[(LineKind, &str)],
) -> FileDiff {
    FileDiff {
        path: path.to_owned(),
        status,
        old_mode,
        new_mode,
        rename: None,
        binary: None,
        hunks: if raw.is_empty() {
            Vec::new()
        } else {
            vec![Hunk::from_parts(1, 1, None, raw)]
        },
        mode_change_only: raw.is_empty(),
    }
}

fn added<'a>(lines: &[&'a str]) -> Vec<(LineKind, &'a str)> {
    lines.iter().map(|line| (LineKind::Added, *line)).collect()
}

fn removed<'a>(lines: &[&'a str]) -> Vec<(LineKind, &'a str)> {
    lines
        .iter()
        .map(|line| (LineKind::Removed, *line))
        .collect()
}

fn flag_text(flag: &RiskFlag) -> String {
    serde_json::to_string(flag).expect("serialize flag")
}

#[test]
fn wildcard_match_supports_globs_and_directories() {
    assert!(wildcard_match("tests/*", "tests/unit/api.rs"));
    assert!(wildcard_match("*.test.ts", "src/app.test.ts"));
    assert!(wildcard_match(
        ".github/workflows/*",
        ".github/workflows/ci.yml"
    ));
    assert!(wildcard_match("tests", "tests/sub/file.rs"));
    assert!(!wildcard_match("tests", "testsuite/file.rs"));
    assert!(wildcard_match("a?c", "abc"));
    assert!(!wildcard_match("a?c", "ac"));
    assert!(wildcard_match("*", "anything"));
    assert_eq!(BUILTIN_RULE_IDS.len(), 9);
}

#[test]
fn detects_deleted_tests_and_skipped_tests() {
    let diff = Diff {
        files: vec![
            file(
                "tests/auth.rs",
                FileStatus::Deleted,
                Some(FileMode::Regular),
                None,
                &removed(&["#[test]", "fn test_login() {", "}"]),
            ),
            file(
                "src/lib.rs",
                FileStatus::Modified,
                None,
                None,
                &[
                    (LineKind::Removed, "#[test] fn test_old() {}"),
                    (LineKind::Added, "#[ignore]"),
                    (LineKind::Added, "it.skip('does not run', () => {});"),
                    (LineKind::Added, "test.skip('also skipped');"),
                    (LineKind::Added, "skipTests: true,"),
                ],
            ),
        ],
        truncated: false,
    };
    let report =
        RiskEngine::default().analyze(&diff, &RepoState::default(), &RiskConfig::default());
    let deleted: Vec<_> = report.by_kind(FlagKind::DeletedTest).collect();
    let skipped: Vec<_> = report.by_kind(FlagKind::SkippedTest).collect();
    assert_eq!(deleted.len(), 3, "{:?}", deleted);
    assert_eq!(skipped.len(), 4, "{:?}", skipped);
    for flag in &deleted {
        assert!(flag.anchors.iter().all(|a| a.old_line.is_some()));
        assert!(flag.message.contains("Test") || flag.message.contains("test"));
    }
    for flag in &skipped {
        assert!(flag.anchors.iter().all(|a| a.new_line.is_some()));
        assert_eq!(flag.severity, Severity::Warning);
    }
}

#[test]
fn detects_new_dependencies_and_lockfile_churn_without_echoing_lockfile_hashes() {
    let hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let diff = Diff {
        files: vec![
            file(
                "Cargo.toml",
                FileStatus::Modified,
                None,
                None,
                &[
                    (LineKind::Context, "[dependencies]"),
                    (LineKind::Added, "serde = \"1\""),
                    (LineKind::Added, "thiserror = \"2\""),
                ],
            ),
            file(
                "package.json",
                FileStatus::Modified,
                None,
                None,
                &[
                    (LineKind::Context, "  \"dependencies\": {"),
                    (LineKind::Added, "    \"left-pad\": \"1.3.0\""),
                    (LineKind::Context, "  }"),
                ],
            ),
            file(
                "Cargo.lock",
                FileStatus::Modified,
                None,
                None,
                &added(&[hash])[..],
            ),
        ],
        truncated: false,
    };
    let report =
        RiskEngine::default().analyze(&diff, &RepoState::default(), &RiskConfig::default());
    assert_eq!(report.by_kind(FlagKind::NewDependency).count(), 3);
    assert_eq!(report.by_kind(FlagKind::LockfileChurn).count(), 1);
    assert_eq!(report.by_kind(FlagKind::PossibleSecret).count(), 0);
    let serialized = serde_json::to_string(&report).unwrap();
    assert!(!serialized.contains(&hash[..16]));
}

#[test]
fn possible_secret_patterns_are_detected_and_never_echoed() {
    let aws = "AKIAIOSFODNN7EXAMPLE";
    let github = "ghp_1234567890abcdefghijklmnopqrstuvwxyz";
    let entropy = "Vq8mZ2kP9sX4nT7wL3bF6hJ5dR8cQ1eA9";
    let assignment = "api_key = \"9f8e7d6c5b4a3210fedcba9876543210\"";
    let lines = [
        format!("let token = \"{aws}\";"),
        format!("let pat = \"{github}\";"),
        "-----BEGIN RSA PRIVATE KEY-----".to_owned(),
        assignment.to_owned(),
        format!("const OPAQUE = \"{entropy}\";"),
    ];
    let raw: Vec<(LineKind, &str)> = lines
        .iter()
        .map(|l| (LineKind::Added, l.as_str()))
        .collect();
    let diff = Diff {
        files: vec![file(
            "src/config.rs",
            FileStatus::Modified,
            None,
            None,
            &raw,
        )],
        truncated: false,
    };
    let report =
        RiskEngine::default().analyze(&diff, &RepoState::default(), &RiskConfig::default());
    let secrets: Vec<_> = report.by_kind(FlagKind::PossibleSecret).collect();
    assert_eq!(secrets.len(), 5, "{:?}", secrets);
    for flag in &secrets {
        assert_eq!(flag.severity, Severity::High);
        let text = flag_text(flag);
        for secret in [aws, github, entropy, assignment] {
            assert!(!text.contains(secret), "secret echoed in flag: {text}");
            for window in secret.as_bytes().windows(8) {
                let candidate = String::from_utf8_lossy(window);
                assert!(
                    !text.contains(candidate.as_ref()),
                    "secret fragment echoed in flag: {text}"
                );
            }
        }
        assert!(flag.anchors.iter().all(|a| a.new_line.is_some()));
    }
    let serialized = serde_json::to_string(&report).unwrap();
    assert!(!serialized.contains(aws));
    assert!(!serialized.contains(github));
    assert!(!serialized.contains(entropy));
}

#[test]
fn secret_rule_ignores_removed_lines_and_placeholders() {
    let aws = "AKIAIOSFODNN7EXAMPLE";
    let raw = [
        (LineKind::Removed, format!("let token = \"{aws}\";")),
        (
            LineKind::Added,
            "api_key = \"example_placeholder_value_000000\"".to_owned(),
        ),
    ];
    let refs: Vec<(LineKind, &str)> = raw.iter().map(|(k, t)| (*k, t.as_str())).collect();
    let diff = Diff {
        files: vec![file(".env", FileStatus::Modified, None, None, &refs)],
        truncated: false,
    };
    let report =
        RiskEngine::default().analyze(&diff, &RepoState::default(), &RiskConfig::default());
    assert_eq!(report.by_kind(FlagKind::PossibleSecret).count(), 0);
}

#[test]
fn detects_ci_config_changes() {
    let diff = Diff {
        files: vec![
            file(
                ".github/workflows/ci.yml",
                FileStatus::Modified,
                None,
                None,
                &added(&["run: cargo test"])[..],
            ),
            file(
                ".gitlab-ci.yml",
                FileStatus::Added,
                None,
                None,
                &added(&["test:"])[..],
            ),
            file(
                "README.md",
                FileStatus::Modified,
                None,
                None,
                &added(&["hello"])[..],
            ),
        ],
        truncated: false,
    };
    let report =
        RiskEngine::default().analyze(&diff, &RepoState::default(), &RiskConfig::default());
    let flags: Vec<_> = report.by_kind(FlagKind::CiConfigChange).collect();
    assert_eq!(flags.len(), 2);
    assert!(flags.iter().any(|f| f.message.contains(".gitlab-ci.yml")));
}

#[test]
fn detects_rewriting_of_published_history_only() {
    let mut state = RepoState::default()
        .with_published_ref("refs/heads/main", "aaaaaaaaaaaaaaaa")
        .with_published_ref("refs/heads/release", "bbbbbbbbbbbbbbbb");
    state.record_update(RefUpdate::force_push(
        "refs/heads/main",
        "aaaaaaaaaaaaaaaa",
        "cccccccccccccccc",
    ));
    state.record_update(RefUpdate {
        ref_name: "refs/heads/feature".to_owned(),
        old_oid: Some("dddddddddddddddd".to_owned()),
        new_oid: Some("eeeeeeeeeeeeeeee".to_owned()),
        non_fast_forward: true,
    });
    state.record_update(RefUpdate {
        ref_name: "refs/heads/main".to_owned(),
        old_oid: Some("aaaaaaaaaaaaaaaa".to_owned()),
        new_oid: Some("ffffffffffffffff".to_owned()),
        non_fast_forward: false,
    });
    let report = RiskEngine::default().analyze(&Diff::default(), &state, &RiskConfig::default());
    let flags: Vec<_> = report
        .by_kind(FlagKind::PublishedHistoryRewritten)
        .collect();
    assert_eq!(flags.len(), 1, "{:?}", flags);
    assert_eq!(flags[0].severity, Severity::High);
    assert!(flags[0].message.contains("refs/heads/main"));
    assert_eq!(flags[0].anchors[0].path, ".git/refs/heads/main");
}

#[test]
fn detects_large_diffs_with_configurable_thresholds() {
    let files = (0..100)
        .map(|i| {
            file(
                &format!("src/module_{i}.rs"),
                FileStatus::Added,
                None,
                Some(FileMode::Regular),
                &added(&["// line", "// line", "// line", "// line", "// line"])[..],
            )
        })
        .collect();
    let diff = Diff {
        files,
        truncated: false,
    };
    let default_report =
        RiskEngine::default().analyze(&diff, &RepoState::default(), &RiskConfig::default());
    assert_eq!(default_report.by_kind(FlagKind::LargeDiff).count(), 2);

    let config = RiskConfig {
        thresholds: RiskThresholds {
            max_files: 200,
            max_lines_changed: 1000,
            max_single_file_lines: 100,
        },
        ..RiskConfig::default()
    };
    let relaxed = RiskEngine::default().analyze(&diff, &RepoState::default(), &config);
    assert_eq!(relaxed.by_kind(FlagKind::LargeDiff).count(), 0);
}

#[test]
fn detects_permission_and_file_type_changes() {
    let diff = Diff {
        files: vec![
            file(
                "scripts/deploy.sh",
                FileStatus::Modified,
                Some(FileMode::Regular),
                Some(FileMode::Executable),
                &[],
            ),
            file(
                "link",
                FileStatus::TypeChange,
                Some(FileMode::Regular),
                Some(FileMode::Symlink),
                &[],
            ),
            file(
                "src/main.rs",
                FileStatus::Modified,
                None,
                None,
                &added(&["fn main() {}"])[..],
            ),
        ],
        truncated: false,
    };
    let report =
        RiskEngine::default().analyze(&diff, &RepoState::default(), &RiskConfig::default());
    let flags: Vec<_> = report.by_kind(FlagKind::PermissionChange).collect();
    assert_eq!(flags.len(), 2);
    assert!(flags.iter().all(|f| f.severity == Severity::High));
    assert!(
        flags
            .iter()
            .any(|f| f.message.contains("scripts/deploy.sh"))
    );
}

#[derive(Debug)]
struct CustomRule;

impl RiskRule for CustomRule {
    fn id(&self) -> &'static str {
        "custom.no_todo"
    }

    fn kind(&self) -> FlagKind {
        FlagKind::NewDependency
    }

    fn evaluate(&self, ctx: &RiskContext<'_>) -> Vec<RiskFlag> {
        ctx.diff
            .files
            .iter()
            .filter(|f| f.path.ends_with("Cargo.toml"))
            .map(|f| RiskFlag {
                id: format!("custom.no_todo:{}", f.path),
                rule: self.id().to_owned(),
                kind: self.kind(),
                severity: Severity::Info,
                message: "custom rule fired".to_owned(),
                detail: None,
                anchors: vec![Anchor::file(f.path.clone())],
                suppression: None,
            })
            .collect()
    }
}

#[test]
fn rules_are_pluggable_and_configurable() {
    let mut rules = RuleSet::empty();
    rules.register(CustomRule);
    let engine = RiskEngine::with_rules(rules);
    let diff = Diff {
        files: vec![file(
            "Cargo.toml",
            FileStatus::Modified,
            None,
            None,
            &added(&["name = \"demo\""])[..],
        )],
        truncated: false,
    };
    let report = engine.analyze(&diff, &RepoState::default(), &RiskConfig::default());
    assert_eq!(report.flags.len(), 1);
    assert_eq!(report.flags[0].rule, "custom.no_todo");

    let config = RiskConfig {
        enabled_rules: Some(vec!["custom.no_todo".to_owned()]),
        ..RiskConfig::default()
    };
    let report = engine.analyze(&diff, &RepoState::default(), &config);
    assert_eq!(report.flags.len(), 1);

    let config = RiskConfig {
        disabled_rules: vec!["risk.new_dependency".to_owned()],
        ..RiskConfig::default()
    };
    let builtin = RiskEngine::default().analyze(&diff, &RepoState::default(), &config);
    assert_eq!(builtin.by_kind(FlagKind::NewDependency).count(), 0);
}

#[test]
fn suppression_requires_a_recorded_reason() {
    let diff = Diff {
        files: vec![
            file(
                ".github/workflows/ci.yml",
                FileStatus::Modified,
                None,
                None,
                &added(&["run: echo hi"])[..],
            ),
            file(
                ".gitlab-ci.yml",
                FileStatus::Modified,
                None,
                None,
                &added(&["run: echo hi"])[..],
            ),
        ],
        truncated: false,
    };
    let config = RiskConfig {
        suppressions: vec![
            SuppressionRule {
                rule: "risk.ci_config".to_owned(),
                path: Some(".github/workflows/*".to_owned()),
                reason: "expected workflow update for release".to_owned(),
            },
            SuppressionRule {
                rule: "*".to_owned(),
                path: None,
                reason: "   ".to_owned(),
            },
        ],
        ..RiskConfig::default()
    };
    config.validate().unwrap_err();
    let report = RiskEngine::default().analyze(&diff, &RepoState::default(), &config);
    assert_eq!(report.active().count(), 1, "flags: {:?}", report.flags);
    assert_eq!(report.suppressed().count(), 1, "flags: {:?}", report.flags);
    let suppressed = report.suppressed().next().unwrap();
    assert_eq!(
        suppressed.suppression.as_ref().unwrap().reason,
        "expected workflow update for release"
    );
    assert!(suppressed.message.contains(".github/workflows/ci.yml"));

    let mut report = report;
    assert_eq!(report.suppress_matching("*", None, ""), 0);
    assert_eq!(report.suppress_matching("*", None, "reviewed with team"), 1);
    assert_eq!(report.active().count(), 0);
    assert_eq!(
        report
            .suppressed()
            .last()
            .unwrap()
            .suppression
            .as_ref()
            .unwrap()
            .reason,
        "reviewed with team"
    );
}

#[test]
fn risk_config_serializes_and_fuzz_harness_is_safe() {
    let config = RiskConfig {
        secret: SecretOptions {
            min_entropy: 4.2,
            ..SecretOptions::default()
        },
        ..RiskConfig::default()
    };
    let json = serde_json::to_string(&config).unwrap();
    assert_eq!(serde_json::from_str::<RiskConfig>(&json).unwrap(), config);

    let input =
        b"# path=Cargo.toml\n+serde = \"1\"\n+token = \"AKIAIOSFODNN7EXAMPLE\"\n-\xff\xfe\n";
    let report = fuzz_risk_engine(input);
    let serialized = serde_json::to_string(&report).unwrap();
    assert!(!serialized.contains("AKIAIOSFODNN7EXAMPLE"));
    assert!(report.flags.iter().all(|f| !f.id.is_empty()));
    // Empty and invalid UTF-8 input must also be safe.
    assert!(fuzz_risk_engine(&[]).flags.is_empty());
    assert!(fuzz_risk_engine(&[0xff, 0xfe, 0x00, b'+']).flags.len() <= 64);
}

#[test]
fn diff_digest_is_stable_and_detects_changes() {
    let a = Diff {
        files: vec![file(
            "a.rs",
            FileStatus::Added,
            None,
            None,
            &added(&["x"])[..],
        )],
        truncated: false,
    };
    let mut b = a.clone();
    b.files[0].hunks[0].lines[0].text = "y".to_owned();
    assert_eq!(diff_digest(&a), diff_digest(&a.clone()));
    assert_ne!(diff_digest(&a), diff_digest(&b));
    assert_eq!(
        VerifyTarget::from_diff(&a),
        VerifyTarget::from_diff(&a.clone())
    );
    assert_ne!(VerifyTarget::from_diff(&a), VerifyTarget::from_diff(&b));
    assert_eq!(
        VerifyTarget::from_commit("abc"),
        VerifyTarget::from_commit("abc")
    );
}

#[test]
fn verify_config_validation_rejects_unsafe_config() {
    assert!(VerifyConfig::default().validate().is_err());
    assert!(
        VerifyConfig::for_command(VerifyCommand::new("", "git", ["status"]))
            .validate()
            .is_err()
    );
    assert!(
        VerifyConfig::for_command(VerifyCommand {
            cwd: Some("../outside".to_owned()),
            ..VerifyCommand::new("git", "git", ["status"])
        })
        .validate()
        .is_err()
    );
    assert!(
        VerifyConfig::for_command(VerifyCommand {
            cwd: Some("/tmp".to_owned()),
            ..VerifyCommand::new("git", "git", ["status"])
        })
        .validate()
        .is_err()
    );
    assert!(
        VerifyConfig::for_command(VerifyCommand::new("git", "git", ["status"]))
            .validate()
            .is_ok()
    );
}

#[test]
fn verify_config_detects_manifests() {
    let fixture = GitFixture::new().unwrap();
    let repo = fixture.init("detect").unwrap();
    repo.write_text("Cargo.toml", "[package]\nname = \"demo\"\n")
        .unwrap();
    let config = VerifyConfig::detect(repo.path());
    assert_eq!(config.commands.len(), 1);
    assert_eq!(config.commands[0].program, "cargo");
    repo.write_text("package.json", "{\"name\":\"demo\"}")
        .unwrap();
    assert_eq!(VerifyConfig::detect(repo.path()).commands.len(), 2);
}

#[test]
fn verification_store_marks_stale_when_target_changes() {
    let fixture = GitFixture::new().unwrap();
    let repo = fixture.init("stale").unwrap();
    repo.write_text("a.txt", "1\n").unwrap();
    let first = repo.commit_all("first").unwrap();
    repo.write_text("a.txt", "2\n").unwrap();
    let second = repo.commit_all("second").unwrap();
    let diff_a = Diff {
        files: vec![file(
            "a.txt",
            FileStatus::Modified,
            None,
            None,
            &added(&["1"])[..],
        )],
        truncated: false,
    };
    let diff_b = Diff {
        files: vec![file(
            "a.txt",
            FileStatus::Modified,
            None,
            None,
            &added(&["2"])[..],
        )],
        truncated: false,
    };

    let mut verification = crate::verify::Verification {
        id: "v1".to_owned(),
        target: VerifyTarget::from_commit(first.clone()),
        root: repo.path().to_string_lossy().into_owned(),
        results: Vec::new(),
        status: crate::verify::VerificationStatus::Passed,
        started_at: 0,
        finished_at: 0,
        stale: false,
    };
    assert!(verification.target == VerifyTarget::from_commit(&first));
    assert!(!verification.is_stale_for(&VerifyTarget::from_commit(&first)));

    let mut store = VerificationStore::default();
    store.record(verification.clone());
    assert!(store.sync_target(&VerifyTarget::from_commit(&second)));
    assert!(store.latest().unwrap().stale);
    assert!(store.latest_fresh().is_none());
    assert!(
        store
            .for_target(&VerifyTarget::from_commit(&first))
            .is_none()
    );

    store.record(crate::verify::Verification {
        id: "v2".to_owned(),
        target: VerifyTarget::from_diff(&diff_a),
        root: repo.path().to_string_lossy().into_owned(),
        results: Vec::new(),
        status: crate::verify::VerificationStatus::Passed,
        started_at: 0,
        finished_at: 0,
        stale: false,
    });
    assert!(!store.invalidate_if_diff_changed(&diff_a));
    assert!(store.latest_fresh().is_some());
    assert!(store.invalidate_if_diff_changed(&diff_b));
    assert!(store.latest().unwrap().stale);
    verification.mark_stale();
    assert!(verification.stale);
}

#[test]
fn runner_streams_output_and_records_exact_target() {
    let fixture = GitFixture::new().unwrap();
    let repo = fixture.init("verify-ok").unwrap();
    repo.write_text("a.txt", "hello\n").unwrap();
    let commit = repo.commit_all("init").unwrap();
    repo.write_text("b.txt", "world\n").unwrap();

    let collected: Arc<Mutex<Vec<OutputEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_collected = collected.clone();
    let runner = VerifyRunner::with_sink(Arc::new(move |event| {
        sink_collected.lock().unwrap().push(event);
    }));
    let target = VerifyTarget::from_commit(commit.clone());
    let request = VerifyRequest::new(
        repo.path(),
        VerifyConfig::for_command(VerifyCommand::new(
            "git status",
            "git",
            ["status", "--porcelain"],
        )),
        target.clone(),
    );
    let verification = runner.run(request).unwrap();
    assert_eq!(verification.target, target);
    assert_eq!(
        verification.status,
        crate::verify::VerificationStatus::Passed
    );
    assert_eq!(verification.results.len(), 1);
    assert_eq!(verification.results[0].exit_code, Some(0));
    assert_eq!(verification.results[0].outcome, CommandOutcome::Passed);
    assert!(verification.results[0].stdout.contains("b.txt"));
    assert!(verification.combined_output().contains("b.txt"));
    let events = collected.lock().unwrap();
    assert!(events.iter().any(|e| e.stream == OutputStream::System));
    assert!(
        events
            .iter()
            .any(|e| e.stream == OutputStream::Stdout && e.line.contains("b.txt"))
    );
}

#[test]
fn runner_records_failure_exit_code_and_stops_when_configured() {
    let fixture = GitFixture::new().unwrap();
    let repo = fixture.init("verify-fail").unwrap();
    repo.write_text("a.txt", "hello\n").unwrap();
    repo.commit_all("init").unwrap();

    let config = VerifyConfig {
        commands: vec![
            VerifyCommand::new(
                "missing ref",
                "git",
                ["rev-parse", "--verify", "refs/heads/does-not-exist"],
            ),
            VerifyCommand::new("status", "git", ["status", "--porcelain"]),
        ],
        stop_on_failure: true,
    };
    let runner = VerifyRunner::new();
    let verification = runner
        .run(VerifyRequest::new(
            repo.path(),
            config,
            VerifyTarget::from_commit(repo.head().unwrap()),
        ))
        .unwrap();
    assert_eq!(
        verification.status,
        crate::verify::VerificationStatus::Failed
    );
    assert_eq!(verification.results.len(), 1);
    assert!(verification.results[0].exit_code.unwrap_or(0) != 0);
    assert_eq!(verification.results[0].outcome, CommandOutcome::Failed);
    assert!(!verification.results[0].stderr.is_empty());
}

fn sleeping_command() -> VerifyCommand {
    #[cfg(windows)]
    let command = VerifyCommand {
        timeout_secs: Some(15),
        ..VerifyCommand::new(
            "slow",
            "powershell",
            [
                "-NoProfile",
                "-Command",
                "Write-Output started; Start-Sleep -Seconds 20",
            ],
        )
    };
    #[cfg(not(windows))]
    let command = VerifyCommand {
        timeout_secs: Some(15),
        ..VerifyCommand::new("slow", "sh", ["-c", "echo started; exec sleep 20"])
    };
    command
}

#[test]
fn runner_supports_cancellation_and_timeout() {
    let fixture = GitFixture::new().unwrap();
    let repo = fixture.init("verify-cancel").unwrap();
    repo.write_text("a.txt", "hello\n").unwrap();
    repo.commit_all("init").unwrap();

    let (tx, rx) = mpsc::channel::<()>();
    let runner = VerifyRunner::with_sink(Arc::new(move |event| {
        if event.line == "started" {
            let _ = tx.send(());
        }
    }));
    let request = VerifyRequest::new(
        repo.path(),
        VerifyConfig::for_command(sleeping_command()),
        VerifyTarget::from_commit(repo.head().unwrap()),
    );
    let handle = runner.start(request);
    rx.recv_timeout(Duration::from_secs(10))
        .expect("streamed started line");
    handle.cancel();
    let verification = handle.wait().unwrap();
    assert_eq!(
        verification.status,
        crate::verify::VerificationStatus::Cancelled
    );
    assert_eq!(verification.results[0].outcome, CommandOutcome::Cancelled);
    assert!(verification.results[0].stdout.contains("started"));

    let mut config = VerifyConfig::for_command(sleeping_command());
    config.commands[0].timeout_secs = Some(1);
    let verification = runner
        .run_with_cancel(
            VerifyRequest::new(
                repo.path(),
                config,
                VerifyTarget::from_commit(repo.head().unwrap()),
            ),
            CancelToken::new(),
        )
        .unwrap();
    assert_eq!(
        verification.status,
        crate::verify::VerificationStatus::Cancelled
    );
    assert!(verification.results[0].stderr.contains("timed out"));
}

#[test]
fn verify_config_serializes() {
    let mut command = VerifyCommand::new("cargo test", "cargo", ["test", "--locked"]);
    command.env = BTreeMap::from([("RUST_BACKTRACE".to_owned(), "1".to_owned())]);
    let config = VerifyConfig {
        commands: vec![command],
        stop_on_failure: false,
    };
    let json = serde_json::to_string(&config).unwrap();
    assert_eq!(serde_json::from_str::<VerifyConfig>(&json).unwrap(), config);
}
