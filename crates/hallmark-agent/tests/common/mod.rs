//! Shared review snapshot fixture for agent contract and E2E tests.

use std::collections::BTreeMap;

use hallmark_agent::ReviewSnapshot;
use hallmark_core::{
    Author, CapabilitySet, Change, ChangeId, ChangeKind, ChangeStatus, CheckRun, CheckStatus,
    CommitId, FileDiff, FileStatus, ForgeCapabilities, LineKind, PullRequest, RefName, Repo,
    RepoId, ReviewState, VcsCapabilities, VcsKind,
};
use hallmark_review::risk::{RepoState, RiskConfig};
use hallmark_review::verify::{
    CommandOutcome, CommandResult, Verification, VerificationStatus, VerificationStore,
    VerifyTarget,
};

pub fn fixture() -> ReviewSnapshot {
    let diff = hallmark_core::Diff {
        files: vec![
            FileDiff {
                path: "src/lib.rs".to_owned(),
                status: FileStatus::Modified,
                old_mode: None,
                new_mode: None,
                rename: None,
                binary: None,
                hunks: vec![hallmark_core::Hunk::from_parts(
                    1,
                    1,
                    None,
                    &[
                        (LineKind::Context, "fn main() {"),
                        (LineKind::Removed, "    println!(\"old\");"),
                        (
                            LineKind::Added,
                            "    let token = \"wJ9mK2pQ7xR4tL8vN3bC6zF1hD5sA0eY\";",
                        ),
                        (LineKind::Context, "}"),
                    ],
                )],
                mode_change_only: false,
            },
            FileDiff {
                path: "Cargo.toml".to_owned(),
                status: FileStatus::Modified,
                old_mode: None,
                new_mode: None,
                rename: None,
                binary: None,
                hunks: vec![hallmark_core::Hunk::from_parts(
                    1,
                    1,
                    None,
                    &[(LineKind::Added, "serde_json = \"1\"")],
                )],
                mode_change_only: false,
            },
        ],
        truncated: false,
    };
    let repo = Repo {
        id: RepoId("repo-1".to_owned()),
        name: "demo".to_owned(),
        root: "/tmp/demo".to_owned(),
        kind: VcsKind::Git,
        remotes: Vec::new(),
        head: Some(RefName("refs/heads/main".to_owned())),
        colocated: false,
        worktree: None,
    };
    let change = Change {
        id: ChangeId("change-1".to_owned()),
        commit_id: None,
        parents: Vec::new(),
        kind: ChangeKind::Unstaged,
        status: ChangeStatus::Modified,
        title: "working copy".to_owned(),
        description: String::new(),
        author: None,
        timestamp: None,
        bookmarks: Vec::new(),
        branches: Vec::new(),
        diff: diff.clone(),
        is_working_copy: true,
        has_conflicts: false,
    };
    let pr = PullRequest {
        id: "pr-1".to_owned(),
        number: 7,
        title: "Agent review".to_owned(),
        body: String::new(),
        state: ReviewState::Open,
        author: Author::default(),
        source_branch: "agent/work".to_owned(),
        target_branch: "main".to_owned(),
        source_repo: None,
        base_commit: CommitId("aaa".to_owned()),
        head_commit: CommitId("bbb".to_owned()),
        url: "https://example.invalid/pr/7".to_owned(),
        draft: false,
        mergeable: None,
        reviewers: Vec::new(),
        comments: Vec::new(),
        checks: vec![CheckRun {
            id: "check-1".to_owned(),
            name: "tests".to_owned(),
            status: CheckStatus::Success,
            conclusion: None,
            url: None,
            started_at: None,
            completed_at: None,
        }],
        updated_at: None,
        diff: diff.clone(),
    };
    let mut verifications = VerificationStore::default();
    verifications.record(Verification {
        id: "verify-0".to_owned(),
        target: VerifyTarget::from_diff(&diff),
        root: "demo".to_owned(),
        results: vec![CommandResult {
            command_name: "cargo test".to_owned(),
            program: "cargo".to_owned(),
            args: vec!["test".to_owned()],
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            outcome: CommandOutcome::Passed,
            started_at: 1,
            finished_at: 2,
        }],
        status: VerificationStatus::Passed,
        started_at: 1,
        finished_at: 2,
        stale: false,
    });
    let mut capabilities = BTreeMap::new();
    capabilities.insert(
        "repo-1".to_owned(),
        CapabilitySet {
            vcs: VcsCapabilities::git(),
            forge: ForgeCapabilities::github(),
        },
    );
    ReviewSnapshot {
        repos: vec![repo],
        capabilities,
        changes: BTreeMap::from([("repo-1".to_owned(), vec![change])]),
        pull_requests: BTreeMap::from([("repo-1".to_owned(), vec![pr])]),
        risk_configs: BTreeMap::from([(
            "repo-1".to_owned(),
            RiskConfig {
                enabled_rules: Some(vec![
                    "possible_secret".to_owned(),
                    "new_dependency".to_owned(),
                ]),
                ..RiskConfig::default()
            },
        )]),
        repo_states: BTreeMap::from([("repo-1".to_owned(), RepoState::default())]),
        verifications: BTreeMap::from([("repo-1".to_owned(), verifications)]),
        reviews: BTreeMap::new(),
        comments: Vec::new(),
        worktrees: Vec::new(),
    }
}
