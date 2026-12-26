//! Contract and real-worktree tests for the PR review session tab (#130).
//!
//! Recorded GitHub fixtures are served by a local wiremock server with an example-only token;
//! checkout and cleanup run against real local bare remotes with a dirty main working tree to
//! prove the main tree is never modified.

#![forbid(unsafe_code)]

use hallmark_app::pr_review::{
    self, PrMutationApproval, PrReviewAction, PrReviewEvent, PrReviewTab,
};
use hallmark_core::{DiffSide, NewComment, RepoId, ReviewEvent};
use hallmark_git::{PrCheckoutSpec, process::block_on};
use hallmark_test::git::{GitFixture, GitRepo};
use std::fs;
use std::path::{Path, PathBuf};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const EXAMPLE_TOKEN: &str = "ghu_e2e_example_only_not_a_secret";
const ACCOUNT: &str = "github/github.com/alice";

fn fixture(name: &str) -> ResponseTemplate {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../hallmark-forge/tests/fixtures/github")
        .join(name);
    let body = fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
    ResponseTemplate::new(200)
        .set_body_raw(body, "application/json")
        .insert_header("etag", "W/\"pr-review-contract\"")
}

async fn mock_github(server: &MockServer) {
    let auth = format!("Bearer {EXAMPLE_TOKEN}");
    for (url_path, fixture_name) in [
        ("/repos/acme/widget/pulls/7", "pull_detail_7.json"),
        ("/repos/acme/widget/pulls/7/files", "pull_files_7.json"),
        ("/repos/acme/widget/pulls/7/commits", "pull_commits_7.json"),
        ("/repos/acme/widget/pulls/7/reviews", "pull_reviews_7.json"),
        (
            "/repos/acme/widget/issues/7/timeline",
            "issue_timeline_7.json",
        ),
        (
            "/repos/acme/widget/issues/7/comments",
            "issue_comments_7.json",
        ),
        (
            "/repos/acme/widget/pulls/7/comments",
            "pull_comments_7.json",
        ),
        (
            "/repos/acme/widget/commits/head7/check-runs",
            "check_runs_head7.json",
        ),
        (
            "/repos/acme/widget/commits/head7/status",
            "combined_status_head7.json",
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(url_path))
            .and(header("authorization", auth.as_str()))
            .respond_with(fixture(fixture_name))
            .mount(server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/actions/jobs/42/logs"))
        .and(header("authorization", auth.as_str()))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                fs::read_to_string(
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../hallmark-forge/tests/fixtures/github/job_logs.txt"),
                )
                .expect("read job_logs.txt"),
                "text/plain",
            ),
        )
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widget/pulls/7/comments"))
        .and(header("authorization", auth.as_str()))
        .respond_with(fixture("created_comment.json"))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widget/pulls/7/reviews"))
        .and(header("authorization", auth.as_str()))
        .respond_with(fixture("created_review.json"))
        .mount(server)
        .await;
}

#[tokio::test]
async fn load_normalizes_detail_timeline_files_ci_threads_and_since_review() {
    let server = MockServer::start().await;
    mock_github(&server).await;
    let event = block_on(pr_review::perform(PrReviewAction::Load {
        session_id: "pr-7".into(),
        repo_slug: "acme/widget".to_owned(),
        remote_url: String::new(),
        number: 7,
        account: ACCOUNT.to_owned(),
        api_base: Some(server.uri()),
        env_token: Some(EXAMPLE_TOKEN.to_owned()),
    }));
    let PrReviewEvent::Loaded { tab, .. } = event else {
        panic!("expected Loaded, got {event:?}");
    };
    assert_eq!(tab.number, 7);
    assert_eq!(tab.title, "Fix conditional request caching");
    assert!(tab.loaded);
    assert!(!tab.timeline.is_empty(), "timeline missing");
    assert!(!tab.files.is_empty(), "changed files missing");
    assert!(!tab.checks.is_empty(), "CI checks missing");
    assert!(!tab.threads.is_empty(), "inline review threads missing");
    let since = tab.since.as_ref().expect("since last review");
    assert!(since.changed);
    assert_eq!(since.from, "c2");
    assert_eq!(since.reviewer, "alice");
    assert!(
        !serde_json::to_string(&tab)
            .expect("serialize tab")
            .contains(EXAMPLE_TOKEN),
        "token leaked into state"
    );

    let logs = block_on(pr_review::perform(PrReviewAction::LoadLogs {
        session_id: "pr-7".into(),
        repo_slug: "acme/widget".to_owned(),
        remote_url: String::new(),
        check_id: "42".to_owned(),
        account: ACCOUNT.to_owned(),
        api_base: Some(server.uri()),
        env_token: Some(EXAMPLE_TOKEN.to_owned()),
    }));
    let PrReviewEvent::Logs { logs, .. } = logs else {
        panic!("expected Logs, got {logs:?}");
    };
    assert!(!logs.is_empty());
    assert!(!logs.contains(EXAMPLE_TOKEN));
}

#[tokio::test]
async fn mutations_are_refused_without_approval_and_post_when_confirmed() {
    let server = MockServer::start().await;
    mock_github(&server).await;
    let comment = NewComment {
        body: "Use a conditional GET here.".to_owned(),
        path: Some("src/http/cache.rs".to_owned()),
        line: Some(4),
        side: Some(DiffSide::New),
        thread_id: None,
        suggestion: Some("return cached;".to_owned()),
    };
    let refused = block_on(pr_review::perform(PrReviewAction::PostComment {
        session_id: "pr-7".into(),
        repo_slug: "acme/widget".to_owned(),
        remote_url: String::new(),
        number: 7,
        account: ACCOUNT.to_owned(),
        comment: comment.clone(),
        api_base: Some(server.uri()),
        env_token: Some(EXAMPLE_TOKEN.to_owned()),
        approval: PrMutationApproval::Refused,
    }));
    assert!(matches!(refused, PrReviewEvent::Error { .. }));
    assert_eq!(server.received_requests().await.unwrap().len(), 0);

    let posted = block_on(pr_review::perform(PrReviewAction::PostComment {
        session_id: "pr-7".into(),
        repo_slug: "acme/widget".to_owned(),
        remote_url: String::new(),
        number: 7,
        account: ACCOUNT.to_owned(),
        comment,
        api_base: Some(server.uri()),
        env_token: Some(EXAMPLE_TOKEN.to_owned()),
        approval: PrMutationApproval::Confirmed,
    }));
    assert!(matches!(posted, PrReviewEvent::CommentPosted { .. }));

    let review = block_on(pr_review::perform(PrReviewAction::SubmitReview {
        session_id: "pr-7".into(),
        repo_slug: "acme/widget".to_owned(),
        remote_url: String::new(),
        number: 7,
        account: ACCOUNT.to_owned(),
        event: ReviewEvent::Approve,
        body: Some("Ship it".to_owned()),
        api_base: Some(server.uri()),
        env_token: Some(EXAMPLE_TOKEN.to_owned()),
        approval: PrMutationApproval::Confirmed,
    }));
    assert!(matches!(
        review,
        PrReviewEvent::ReviewSubmitted {
            event: ReviewEvent::Approve,
            ..
        }
    ));
    let posts: Vec<_> = server
        .received_requests()
        .await
        .expect("requests")
        .into_iter()
        .filter(|req| req.method.as_str() == "POST")
        .collect();
    assert_eq!(posts.len(), 2, "expected comment and review POSTs");
}

fn main_state(repo: &GitRepo) -> (String, String) {
    (
        repo.head().expect("main HEAD"),
        repo.git(["status", "--porcelain", "-uall"])
            .expect("main status")
            .stdout,
    )
}

fn setup_repos(fixture: &GitFixture) -> (GitRepo, PathBuf) {
    let bare = fixture.bare_remote("origin.git").expect("bare remote");
    let main = fixture
        .clone_remote(&bare, "main-work")
        .expect("clone main worktree");
    main.write_text("README.md", "initial\n").expect("write");
    main.commit_all("initial commit").expect("commit");
    main.push("origin", "main").expect("push main");

    main.checkout_new("fix-cache").expect("pr branch");
    main.write_text("src/cache.rs", "pub fn cached() -> bool { true }\n")
        .expect("write PR file");
    main.commit_all("add cache").expect("PR commit");
    main.push("origin", "fix-cache").expect("push PR branch");
    main.checkout("main").expect("back to main");
    main.write_text("README.md", "dirty main edit\n")
        .expect("dirty README");
    main.write_text("untracked-notes.txt", "keep me\n")
        .expect("untracked file");

    let fork_bare = fixture.bare_remote("fork.git").expect("fork remote");
    main.checkout_new("fork-work").expect("fork branch");
    main.write_text("fork-only.txt", "from contributor\n")
        .expect("fork file");
    main.commit_all("fork change").expect("fork commit");
    main.git([
        "push",
        "-q",
        &fork_bare.display().to_string(),
        "HEAD:refs/heads/fix-cache",
    ])
    .expect("push fork branch");
    main.checkout("main").expect("back to main again");
    (main, fork_bare)
}

#[tokio::test]
async fn fork_and_maintainer_edit_checkouts_never_touch_main_tree() {
    let fixture = GitFixture::new().expect("fixture");
    let (main, fork_bare) = setup_repos(&fixture);
    let before = main_state(&main);
    let main_root = main.path();

    // Fork PR, read-only: fetch directly from fork URL without changing remotes.
    let mut fork_tab = PrReviewTab {
        number: 7,
        repo_slug: "acme/widget".to_owned(),
        source_branch: "fix-cache".to_owned(),
        target_branch: "main".to_owned(),
        fork_repo: Some("contributor/widget".to_owned()),
        fork_url: Some(fork_bare.to_string_lossy().into_owned()),
        editable: false,
        is_fork: true,
        loaded_by: ACCOUNT.to_owned(),
        ..PrReviewTab::default()
    };
    let spec = fork_tab.checkout_spec(main_root);
    let checked_out = block_on(pr_review::perform(PrReviewAction::Checkout {
        session_id: "pr-7".into(),
        repo_id: RepoId::new("acme/widget"),
        main_root: main_root.to_path_buf(),
        spec,
        approval: PrMutationApproval::Confirmed,
    }));
    let PrReviewEvent::CheckoutReady { checkout, .. } = checked_out else {
        panic!("expected CheckoutReady, got {checked_out:?}");
    };
    assert!(!checkout.editable);
    assert_eq!(checkout.tracking, "local only");
    assert_eq!(checkout.added_remote, None);
    let fork_worktree = PathBuf::from(&checkout.worktree_path);
    assert!(fork_worktree.is_dir());
    assert_eq!(
        fs::read_to_string(fork_worktree.join("fork-only.txt")).expect("fork file in worktree"),
        "from contributor\n"
    );
    assert_eq!(main_state(&main), before, "main working tree changed");

    let cleaned = block_on(pr_review::perform(PrReviewAction::Cleanup {
        session_id: "pr-7".into(),
        repo_id: RepoId::new("acme/widget"),
        main_root: main_root.to_path_buf(),
        worktree_path: checkout.worktree_path.clone(),
        approval: PrMutationApproval::Confirmed,
    }));
    assert!(matches!(cleaned, PrReviewEvent::CleanedUp { .. }));
    assert!(!fork_worktree.exists());
    assert_eq!(main_state(&main), before);

    // Same-repo PR, maintainer edit: local branch tracks origin/fix-cache.
    fork_tab.fork_repo = None;
    fork_tab.fork_url = None;
    fork_tab.is_fork = false;
    fork_tab.editable = true;
    fork_tab.number = 8;
    let spec: PrCheckoutSpec = fork_tab.checkout_spec(main_root);
    let checked_out = block_on(pr_review::perform(PrReviewAction::Checkout {
        session_id: "pr-8".into(),
        repo_id: RepoId::new("acme/widget"),
        main_root: main_root.to_path_buf(),
        spec,
        approval: PrMutationApproval::Confirmed,
    }));
    let PrReviewEvent::CheckoutReady { checkout, .. } = checked_out else {
        panic!("expected CheckoutReady, got {checked_out:?}");
    };
    assert!(checkout.editable);
    assert_eq!(checkout.tracking, "origin/fix-cache");
    assert_eq!(
        main.git([
            "-C",
            &checkout.worktree_path,
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}"
        ])
        .expect("upstream")
        .stdout_trimmed(),
        "origin/fix-cache"
    );
    assert_eq!(main_state(&main), before, "main working tree changed");

    let cleaned = block_on(pr_review::perform(PrReviewAction::Cleanup {
        session_id: "pr-8".into(),
        repo_id: RepoId::new("acme/widget"),
        main_root: main_root.to_path_buf(),
        worktree_path: checkout.worktree_path.clone(),
        approval: PrMutationApproval::Confirmed,
    }));
    assert!(matches!(cleaned, PrReviewEvent::CleanedUp { .. }));
    assert_eq!(main_state(&main), before);
}
