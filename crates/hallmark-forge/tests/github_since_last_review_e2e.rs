//! End-to-end test for #50: real local Git range diff across a force-push/rebase, anchored
//! by a locally stored last-reviewed head and replayed through a mock GitHub server.

#![forbid(unsafe_code)]

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hallmark_core::{CommitId, Diff, FileDiff, FileStatus, Remote};
use hallmark_forge::accounts::AccountId;
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::github::since_last_review::{
    AnchorSource, CommentContextStatus, CommitGraphNode, ReviewAnchorStore,
};
use hallmark_forge::github::timeline::parse_unified_hunks;
use hallmark_forge::github::{GitHubConfig, GitHubProvider};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "ghu_e2e_review_example_not_a_secret";
const ACCOUNT: &str = "github/github.com/alice";

struct TempRepo {
    root: PathBuf,
    gitconfig: PathBuf,
}

impl TempRepo {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "hallmark-e2e-review-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create temp repo");
        let gitconfig = root.join("empty-gitconfig");
        fs::write(&gitconfig, b"").expect("empty gitconfig");
        Self { root, gitconfig }
    }

    fn git<I, S>(&self, args: I) -> String
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = Command::new("git");
        for cfg in [
            "-c",
            "init.defaultBranch=main",
            "-c",
            "core.autocrlf=false",
            "-c",
            "commit.gpgsign=false",
        ] {
            cmd.arg(cfg);
        }
        cmd.args(args)
            .current_dir(&self.root)
            .env("GIT_CONFIG_GLOBAL", &self.gitconfig)
            .env("GIT_AUTHOR_NAME", "Hallmark E2E")
            .env("GIT_AUTHOR_EMAIL", "e2e@hallmark.invalid")
            .env("GIT_COMMITTER_NAME", "Hallmark E2E")
            .env("GIT_COMMITTER_EMAIL", "e2e@hallmark.invalid");
        let output = cmd.output().expect("run git");
        assert!(
            output.status.success(),
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn write(&self, rel: &str, content: &str) {
        let full = self.root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(full, content).expect("write file");
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Build a normalized [`Diff`] from `git diff --unified=3 <from> <to>`.
fn git_range_diff(repo: &TempRepo, from: &str, to: &str) -> Diff {
    let names = repo.git(["diff", "--name-only", from, to]);
    let mut files = Vec::new();
    for path in names.lines().filter(|l| !l.is_empty()) {
        let patch = repo.git(["diff", "--unified=3", from, to, "--", path]);
        let hunks = parse_unified_hunks(&patch);
        files.push(FileDiff {
            path: path.to_owned(),
            status: FileStatus::Modified,
            old_mode: None,
            new_mode: None,
            rename: None,
            binary: None,
            hunks,
            mode_change_only: false,
        });
    }
    Diff {
        files,
        truncated: false,
    }
}

fn provider_for(server: &MockServer) -> GitHubProvider {
    let creds = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    creds.set_token(ACCOUNT, SecretToken::new(TOKEN)).unwrap();
    let http = ForgeHttpClient::new(HttpConfig {
        retry: RetryPolicy {
            max_retries: 1,
            base_delay: Duration::from_millis(1),
            ..RetryPolicy::default()
        },
        timeout: Duration::from_secs(5),
        ..HttpConfig::default()
    })
    .unwrap();
    GitHubProvider::new(
        GitHubConfig::default().with_api_base(server.uri()),
        http,
        creds,
        AccountId::parse(ACCOUNT).unwrap(),
    )
}

fn remote() -> Remote {
    Remote {
        name: "origin".to_owned(),
        url: "https://github.com/acme/widget.git".to_owned(),
        forge: None,
    }
}

#[tokio::test]
async fn range_diff_survives_rebase_with_comments_in_context_and_local_anchor() {
    // Real local git history: reviewed head -> force-push/rebased head.
    let git = TempRepo::new();
    git.git(["init", "-q", "-b", "main"]);
    git.write("src/lib.rs", "base\n");
    git.git(["add", "-A"]);
    git.git(["commit", "-q", "-m", "base"]);
    let base = git.git(["rev-parse", "HEAD"]);

    git.git(["checkout", "-q", "-b", "feature"]);
    git.write("src/lib.rs", "reviewed\n");
    git.write("src/cache.rs", "line 1\nline 2\nline 3\n");
    git.git(["add", "-A"]);
    git.git(["commit", "-q", "-m", "reviewed state"]);
    let reviewed = git.git(["rev-parse", "HEAD"]);

    // Rebase onto base: `reviewed` is no longer an ancestor of the new head.
    git.git(["reset", "-q", "--hard", &base]);
    git.write("src/lib.rs", "rebased implementation\n");
    git.write("src/cache.rs", "line 1\nchanged line 2\nline 3\nline 4\n");
    git.write("src/new.rs", "new file after review\n");
    git.git(["add", "-A"]);
    git.git(["commit", "-q", "-m", "rebased state"]);
    let current = git.git(["rev-parse", "HEAD"]);
    assert_ne!(reviewed, current);
    assert!(git_range_diff(&git, &reviewed, &current).files.len() >= 2);

    // Mock GitHub endpoints describing the rewritten PR.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "number": 7,
            "title": "Rebase example",
            "state": "open",
            "user": {"login": "bob"},
            "head": {"ref": "feature", "sha": current, "repo": {"full_name": "acme/widget"}},
            "base": {"ref": "main", "sha": base, "repo": {"full_name": "acme/widget"}},
            "updated_at": "2026-12-22T12:00:00Z"
        })))
        .mount(&server)
        .await;
    for suffix in ["files", "commits"] {
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/widget/pulls/7/{suffix}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/pulls/7/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": 55, "user": {"login": "alice"}, "state": "APPROVED",
            "commit_id": reviewed, "submitted_at": "2026-12-22T10:00:00Z"
        }])))
        .mount(&server)
        .await;
    let timeline_endpoint = "/repos/acme/widget/issues/7/timeline";
    Mock::given(method("GET"))
        .and(path(timeline_endpoint))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "id": 100, "event": "reviewed", "actor": {"login": "alice"},
                "commit_id": reviewed, "state": "approved",
                "created_at": "2026-12-22T10:00:00Z"
            },
            {
                "id": 101, "event": "head_ref_force_pushed", "actor": {"login": "bob"},
                "commit_id": current, "created_at": "2026-12-22T11:00:00Z"
            }
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/issues/7/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/pulls/7/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "id": 900, "user": {"login": "alice"},
            "body": "Please keep this cache key stable",
            "path": "src/cache.rs", "line": 2, "side": "RIGHT",
            "created_at": "2026-12-22T10:01:00Z"
        }])))
        .mount(&server)
        .await;
    for suffix in ["check-runs", "status"] {
        Mock::given(method("GET"))
            .and(path(format!(
                "/repos/acme/widget/commits/{current}/{suffix}"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(
                if suffix == "check-runs" {
                    json!({"total_count": 0, "check_runs": []})
                } else {
                    json!({"state": "success", "statuses": []})
                }
            )))
            .mount(&server)
            .await;
    }

    let provider = provider_for(&server);
    let local_store_path = git.root.join("review-anchors.json");
    let mut store = ReviewAnchorStore::at(&local_store_path).expect("anchor store");

    // Record the last reviewed head locally (derived from alice's review event).
    let entry = provider
        .record_last_review(&remote(), 7, "alice", &mut store)
        .await
        .expect("record last review");
    assert_eq!(entry.head, CommitId(reviewed.clone()));
    assert_eq!(entry.review_event_id.as_deref(), Some("issue_event:100"));
    assert_eq!(
        ReviewAnchorStore::at(&local_store_path)
            .expect("reload store")
            .get("acme/widget", 7, "alice")
            .unwrap()
            .head,
        CommitId(reviewed.clone())
    );

    let range_diff = git_range_diff(&git, &reviewed, &current);
    let base_oid = CommitId(base);
    let graph = vec![
        CommitGraphNode {
            sha: base_oid.clone(),
            parents: vec![],
        },
        CommitGraphNode {
            sha: CommitId(reviewed.clone()),
            parents: vec![base_oid.clone()],
        },
        CommitGraphNode {
            sha: CommitId(current.clone()),
            parents: vec![base_oid],
        },
    ];

    let range = provider
        .since_my_last_review_with_diff(&remote(), 7, "alice", &store, range_diff.clone(), &graph)
        .await
        .expect("since my last review");
    assert_eq!(range.source, AnchorSource::LocalStore);
    assert_eq!(range.from, CommitId(reviewed.clone()));
    assert_eq!(range.to, CommitId(current));
    assert!(range.changed);
    assert!(range.rebased);
    assert_eq!(range.anchor_reachable, Some(false));
    assert!(range.force_pushes >= 1);
    assert_eq!(range.diff, range_diff);
    assert_eq!(range.comments_in_context.len(), 1);
    assert_eq!(
        range.comments_in_context[0].status,
        CommentContextStatus::Unchanged
    );
    assert!(range.comments_in_context[0].line_still_present);

    // Even if GitHub truncates the timeline, the local anchor keeps the reviewed head.
    Mock::given(method("GET"))
        .and(path(timeline_endpoint))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .with_priority(1)
        .mount(&server)
        .await;
    let truncated = provider
        .since_my_last_review(&remote(), 7, "alice", &store)
        .await
        .expect("range with truncated timeline");
    assert_eq!(truncated.source, AnchorSource::LocalStore);
    assert_eq!(truncated.from, CommitId(reviewed));

    let serialized = serde_json::to_string(&range).expect("serialize range");
    assert!(!serialized.contains(TOKEN));
}
