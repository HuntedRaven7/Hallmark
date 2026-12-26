//! M7 PR review session tab (#130): isolated worktree checkout, review, CI, since-last-review
//! and explicit cleanup confirmation, driven against real git worktrees and wiremock GitHub.
//!
//! No host PNG baselines are committed: assertions cover PNG dimensions, zero layout warnings,
//! element-tree keys/text and real filesystem effects on temporary fixture repositories.

use std::fs;
use std::path::Path;

use hallmark_test::git::GitFixture;
use hallmark_test::headless::{HeadlessRun, assert_png_size};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::{PNG_HEIGHT, PNG_WIDTH, capture_script, repo_app, tree_text};

const EXAMPLE_TOKEN: &str = "ghu_e2e_example_only_not_a_secret";
const ACCOUNT: &str = "github/github.com/alice";

fn fixture(name: &str) -> ResponseTemplate {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../hallmark-forge/tests/fixtures/github")
        .join(name);
    let body = fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
    ResponseTemplate::new(200)
        .set_body_raw(body, "application/json")
        .insert_header("etag", "W/\"m7-pr-review\"")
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
    for job_id in ["42", "5001", "5002"] {
        Mock::given(method("GET"))
            .and(path(format!(
                "/repos/acme/widget/actions/jobs/{job_id}/logs"
            )))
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
    }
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

fn assert_capture(run: &HeadlessRun) {
    run.tree()
        .expect("element tree")
        .assert_no_warnings()
        .expect("layout warnings");
    let png = run.png().expect("PNG snapshot");
    assert_png_size(&png.path, PNG_WIDTH, PNG_HEIGHT).expect("PNG size");
}

fn setup_repos(fixture: &GitFixture) -> (hallmark_test::git::GitRepo, std::path::PathBuf) {
    let bare = fixture.bare_remote("origin.git").expect("bare remote");
    let main = fixture
        .clone_remote(&bare, "main-work")
        .expect("clone main worktree");
    main.write_text("README.md", "initial\n")
        .expect("write README");
    main.commit_all("initial commit").expect("initial commit");
    main.push("origin", "main").expect("push main");

    main.git(["checkout", "-q", "-b", "fix/cache"])
        .expect("PR branch");
    main.write_text("src/cache.rs", "pub fn cached() -> bool { true }\n")
        .expect("write PR file");
    main.commit_all("add cache").expect("PR commit");
    main.push("origin", "fix/cache").expect("push PR branch");
    main.checkout("main").expect("back to main");
    main.write_text("README.md", "dirty main edit\n")
        .expect("dirty main README");
    main.write_text("untracked-notes.txt", "keep me\n")
        .expect("untracked main note");

    let fork_bare = fixture.bare_remote("fork.git").expect("fork remote");
    main.checkout_new("fork-work").expect("fork branch");
    main.write_text("fork-only.txt", "from contributor\n")
        .expect("fork file");
    main.commit_all("fork change").expect("fork commit");
    main.git([
        "push",
        "-q",
        &fork_bare.display().to_string(),
        "HEAD:refs/heads/fix/cache",
    ])
    .expect("push fork branch");
    main.checkout("main").expect("back to main again");
    (main, fork_bare)
}

fn main_state(main: &hallmark_test::git::GitRepo) -> (String, String) {
    (
        main.head().expect("main HEAD"),
        main.git(["status", "--porcelain", "-uall"])
            .expect("main status")
            .stdout,
    )
}

#[tokio::test]
async fn m7_pr_review_fork_checkout_comments_ci_and_cleanup() {
    let server = MockServer::start().await;
    mock_github(&server).await;
    let fixture = GitFixture::new().expect("fixture");
    let (main, fork_bare) = setup_repos(&fixture);
    let before = main_state(&main);

    let app = repo_app(main.path(), None)
        .arg("--hallmark-tabs")
        .arg("2")
        .env("HALLMARK_PR_API_BASE", server.uri())
        .env("HALLMARK_PR_TOKEN", EXAMPLE_TOKEN)
        .env("HALLMARK_PR_NUMBER", "7")
        .env("HALLMARK_PR_REPO", "acme/widget")
        .env("HALLMARK_PR_ACCOUNT", ACCOUNT)
        .env(
            "HALLMARK_PR_ACCOUNTS",
            "github/github.com/alice:alice,github/github.com/bob:bob",
        )
        .env("HALLMARK_PR_SOURCE_BRANCH", "fix/cache")
        .env("HALLMARK_PR_FORK_REPO", "contributor/widget")
        .env("HALLMARK_PR_FORK_URL", fork_bare.to_string_lossy().as_ref());

    let review = capture_script(
        &app,
        "m7-pr-review",
        "fork-review",
        "m7_pr_review_fork_review.json",
        600,
        15,
    );
    assert_capture(&review);
    let tree = review.tree().expect("fork review tree");
    for key in [
        "pr-review-view",
        "pr-review-toolbar",
        "pr-review-title",
        "pr-review-account-0",
        "pr-review-account-1",
        "pr-review-section-detail",
        "pr-review-section-files",
        "pr-review-section-ci",
        "pr-review-section-threads",
        "pr-review-section-since",
        "pr-review-section-compare",
        "pr-review-checkout-mode",
        "pr-review-my-decision",
        "pr-review-comment-0",
        "pr-review-activity-0",
    ] {
        tree.assert_key(key)
            .unwrap_or_else(|e| panic!("{e}\n{}", tree_text(&review)));
    }
    let text = tree_text(&review);
    for expected in [
        "Fork PR · read-only",
        "pr/7 (local only)",
        "alice: Use a conditional GET here.",
        "My review: Approved",
        "Worktree ready",
        "CI log 50",
        "Comment posted",
        "Review: Approved",
    ] {
        assert!(text.contains(expected), "missing {expected:?}: {text}");
    }
    let worktree = main.path().parent().unwrap().join("main-work-pr-7");
    assert!(worktree.is_dir(), "isolated fork worktree missing");
    assert_eq!(
        fs::read_to_string(worktree.join("fork-only.txt")).expect("fork file in worktree"),
        "from contributor\n"
    );
    assert_eq!(main_state(&main), before, "main working tree was modified");

    let posted = server.received_requests().await.expect("wiremock requests");
    assert!(
        posted.iter().any(|req| {
            req.method.as_str() == "POST"
                && req.url.path().ends_with("/pulls/7/comments")
                && String::from_utf8_lossy(&req.body).contains("Please guard the header")
        }),
        "typed review comment was not posted to GitHub"
    );
    let close_app = app
        .clone()
        .env("HALLMARK_PR_WORKTREE", worktree.to_string_lossy().as_ref());
    let closed = capture_script(
        &close_app,
        "m7-pr-review",
        "fork-close",
        "m7_pr_review_close_cleanup.json",
        300,
        10,
    );
    assert_capture(&closed);
    let text = tree_text(&closed);
    assert!(
        text.contains("Closed PR tab — isolated worktree removed")
            || text.contains("PR review worktree cleaned up"),
        "cleanup confirmation missing: {text}"
    );
    assert!(
        !worktree.exists(),
        "PR worktree should be cleaned up on confirmed close"
    );
    assert_eq!(main_state(&main), before, "main working tree was modified");
}

#[tokio::test]
async fn m7_pr_review_maintainer_edit_and_preserve_on_close() {
    let server = MockServer::start().await;
    mock_github(&server).await;
    let fixture = GitFixture::new().expect("fixture");
    let (main, _) = setup_repos(&fixture);
    let before = main_state(&main);

    let app = repo_app(main.path(), None)
        .arg("--hallmark-tabs")
        .arg("2")
        .env("HALLMARK_PR_API_BASE", server.uri())
        .env("HALLMARK_PR_TOKEN", EXAMPLE_TOKEN)
        .env("HALLMARK_PR_NUMBER", "7")
        .env("HALLMARK_PR_REPO", "acme/widget")
        .env("HALLMARK_PR_ACCOUNT", ACCOUNT)
        .env("HALLMARK_PR_SOURCE_BRANCH", "fix/cache")
        .env("HALLMARK_PR_EDITABLE", "1");

    let review = capture_script(
        &app,
        "m7-pr-review",
        "maintainer-review",
        "m7_pr_review_maintainer_review.json",
        480,
        12,
    );
    assert_capture(&review);
    let tree = review.tree().expect("maintainer review tree");
    tree.assert_key("pr-review-patch-line-0")
        .unwrap_or_else(|e| panic!("{e}\n{}", tree_text(&review)));
    let text = tree_text(&review);
    for expected in [
        "Same-repo PR · maintainer edit",
        "pr/7 (origin/fix/cache)",
        "Worktree ready",
    ] {
        assert!(text.contains(expected), "missing {expected:?}: {text}");
    }
    let worktree = main.path().parent().unwrap().join("main-work-pr-7");
    let upstream_out = fixture
        .git([
            "-C",
            &worktree.display().to_string(),
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ])
        .expect("upstream");
    let upstream = upstream_out.stdout_trimmed();
    assert_eq!(upstream, "origin/fix/cache");

    let close_app = app
        .clone()
        .env("HALLMARK_PR_WORKTREE", worktree.to_string_lossy().as_ref());
    let closed = capture_script(
        &close_app,
        "m7-pr-review",
        "maintainer-close",
        "m7_pr_review_close_keep.json",
        300,
        10,
    );
    assert_capture(&closed);
    let text = tree_text(&closed);
    assert!(
        text.contains("Closed PR tab — isolated worktree preserved"),
        "keep-worktree choice missing: {text}"
    );
    assert!(worktree.is_dir(), "worktree should be preserved on close");
    assert_eq!(main_state(&main), before, "main working tree was modified");
}

#[tokio::test]
async fn m7_pr_review_since_last_review_and_side_by_side_compare() {
    let server = MockServer::start().await;
    mock_github(&server).await;
    let fixture = GitFixture::new().expect("fixture");
    let (main, _) = setup_repos(&fixture);

    let app = repo_app(main.path(), None)
        .arg("--hallmark-tabs")
        .arg("2")
        .env("HALLMARK_PR_API_BASE", server.uri())
        .env("HALLMARK_PR_TOKEN", EXAMPLE_TOKEN)
        .env("HALLMARK_PR_NUMBER", "7")
        .env("HALLMARK_PR_REPO", "acme/widget")
        .env("HALLMARK_PR_ACCOUNT", ACCOUNT);

    let run = capture_script(
        &app,
        "m7-pr-review",
        "since-compare",
        "m7_pr_review_since_compare.json",
        300,
        10,
    );
    assert_capture(&run);
    let tree = run.tree().expect("since/compare tree");
    for key in [
        "pr-review-section-since",
        "pr-review-section-compare",
        "pr-review-compare-lane-0",
        "pr-review-compare-pr",
        "pr-review-compare-lane",
    ] {
        tree.assert_key(key)
            .unwrap_or_else(|e| panic!("{e}\n{}", tree_text(&run)));
    }
    let text = tree_text(&run);
    for expected in [
        "What changed since my last review",
        "Side-by-side comparison with a local lane",
        "Compare with local lane: Session 00",
    ] {
        assert!(text.contains(expected), "missing {expected:?}: {text}");
    }
}
