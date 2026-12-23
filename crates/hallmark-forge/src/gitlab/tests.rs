//! Unit tests for GitLab configuration, payload mapping and capability guards.

use std::sync::Arc;

use hallmark_core::{
    CheckStatus, CoreError, DiffSide, ForgeCapabilities, ForgeCapability, ForgeKind, ForgeProvider,
    PullRequestFilter, Remote, ReviewEvent, ReviewState,
};

use crate::accounts::AccountId;
use crate::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use crate::http::{CacheMode, ForgeHttpClient, HttpConfig};

use super::*;

fn remote(url: &str) -> Remote {
    Remote {
        name: "origin".to_owned(),
        url: url.to_owned(),
        forge: Some(ForgeKind::GitLab),
    }
}

fn provider() -> GitLabProvider {
    let credentials = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let account = AccountId::new(ForgeKind::GitLab, "gitlab.com", Some("alice"));
    credentials
        .set_token(account.as_str(), SecretToken::new("unit-test-token"))
        .unwrap();
    GitLabProvider::new(
        GitLabConfig::gitlab_com(),
        ForgeHttpClient::new(HttpConfig::default()).unwrap(),
        credentials,
        account,
    )
}

#[test]
fn config_supports_gitlab_com_and_self_hosted_instances() {
    assert_eq!(
        GitLabConfig::gitlab_com().api_url("user"),
        "https://gitlab.com/api/v4/user"
    );
    assert_eq!(
        GitLabConfig::for_host("gitlab.acme.example.com:8443").api_url("user"),
        "https://gitlab.acme.example.com:8443/api/v4/user"
    );
    assert_eq!(
        GitLabConfig::for_host("https://forge.example.com/gitlab").api_url("projects"),
        "https://forge.example.com/gitlab/api/v4/projects"
    );
    assert_eq!(
        GitLabConfig::for_host("gitlab.com").base_url,
        "https://gitlab.com"
    );
    assert_eq!(
        GitLabConfig::default()
            .with_base_url("https://forge.example.com/api/v4/")
            .api_url("user"),
        "https://forge.example.com/api/v4/user"
    );
    assert_eq!(
        GitLabConfig::default()
            .with_auth_scheme(GitLabAuthScheme::Bearer)
            .auth_scheme,
        GitLabAuthScheme::Bearer
    );
}

#[test]
fn project_paths_handle_nested_groups_and_ssh_remotes() {
    let project =
        GitLabProject::from_remote(&remote("https://gitlab.com/group/sub%20group/widget.git"))
            .unwrap();
    assert_eq!(project.path, "group/sub group/widget");
    assert_eq!(project.encoded_id(), "group/sub%20group/widget");
    assert_eq!(
        project.api_path("merge_requests/7/diffs"),
        "projects/group/sub%20group/widget/merge_requests/7/diffs"
    );

    let ssh = GitLabProject::from_remote(&remote("git@gitlab.acme.com:grp/app.git")).unwrap();
    assert_eq!(ssh.path, "grp/app");
    assert!(GitLabProject::from_remote(&remote("/local/path")).is_err());
}

#[test]
fn declares_gitlab_capabilities_and_kind() {
    let p = provider();
    assert_eq!(p.name(), "gitlab");
    assert_eq!(p.kind(), ForgeKind::GitLab);
    assert_eq!(
        p.capabilities(),
        CapabilitySet::forge(ForgeCapabilities::gitlab())
    );
    assert!(p.supports(&[ForgeCapability::MergeRequests, ForgeCapability::CiLogs]));
    assert!(!p.supports(&[ForgeCapability::PullRequests]));
    assert!(!p.supports(&[ForgeCapability::RequestChanges]));
}

#[test]
fn maps_mr_state_draft_and_mergeability() {
    let mr = MrWire {
        id: 42,
        iid: 7,
        title: "Improve caching".to_owned(),
        description: "Details".to_owned(),
        state: "opened".to_owned(),
        work_in_progress: true,
        author: AuthorWire {
            username: "alice".to_owned(),
            name: "Alice".to_owned(),
        },
        source_branch: "feature".to_owned(),
        target_branch: "main".to_owned(),
        sha: "head123".to_owned(),
        diff_refs: DiffRefsWire {
            base_sha: "base123".to_owned(),
            start_sha: "start123".to_owned(),
            head_sha: "head123".to_owned(),
        },
        web_url: "https://gitlab.com/acme/widget/-/merge_requests/7".to_owned(),
        updated_at: "2026-12-21T14:03:11Z".to_owned(),
        merge_status: "can_be_merged".to_owned(),
        reviewers: vec![ReviewerWire {
            username: "bob".to_owned(),
            name: "Bob".to_owned(),
            state: "approved".to_owned(),
        }],
        ..MrWire::default()
    };
    let pr = parse_mr(
        &mr,
        reviewers_from_mr(&mr),
        Vec::new(),
        Vec::new(),
        Diff::default(),
    );
    assert_eq!(pr.number, 7);
    assert_eq!(pr.id, "42");
    assert_eq!(pr.state, ReviewState::Draft);
    assert!(pr.draft);
    assert_eq!(pr.mergeable, Some(true));
    assert_eq!(pr.base_commit.as_str(), "base123");
    assert_eq!(pr.head_commit.as_str(), "head123");
    assert_eq!(pr.updated_at, Some(1797856991));
    assert_eq!(pr.reviewers.len(), 1);
    assert_eq!(pr.reviewers[0].state, ReviewState::Approved);

    let merged = MrWire {
        state: "merged".to_owned(),
        ..mr.clone()
    };
    assert_eq!(map_mr_state(&merged), ReviewState::Merged);
    let closed = MrWire {
        state: "closed".to_owned(),
        ..mr
    };
    assert_eq!(map_mr_state(&closed), ReviewState::Closed);
}

#[test]
fn maps_discussions_positions_resolution_and_suggestions() {
    let discussions = vec![DiscussionWire {
        id: "disc-1".to_owned(),
        individual_note: false,
        notes: vec![
            NoteWire {
                id: 101,
                body: "Please fix this\n```suggestion:-0+0\nlet x = 2;\n```".to_owned(),
                author: AuthorWire {
                    username: "bob".to_owned(),
                    name: "Bob".to_owned(),
                },
                created_at: "2026-12-21T14:04:00Z".to_owned(),
                position: Some(PositionWire {
                    old_path: "src/lib.rs".to_owned(),
                    new_path: "src/lib.rs".to_owned(),
                    old_line: None,
                    new_line: Some(12),
                }),
                resolvable: true,
                resolved: Some(false),
                ..NoteWire::default()
            },
            NoteWire {
                id: 102,
                body: "Done".to_owned(),
                author: AuthorWire {
                    username: "alice".to_owned(),
                    name: String::new(),
                },
                created_at: "2026-12-21T14:05:00Z".to_owned(),
                resolvable: true,
                resolved: Some(true),
                ..NoteWire::default()
            },
            NoteWire {
                id: 103,
                body: "added 1 line".to_owned(),
                system: true,
                ..NoteWire::default()
            },
        ],
    }];
    let comments = normalize_discussions(&discussions);
    assert_eq!(comments.len(), 2);
    assert_eq!(comments[0].thread_id.as_deref(), Some("disc-1"));
    assert_eq!(comments[0].path.as_deref(), Some("src/lib.rs"));
    assert_eq!(comments[0].line, Some(12));
    assert_eq!(comments[0].side, Some(DiffSide::New));
    assert_eq!(comments[0].resolved, Some(false));
    assert_eq!(comments[0].suggestion.as_deref(), Some("let x = 2;"));
    assert_eq!(comments[1].resolved, Some(true));
    assert_eq!(comments[1].author.name, "alice");
}

#[test]
fn maps_pipeline_jobs_to_check_runs() {
    let jobs = vec![
        JobWire {
            id: 500,
            name: "unit".to_owned(),
            stage: "test".to_owned(),
            status: "success".to_owned(),
            web_url: "https://gitlab.com/acme/widget/-/jobs/500".to_owned(),
            created_at: "2026-12-21T14:00:00Z".to_owned(),
            started_at: Some("2026-12-21T14:01:00Z".to_owned()),
            finished_at: Some("2026-12-21T14:02:00Z".to_owned()),
            ..JobWire::default()
        },
        JobWire {
            id: 501,
            name: "lint".to_owned(),
            stage: "test".to_owned(),
            status: "failed".to_owned(),
            failure_reason: Some("script_failure".to_owned()),
            ..JobWire::default()
        },
        JobWire {
            id: 502,
            name: "deploy".to_owned(),
            stage: "release".to_owned(),
            status: "canceled".to_owned(),
            ..JobWire::default()
        },
    ];
    let runs: Vec<CheckRun> = jobs.iter().map(job_to_check_run).collect();
    assert_eq!(runs[0].name, "test / unit");
    assert_eq!(runs[0].status, CheckStatus::Success);
    assert_eq!(runs[0].started_at, Some(1797856860));
    assert_eq!(runs[0].completed_at, Some(1797856920));
    assert_eq!(runs[1].status, CheckStatus::Failure);
    assert_eq!(runs[1].conclusion.as_deref(), Some("script_failure"));
    assert_eq!(runs[2].status, CheckStatus::Cancelled);
}

#[test]
fn parses_mr_diff_payload_into_valid_normalized_diff() {
    let diffs = vec![
        MrDiffWire {
            old_path: "src/lib.rs".to_owned(),
            new_path: "src/lib.rs".to_owned(),
            diff: "@@ -1,2 +1,3 @@\n fn main() {\n+    println!(\"hi\");\n }\n".to_owned(),
            ..MrDiffWire::default()
        },
        MrDiffWire {
            old_path: "old.txt".to_owned(),
            new_path: "new.txt".to_owned(),
            renamed_file: true,
            diff: String::new(),
            ..MrDiffWire::default()
        },
        MrDiffWire {
            old_path: "gone.txt".to_owned(),
            new_path: "gone.txt".to_owned(),
            deleted_file: true,
            diff: "@@ -1 +0,0 @@\n-old\n".to_owned(),
            ..MrDiffWire::default()
        },
    ];
    let diff = parse_mr_diffs(&diffs);
    diff.validate().unwrap();
    assert_eq!(diff.files.len(), 3);
    assert_eq!(diff.stats().additions, 1);
    assert_eq!(diff.files[1].status, hallmark_core::FileStatus::Renamed);
    assert_eq!(diff.files[2].status, hallmark_core::FileStatus::Deleted);
}

#[tokio::test]
async fn unsupported_capability_guards_return_errors() {
    let p = provider();
    let r = remote("https://gitlab.com/acme/widget.git");
    let err = p.check_logs(&r, 7, "500").await.unwrap_err();
    assert!(matches!(err, CoreError::UnsupportedCapability { .. }));

    let err = p
        .submit_review(&r, 7, ReviewEvent::RequestChanges, Some("no"))
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::UnsupportedCapability { .. }));
    assert!(p.config().auth_scheme == GitLabAuthScheme::PrivateToken);
    assert_eq!(p.http().cache_stats().entries, 0);
    let _ = PullRequestFilter::default();
    let _ = CacheMode::Conditional;
    let _ = HttpConfig::default();
}
