//! M4 Other forges and cross-forge unified inbox.
//!
//! Serves the recorded GitLab, Forgejo, Gitea and GitHub fixtures from four local wiremock
//! servers with example-only tokens and in-memory credentials, refreshes `UnifiedInbox`, and
//! opens a real git repository with remotes for all four forges in the headless Rune app.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hallmark_core::{ForgeKind, Remote, VcsBackend};
use hallmark_forge::accounts::{AccountId, AccountSource, AccountStore};
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use hallmark_forge::unified_inbox::{
    InboxAccountConfig, UnifiedInbox, UnifiedInboxOptions, UnifiedInboxTriage, UnifiedTriageIntent,
};
use hallmark_test::git::GitFixture;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::{assert_snapshot, capture, repo_app, skip_planned, tree_text};

const GH_TOKEN: &str = "ghu_e2e_example_only";
const GL_TOKEN: &str = "glpat-EXAMPLE_ONLY_NOT_A_SECRET";
const FJ_TOKEN: &str = "tea_FORGEJO_EXAMPLE_ONLY";
const GT_TOKEN: &str = "tea_GITEA_EXAMPLE_ONLY";

fn fixture(forge: &str, name: &str) -> ResponseTemplate {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../hallmark-forge/tests/fixtures")
        .join(forge)
        .join(name);
    let body = fs::read(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
    let mime = if file.extension().is_some_and(|e| e == "diff" || e == "txt") {
        "text/plain"
    } else {
        "application/json"
    };
    ResponseTemplate::new(200)
        .set_body_raw(body, mime)
        .insert_header("etag", "W/\"e2e-unified\"")
}

fn fast_client() -> ForgeHttpClient {
    ForgeHttpClient::new(HttpConfig {
        retry: RetryPolicy {
            max_retries: 0,
            ..RetryPolicy::default()
        },
        timeout: Duration::from_secs(5),
        ..HttpConfig::default()
    })
    .expect("forge HTTP client")
}

async fn mount(
    server: &MockServer,
    url_path: &str,
    header_pair: (&str, &str),
    reply: ResponseTemplate,
) {
    Mock::given(method("GET"))
        .and(path(url_path))
        .and(header(header_pair.0, header_pair.1))
        .respond_with(reply)
        .mount(server)
        .await;
}

#[tokio::test]
async fn m4_other_forges_unified_inbox() {
    let github = MockServer::start().await;
    let gitlab = MockServer::start().await;
    let forgejo = MockServer::start().await;
    let gitea = MockServer::start().await;

    // GitHub recorded fixtures (same normalized model as M3).
    let gh_header = format!("Bearer {GH_TOKEN}");
    let gh_auth = ("authorization", gh_header.as_str());
    mount(
        &github,
        "/user",
        gh_auth,
        fixture("auth", "user_alice.json"),
    )
    .await;
    mount(
        &github,
        "/repos/acme/widget/pulls",
        gh_auth,
        fixture("github", "pulls_list.json"),
    )
    .await;
    mount(
        &github,
        "/repos/acme/widget/pulls/7/reviews",
        gh_auth,
        fixture("github", "reviews_7.json"),
    )
    .await;
    mount(
        &github,
        "/repos/acme/widget/commits/head8/status",
        gh_auth,
        fixture("github", "combined_status_head8.json"),
    )
    .await;

    // GitLab recorded fixtures (private-token auth).
    let gl_auth = ("private-token", GL_TOKEN);
    mount(&gitlab, "/user", gl_auth, fixture("gitlab", "user.json")).await;
    mount(
        &gitlab,
        "/projects/acme%2Fwidget/merge_requests",
        gl_auth,
        fixture("gitlab", "mrs_list.json"),
    )
    .await;

    // Forgejo (Codeberg) recorded fixtures (token auth).
    let fj_header = format!("token {FJ_TOKEN}");
    let fj_auth = ("authorization", fj_header.as_str());
    mount(&forgejo, "/user", fj_auth, fixture("forgejo", "user.json")).await;
    mount(
        &forgejo,
        "/repos/acme/widget/pulls",
        fj_auth,
        fixture("forgejo", "pulls_list.json"),
    )
    .await;

    // Gitea recorded fixtures (token auth).
    let gt_header = format!("token {GT_TOKEN}");
    let gt_auth = ("authorization", gt_header.as_str());
    mount(&gitea, "/user", gt_auth, fixture("gitea", "user.json")).await;
    mount(
        &gitea,
        "/repos/acme/widget/pulls",
        gt_auth,
        fixture("gitea", "pulls_list.json"),
    )
    .await;
    mount(
        &gitea,
        "/repos/acme/widget/statuses/head7",
        gt_auth,
        fixture("gitea", "statuses_head7.json"),
    )
    .await;

    let creds = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let accounts = AccountStore::new(Arc::clone(&creds));
    let accounts_data = [
        ("github/github.com/alice", GH_TOKEN, github.uri()),
        ("gitlab/gitlab.com/alice", GL_TOKEN, gitlab.uri()),
        ("forgejo/codeberg.org/alice", FJ_TOKEN, forgejo.uri()),
        ("gitea/gitea.com/alice", GT_TOKEN, gitea.uri()),
    ];
    let mut configs = Vec::new();
    for (id, token, base) in &accounts_data {
        let account = AccountId::parse(id).expect("account id");
        accounts
            .add_account(
                account.clone(),
                SecretToken::new(*token),
                AccountSource::DeviceFlow,
                true,
            )
            .await
            .expect("add account");
        let remote = Remote {
            name: "origin".to_owned(),
            url: match account.forge() {
                ForgeKind::GitHub => "https://github.com/acme/widget.git",
                ForgeKind::GitLab => "https://gitlab.com/acme/widget.git",
                ForgeKind::Forgejo => "https://codeberg.org/acme/widget.git",
                ForgeKind::Gitea => "https://gitea.com/acme/widget.git",
            }
            .to_owned(),
            forge: None,
        };
        configs.push(InboxAccountConfig::new(
            account,
            base.to_string(),
            vec![remote],
        ));
    }

    let inbox = UnifiedInbox::from_configs(configs, Arc::clone(&creds), fast_client());
    let snapshot = inbox.refresh(UnifiedInboxOptions::default()).await;
    assert!(
        snapshot.failures.is_empty(),
        "unexpected unified inbox failures: {:?}",
        snapshot.failures
    );
    assert!(
        snapshot.items.len() >= 4,
        "expected items from all four forges"
    );
    for forge in [
        ForgeKind::GitHub,
        ForgeKind::GitLab,
        ForgeKind::Forgejo,
        ForgeKind::Gitea,
    ] {
        assert!(
            snapshot.items.iter().any(|row| row.forge == forge),
            "unified inbox missing {forge:?}"
        );
    }
    // Cross-forge keyboard triage opens the highest-priority item.
    let mut triage = UnifiedInboxTriage::new(Default::default(), Default::default());
    triage.apply_snapshot(snapshot.clone());
    assert!(triage.selected_item().is_some());
    assert!(matches!(
        triage.handle_key(hallmark_forge::github::inbox::TriageKey::Open),
        Some(UnifiedTriageIntent::Open(_))
    ));
    // Incremental ETag refresh and secret hygiene.
    let second = inbox.refresh(UnifiedInboxOptions::default()).await;
    assert!(second.incremental, "second refresh should use ETag cache");
    let serialized = serde_json::to_string(&snapshot).expect("serialize snapshot");
    for (_, token, _) in &accounts_data {
        assert!(
            !serialized.contains(*token),
            "token leaked into serialized inbox"
        );
    }

    // A real git repo whose remotes span all four forges, opened in the headless app.
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("multi-forge").expect("init");
    repo.write_text("README.md", "Cross-forge review fixture\n")
        .expect("write");
    repo.commit_all("base").expect("commit");
    for (name, url) in [
        ("github", "https://github.com/acme/widget.git"),
        ("gitlab", "https://gitlab.com/acme/widget.git"),
        ("forgejo", "https://codeberg.org/acme/widget.git"),
        ("gitea", "https://gitea.com/acme/widget.git"),
    ] {
        repo.git(["remote", "add", name, url]).expect("add remote");
    }
    let backend = hallmark_git::GitBackend::new();
    let opened = hallmark_git::process::block_on(backend.open(repo.path())).expect("open repo");
    assert_eq!(opened.remotes.len(), 4);
    for forge in [
        ForgeKind::GitHub,
        ForgeKind::GitLab,
        ForgeKind::Forgejo,
        ForgeKind::Gitea,
    ] {
        assert!(
            opened.remotes.iter().any(|r| r.forge == Some(forge)),
            "repo remote detection missing {forge:?}"
        );
    }

    let captured = capture(
        &repo_app(repo.path(), Some("changes")),
        "m4-forges",
        "multi-forge-repo",
    );
    assert_snapshot(&captured, "m4-forges", "multi-forge-repo");
    captured
        .tree()
        .expect("tree")
        .assert_text_contains("diff-title", "Hallmark — multi-forge")
        .expect("repo title");
    assert!(tree_text(&captured).contains("No changes"));

    skip_planned(
        "M4 cross-forge inbox UI",
        "hallmark-app has no forge inbox view yet; normalized UnifiedInbox is exercised against recorded fixtures",
    );
}
