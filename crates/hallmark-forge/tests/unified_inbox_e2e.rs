//! Contract and end-to-end tests for M4 issues #54, #55 and #56.
//!
//! - #54: read-only `glab` and `tea` import from sanitized fixtures with explicit
//!   confirmation and no secrets in logs or serialized UI state.
//! - #55: account scoping, per-account/per-forge permission overrides and
//!   least-privilege selection against a mock forge server.
//! - #56: one cross-forge "waiting on you" list over GitHub, GitLab, Forgejo and
//!   Gitea mock servers with forge/account badges, failure isolation, capability
//!   gating, ETag incremental refresh, filtering, sorting and keyboard triage.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hallmark_core::{ForgeCapability, ForgeKind, Remote, ReviewState};
use hallmark_forge::accounts::{
    AccountError, AccountId, AccountSource, AccountStore, Permission, PermissionLevel,
    PermissionOrigin,
};
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver,
};
use hallmark_forge::github::inbox::{InboxFilter, InboxReason, InboxSort, TriageKey};
use hallmark_forge::glab_import::{
    FnGlabCliRunner, GlabCliOutput, GlabCliRunner, GlabImportError, GlabImporter,
};
use hallmark_forge::http::{CacheMode, ForgeHttpClient, HttpConfig, Request, RetryPolicy};
use hallmark_forge::tea_import::{
    FnTeaCliRunner, TeaCliOutput, TeaCliRunner, TeaImportError, TeaImporter,
};
use hallmark_forge::unified_inbox::{
    InboxAccountConfig, UnifiedInbox, UnifiedInboxOptions, UnifiedInboxTriage, UnifiedTriageIntent,
    required_capability,
};
use serde_json::json;
use wiremock::matchers::{header, header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const GLAB_ALICE_TOKEN: &str = "glpat-EXAMPLE_ONLY_NOT_A_SECRET";
const GLAB_BOB_TOKEN: &str = "glpat-SECOND_EXAMPLE_ONLY";
const GLAB_CLI_TOKEN: &str = "glpat-CLI_EXAMPLE_ONLY";
const TEA_ALICE_TOKEN: &str = "tea_EXAMPLE_ONLY_NOT_A_SECRET";
const TEA_BOB_TOKEN: &str = "tea_SECOND_EXAMPLE_ONLY";

fn fixture(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(relative)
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
    .unwrap()
}

fn credentials() -> Arc<ForgeCredentials> {
    Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ))
}

fn remote(url: &str) -> Remote {
    Remote {
        name: "origin".to_owned(),
        url: url.to_owned(),
        forge: None,
    }
}

fn account(forge: ForgeKind, host: &str, login: &str) -> AccountId {
    AccountId::new(forge, host, Some(login))
}

/// #54: config-only import of `glab` and `tea` credentials, with confirmation,
/// read-only CLI allowlist and no secrets in logs or UI serializations.
#[tokio::test]
async fn glab_and_tea_config_import_with_confirmation_and_redaction() {
    let creds = credentials();
    let accounts = AccountStore::new(Arc::clone(&creds));

    let glab_config = fixture("glab/config.yml");
    let before = std::fs::read_to_string(&glab_config).unwrap();
    let glab = GlabImporter::system()
        .with_config_path(&glab_config)
        .with_runner(Arc::new(FnGlabCliRunner::new(|args| {
            panic!("glab config should avoid spawning a subprocess: {args:?}")
        })));
    let preview = glab.preview().unwrap();
    assert_eq!(preview.accounts.len(), 2);
    assert_eq!(preview.accounts[0].account_id, "gitlab/gitlab.com/alice");
    assert_eq!(
        preview.accounts[1].account_id,
        "gitlab/gitlab.corp.example/bob"
    );
    let preview_json = serde_json::to_string(&preview).unwrap();
    for token in [GLAB_ALICE_TOKEN, GLAB_BOB_TOKEN] {
        assert!(!preview_json.contains(token), "token leaked in preview");
    }
    assert!(matches!(
        glab.import_confirmed(&creds, preview.confirm_selected(&[])),
        Err(GlabImportError::ImportNotConfirmed)
    ));
    let imported = accounts
        .import_glab(&glab, preview.confirm())
        .await
        .unwrap();
    assert_eq!(imported.len(), 2);
    assert!(
        imported
            .iter()
            .all(|info| info.source == AccountSource::GlabConfig)
    );
    assert_eq!(
        creds
            .token("gitlab/gitlab.com/alice")
            .unwrap()
            .unwrap()
            .expose(),
        GLAB_ALICE_TOKEN
    );
    assert_eq!(std::fs::read_to_string(&glab_config).unwrap(), before);

    // Tea config fixture plus read-only `whoami` fallback for a host without user.
    let tea_config = fixture("tea/config.yml");
    let before = std::fs::read_to_string(&tea_config).unwrap();
    let whoami = std::fs::read_to_string(fixture("tea/whoami.json")).unwrap();
    let runner = Arc::new(FnTeaCliRunner::new(move |args| {
        assert_eq!(args, &["whoami".to_owned()]);
        Ok(TeaCliOutput {
            stdout: whoami.clone(),
            ..TeaCliOutput::default()
        })
    }));
    let tea = TeaImporter::system()
        .with_config_path(&tea_config)
        .with_runner(runner.clone());
    assert!(matches!(
        runner.run(&["login".to_owned()]),
        Err(TeaImportError::UnsafeCommand)
    ));
    let preview = tea.preview().unwrap();
    assert_eq!(preview.accounts.len(), 2);
    assert_eq!(preview.accounts[0].account_id, "forgejo/codeberg.org/alice");
    assert_eq!(preview.accounts[1].account_id, "gitea/gitea.com/bob");
    let accounts = accounts.import_tea(&tea, preview.confirm()).await.unwrap();
    assert_eq!(accounts.len(), 4);
    assert_eq!(
        creds
            .token("forgejo/codeberg.org/alice")
            .unwrap()
            .unwrap()
            .expose(),
        TEA_ALICE_TOKEN
    );
    assert_eq!(
        creds
            .token("gitea/gitea.com/bob")
            .unwrap()
            .unwrap()
            .expose(),
        TEA_BOB_TOKEN
    );
    let ui_json = serde_json::to_string(&accounts).unwrap();
    for token in [
        GLAB_ALICE_TOKEN,
        GLAB_BOB_TOKEN,
        TEA_ALICE_TOKEN,
        TEA_BOB_TOKEN,
    ] {
        assert!(!ui_json.contains(token), "token leaked in account list");
    }
    assert_eq!(std::fs::read_to_string(&tea_config).unwrap(), before);
}

/// #54: `glab auth status` + `glab auth token` fallback enforces the strict
/// read-only argv allowlist and uses only sanitized fixture data.
#[tokio::test]
async fn glab_cli_fallback_is_read_only_and_allowlisted() {
    let creds = credentials();
    let status = std::fs::read_to_string(fixture("glab/auth_status.txt")).unwrap();
    let token = std::fs::read_to_string(fixture("glab/auth_token.txt")).unwrap();
    let runner = Arc::new(FnGlabCliRunner::new(move |args| {
        let parts: Vec<&str> = args.iter().map(String::as_str).collect();
        match parts.as_slice() {
            ["auth", "status"] => Ok(GlabCliOutput {
                stdout: status.clone(),
                ..GlabCliOutput::default()
            }),
            ["auth", "token", "--hostname", host] => {
                assert!(host.starts_with("gitlab."));
                Ok(GlabCliOutput {
                    stdout: token.clone(),
                    ..GlabCliOutput::default()
                })
            }
            _ => panic!("unexpected glab argv: {args:?}"),
        }
    }));
    assert!(matches!(
        runner.run(&["auth".into(), "login".into()]),
        Err(GlabImportError::UnsafeCommand)
    ));
    let importer = GlabImporter::system()
        .with_config_path(fixture("glab/config.yml").with_extension("missing"))
        .with_runner(runner);
    let preview = importer.preview().unwrap();
    assert_eq!(preview.accounts.len(), 2);
    assert_eq!(preview.accounts[0].account_id, "gitlab/gitlab.com/alice");
    assert_eq!(
        preview.accounts[1].account_id,
        "gitlab/gitlab.corp.example/bob"
    );
    let redacted = GlabCliOutput {
        stdout: GLAB_CLI_TOKEN.to_owned(),
        ..GlabCliOutput::default()
    }
    .to_string();
    assert_eq!(redacted, "GlabCliOutput(<redacted>)");
    assert!(!redacted.contains(GLAB_CLI_TOKEN));
    let imported = importer
        .import_confirmed_async(&creds, preview.confirm())
        .await
        .unwrap();
    assert_eq!(imported.len(), 2);
    assert_eq!(
        creds
            .token("gitlab/gitlab.corp.example/bob")
            .unwrap()
            .unwrap()
            .expose(),
        GLAB_CLI_TOKEN
    );
}

/// #55: least-privilege defaults, explicit per-account/per-forge/rule overrides
/// and permission-gated API access against a mock server.
#[tokio::test]
async fn per_forge_account_scoping_and_permissions() {
    let server = MockServer::start().await;
    let creds = credentials();
    let accounts = AccountStore::new(Arc::clone(&creds));
    let alice = account(ForgeKind::GitHub, "github.com", "alice");
    let bob = account(ForgeKind::GitHub, "github.com", "bob");
    let gitlab = account(ForgeKind::GitLab, "gitlab.com", "carol");

    for (id, token) in [
        (&alice, "ghu_e2e_alice_example"),
        (&bob, "ghu_e2e_bob_example"),
        (&gitlab, "glpat-e2e-carol-example"),
    ] {
        accounts
            .add_account(
                id.clone(),
                hallmark_forge::credentials::SecretToken::new(token),
                AccountSource::Manual,
                false,
            )
            .await
            .unwrap();
    }

    let target = remote("https://github.com/acme/private-tool.git");
    for row in accounts.permission_rows() {
        assert_eq!(row.summary, "read-only review");
        assert_eq!(row.origin, PermissionOrigin::Default);
    }
    assert!(matches!(
        accounts.check_permission(&target, Permission::Comment),
        Err(AccountError::PermissionDenied { .. })
    ));

    // Explicit override on the account grants comment but not approve/push.
    accounts
        .set_account_permissions(&alice, PermissionLevel::Comment)
        .unwrap();
    assert!(
        accounts
            .check_permission(&target, Permission::Comment)
            .is_ok()
    );
    assert!(matches!(
        accounts.check_permission(&target, Permission::Approve),
        Err(AccountError::PermissionDenied { .. })
    ));

    // A remote-scoped rule overrides the default (least-privilege) account with
    // bob's token and an explicit approve grant.
    accounts
        .select_account_for_remote(&target.url, bob.clone(), Some(PermissionLevel::Approve))
        .unwrap();
    let (info, grants, origin) = accounts.permission_details_for_remote(&target).unwrap();
    assert_eq!(info.id, bob);
    assert_eq!(origin, PermissionOrigin::Rule);
    assert!(grants.allows(Permission::Approve));
    assert!(!grants.allows(Permission::Push));
    assert_eq!(
        accounts.permission_rows()[1].summary,
        "review + comment + approve"
    );

    // Per-forge override applies only to GitHub accounts; GitLab stays least-privilege.
    accounts.set_forge_permissions(ForgeKind::GitHub, PermissionLevel::Comment);
    assert_eq!(accounts.permission_rows()[2].summary, "read-only review");
    assert_eq!(
        accounts.forge_permission_rows()[1].summary,
        "read-only review"
    );

    // Least-privilege capable selection: with the GitHub forge override at
    // Comment, the default account (alice) is already sufficient; no account
    // grants Approve or Push for other repositories.
    let other = remote("https://github.com/other/project.git");
    let (chosen, grants) = accounts
        .account_for_remote_with_permission(&other, Permission::Comment)
        .unwrap();
    assert_eq!(chosen.id, alice);
    assert_eq!(
        PermissionLevel::from_grants(grants),
        PermissionLevel::Comment
    );
    assert_eq!(
        accounts.account_for_remote_with_permission(&other, Permission::Approve),
        None
    );

    // API requests carry the mapped account's token, and the permission gate
    // prevents an unapproved mutation from being attempted.
    assert!(matches!(
        accounts.check_permission(&target, Permission::Push),
        Err(AccountError::PermissionDenied { .. })
    ));
    Mock::given(method("GET"))
        .and(path("/repos/acme/private-tool/pulls"))
        .and(header("authorization", "Bearer ghu_e2e_bob_example"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"number": 9}])))
        .expect(1)
        .mount(&server)
        .await;
    let api_url = format!("{}/repos/acme/private-tool/pulls", server.uri());
    let (info, token) = accounts.token_for_remote(&target).await.unwrap().unwrap();
    assert_eq!(info.id, bob);
    let body: serde_json::Value = fast_client()
        .send(
            Request::get(&api_url)
                .bearer_token(token.expose())
                .cache_mode(CacheMode::Bypass)
                .scope(info.id.as_str()),
        )
        .await
        .unwrap()
        .body;
    assert_eq!(body[0]["number"], 9);
}

/// #56: one ranked list across four forges and multiple accounts, with badges,
/// capability-gated explanations, ETag incremental refresh, filtering/sorting,
/// keyboard triage and failure isolation.
#[tokio::test]
async fn unified_inbox_across_four_forges_and_multiple_accounts() {
    let github = MockServer::start().await;
    let gitlab = MockServer::start().await;
    let forgejo = MockServer::start().await;
    let gitea = MockServer::start().await;

    let creds = credentials();
    let alice_gh = account(ForgeKind::GitHub, "github.com", "alice");
    let bob_gh = account(ForgeKind::GitHub, "github.com", "bob");
    let bob_gl = account(ForgeKind::GitLab, "gitlab.com", "bob");
    let carol_fj = account(ForgeKind::Forgejo, "codeberg.org", "carol");
    let dave_gt = account(ForgeKind::Gitea, "gitea.com", "dave");

    for (id, token) in [
        (&alice_gh, "ghu_e2e_alice_example"),
        (&bob_gh, "ghu_e2e_bob_example"),
        (&bob_gl, "glpat-e2e-bob-example"),
        (&carol_fj, "tea-e2e-carol-example"),
        (&dave_gt, "tea-e2e-dave-example"),
    ] {
        creds
            .set_token(
                id.as_str(),
                hallmark_forge::credentials::SecretToken::new(token),
            )
            .unwrap();
    }

    let configs = vec![
        InboxAccountConfig::new(
            alice_gh.clone(),
            github.uri(),
            vec![remote("https://github.com/acme/widget.git")],
        ),
        InboxAccountConfig::new(
            bob_gh.clone(),
            github.uri(),
            vec![remote("https://github.com/acme/other.git")],
        ),
        InboxAccountConfig::new(
            bob_gl.clone(),
            gitlab.uri(),
            vec![remote("https://gitlab.com/team/app.git")],
        ),
        InboxAccountConfig::new(
            carol_fj.clone(),
            forgejo.uri(),
            vec![remote("https://codeberg.org/team/site.git")],
        ),
        InboxAccountConfig::new(
            dave_gt.clone(),
            gitea.uri(),
            vec![remote("https://gitea.com/team/tool.git")],
        ),
    ];
    let inbox = UnifiedInbox::from_configs(configs, Arc::clone(&creds), fast_client());

    // --- GitHub: two accounts, distinct tokens and PR lists -----------------
    mount_etag(
        &github,
        "/user",
        ("authorization", "Bearer ghu_e2e_alice_example"),
        json!({"login": "alice"}),
    )
    .await;
    mount_etag(
        &github,
        "/user",
        ("authorization", "Bearer ghu_e2e_bob_example"),
        json!({"login": "bob"}),
    )
    .await;
    mount_etag(
        &github,
        "/repos/acme/widget/pulls",
        ("authorization", "Bearer ghu_e2e_alice_example"),
        json!([{
            "number": 7,
            "title": "Review requested on GitHub",
            "state": "open",
            "user": {"login": "someone"},
            "requested_reviewers": [{"login": "alice"}],
            "assignees": [],
            "head": {"sha": "head7"},
            "updated_at": "2026-12-22T10:00:00Z"
        }]),
    )
    .await;
    mount_etag(
        &github,
        "/repos/acme/other/pulls",
        ("authorization", "Bearer ghu_e2e_bob_example"),
        json!([{
            "number": 8,
            "title": "Second GitHub account",
            "state": "open",
            "user": {"login": "someone"},
            "requested_reviewers": [{"login": "bob"}],
            "assignees": [],
            "head": {"sha": "head8"},
            "updated_at": "2026-12-22T11:00:00Z"
        }]),
    )
    .await;

    // --- GitLab: failing CI on bob's own MR + changes_requested reviewer ----
    // GitLab lacks `request_changes`, so `AuthoredChangesRequested` must be
    // skipped with a clear explanation while `AuthoredFailingCi` is kept.
    mount_etag(
        &gitlab,
        "/user",
        ("private-token", "glpat-e2e-bob-example"),
        json!({"username": "bob"}),
    )
    .await;
    mount_etag(
        &gitlab,
        "/projects/team%2Fapp/merge_requests",
        ("private-token", "glpat-e2e-bob-example"),
        json!([
            {
                "iid": 11,
                "title": "GitLab failing pipeline",
                "state": "opened",
                "author": {"username": "bob", "name": "Bob"},
                "reviewers": [{"username": "dave", "state": "changes_requested"}],
                "assignees": [],
                "sha": "glsha11",
                "head_pipeline": {"status": "failed"},
                "updated_at": "2026-12-22T12:00:00Z"
            },
            {
                "iid": 12,
                "title": "GitLab review requested",
                "state": "opened",
                "author": {"username": "someone", "name": "Someone"},
                "reviewers": [{"username": "bob"}],
                "assignees": [],
                "sha": "glsha12",
                "updated_at": "2026-12-22T09:00:00Z"
            }
        ]),
    )
    .await;

    // --- Forgejo (Codeberg): review requested -----------------------------
    mount_etag(
        &forgejo,
        "/user",
        ("authorization", "token tea-e2e-carol-example"),
        json!({"login": "carol"}),
    )
    .await;
    mount_etag(
        &forgejo,
        "/repos/team/site/pulls",
        ("authorization", "token tea-e2e-carol-example"),
        json!([{
            "number": 3,
            "title": "Forgejo review requested",
            "state": "open",
            "user": {"login": "someone"},
            "requested_reviewers": [{"login": "carol"}],
            "assignees": [],
            "head": {"sha": "fjsha3"},
            "updated_at": "2026-12-22T08:00:00Z"
        }]),
    )
    .await;

    // --- Gitea: authored PR with failing commit status ---------------------
    mount_etag(
        &gitea,
        "/user",
        ("authorization", "token tea-e2e-dave-example"),
        json!({"login": "dave"}),
    )
    .await;
    mount_etag(
        &gitea,
        "/repos/team/tool/pulls",
        ("authorization", "token tea-e2e-dave-example"),
        json!([{
            "number": 5,
            "title": "Gitea failing CI",
            "state": "open",
            "user": {"login": "dave"},
            "requested_reviewers": [],
            "assignees": [],
            "head": {"sha": "gtsha5"},
            "updated_at": "2026-12-22T07:00:00Z"
        }]),
    )
    .await;
    mount_etag(
        &gitea,
        "/repos/team/tool/statuses/gtsha5",
        ("authorization", "token tea-e2e-dave-example"),
        json!([{"state": "failure", "context": "ci/test"}]),
    )
    .await;

    let first = inbox.refresh(UnifiedInboxOptions::default()).await;
    assert!(
        first.failures.is_empty(),
        "unexpected failures: {:?}",
        first.failures
    );
    assert_eq!(
        first.items.len(),
        6,
        "items: {:?}",
        first
            .items
            .iter()
            .map(|i| (&i.account, &i.item.pr.title))
            .collect::<Vec<_>>()
    );
    assert!(first.fetched > 0);

    // Badges identify both forge and account on every row.
    assert!(
        first
            .find(&alice_gh, "acme/widget", 7)
            .is_some_and(|row| row.badge_label() == "github/alice@github.com")
    );
    assert!(
        first
            .find(&bob_gh, "acme/other", 8)
            .is_some_and(|row| row.badge_label() == "github/bob@github.com")
    );
    assert!(
        first
            .find(&bob_gl, "team/app", 11)
            .is_some_and(|row| row.badge_label() == "gitlab/bob@gitlab.com")
    );
    assert!(
        first
            .find(&carol_fj, "team/site", 3)
            .is_some_and(|row| row.badge_label() == "forgejo/carol@codeberg.org")
    );
    assert!(
        first
            .find(&dave_gt, "team/tool", 5)
            .is_some_and(|row| row.badge_label() == "gitea/dave@gitea.com")
    );

    // Capability gating: GitLab drops request-changes with an explanation.
    let gl_mr = first.find(&bob_gl, "team/app", 11).unwrap();
    assert_eq!(gl_mr.item.reasons, vec![InboxReason::AuthoredFailingCi]);
    assert!(first.skipped.iter().any(|entry| {
        entry.forge == ForgeKind::GitLab
            && entry.reason == InboxReason::AuthoredChangesRequested
            && entry.required_capability == ForgeCapability::RequestChanges
            && entry.explanation.contains("request_changes")
    }));
    assert_eq!(
        required_capability(InboxReason::AuthoredFailingCi),
        ForgeCapability::CiStatus
    );
    assert!(
        first
            .find(&dave_gt, "team/tool", 5)
            .is_some_and(|row| row.item.reasons == vec![InboxReason::AuthoredFailingCi])
    );

    // Second refresh revalidates via If-None-Match and reuses cached bodies.
    mount_not_modified(
        &github,
        "/user",
        ("authorization", "Bearer ghu_e2e_alice_example"),
    )
    .await;
    mount_not_modified(
        &github,
        "/user",
        ("authorization", "Bearer ghu_e2e_bob_example"),
    )
    .await;
    mount_not_modified(
        &github,
        "/repos/acme/widget/pulls",
        ("authorization", "Bearer ghu_e2e_alice_example"),
    )
    .await;
    mount_not_modified(
        &github,
        "/repos/acme/other/pulls",
        ("authorization", "Bearer ghu_e2e_bob_example"),
    )
    .await;
    mount_not_modified(&gitlab, "/user", ("private-token", "glpat-e2e-bob-example")).await;
    mount_not_modified(
        &gitlab,
        "/projects/team%2Fapp/merge_requests",
        ("private-token", "glpat-e2e-bob-example"),
    )
    .await;
    mount_not_modified(
        &forgejo,
        "/user",
        ("authorization", "token tea-e2e-carol-example"),
    )
    .await;
    mount_not_modified(
        &forgejo,
        "/repos/team/site/pulls",
        ("authorization", "token tea-e2e-carol-example"),
    )
    .await;
    mount_not_modified(
        &gitea,
        "/user",
        ("authorization", "token tea-e2e-dave-example"),
    )
    .await;
    mount_not_modified(
        &gitea,
        "/repos/team/tool/pulls",
        ("authorization", "token tea-e2e-dave-example"),
    )
    .await;
    mount_not_modified(
        &gitea,
        "/repos/team/tool/statuses/gtsha5",
        ("authorization", "token tea-e2e-dave-example"),
    )
    .await;

    let second = inbox.refresh(UnifiedInboxOptions::default()).await;
    assert!(
        second.incremental,
        "not_modified={}, fetched={}",
        second.not_modified, second.fetched
    );
    assert_eq!(second.fetched, 0);
    assert_eq!(second.items.len(), first.items.len());
    assert_eq!(
        second
            .items
            .iter()
            .map(|r| (&r.account, &r.item.pr.title))
            .collect::<Vec<_>>(),
        first
            .items
            .iter()
            .map(|r| (&r.account, &r.item.pr.title))
            .collect::<Vec<_>>()
    );

    // Cross-forge filtering and triage sorting/navigation.
    let filtered = inbox
        .refresh(UnifiedInboxOptions {
            filter: InboxFilter {
                reasons: vec![InboxReason::ReviewRequested],
                ..InboxFilter::default()
            },
            sort: InboxSort::Updated,
            limit: None,
            force_refresh: false,
        })
        .await;
    assert_eq!(filtered.items.len(), 4);
    assert!(
        filtered
            .items
            .iter()
            .all(|row| row.item.reasons.contains(&InboxReason::ReviewRequested))
    );
    let mut triage = UnifiedInboxTriage::new(InboxSort::Priority, InboxFilter::default());
    let visible = triage.apply_snapshot(second.clone());
    assert_eq!(visible.len(), 6);
    assert_eq!(triage.handle_key(TriageKey::Down), None);
    assert_eq!(triage.selected_index(), Some(1));
    let opened = triage.handle_key(TriageKey::Open);
    assert!(matches!(opened, Some(UnifiedTriageIntent::Open(_))));
    triage.set_sort(InboxSort::Repo);
    assert_eq!(triage.sort, InboxSort::Repo);

    // Failure of one forge never hides rows from the other three.
    gitlab.reset().await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&gitlab)
        .await;
    Mock::given(method("GET"))
        .and(path("/projects/team%2Fapp/merge_requests"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&gitlab)
        .await;
    let partial = inbox.refresh(UnifiedInboxOptions::default()).await;
    assert_eq!(partial.failures.len(), 1);
    assert_eq!(partial.failures[0].forge, ForgeKind::GitLab);
    assert_eq!(partial.failures[0].account, bob_gl);
    assert!(
        !partial
            .items
            .iter()
            .any(|row| row.forge == ForgeKind::GitLab)
    );
    assert!(
        partial
            .items
            .iter()
            .any(|row| row.forge == ForgeKind::GitHub)
    );
    assert!(
        partial
            .items
            .iter()
            .any(|row| row.forge == ForgeKind::Forgejo)
    );
    assert!(
        partial
            .items
            .iter()
            .any(|row| row.forge == ForgeKind::Gitea)
    );
    let snapshot_json = serde_json::to_string(&partial).unwrap();
    for token in [
        "ghu_e2e_alice_example",
        "ghu_e2e_bob_example",
        "glpat-e2e-bob-example",
        "tea-e2e-carol-example",
        "tea-e2e-dave-example",
    ] {
        assert!(!snapshot_json.contains(token), "token leaked in snapshot");
    }
    assert_eq!(partial.items[0].item.pr.state, ReviewState::Open);
}

/// Mount a 200 JSON response with an `ETag` validator for one path + auth header.
async fn mount_etag(
    server: &MockServer,
    url_path: &str,
    auth: (&str, &str),
    body: serde_json::Value,
) {
    Mock::given(method("GET"))
        .and(path(url_path))
        .and(header(auth.0, auth.1))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(body)
                .insert_header("etag", "\"v1\""),
        )
        .mount(server)
        .await;
}

/// Mount a 304 Not Modified response for a previously cached path + auth header.
async fn mount_not_modified(server: &MockServer, url_path: &str, auth: (&str, &str)) {
    Mock::given(method("GET"))
        .and(path(url_path))
        .and(header(auth.0, auth.1))
        .and(header_exists("if-none-match"))
        .respond_with(ResponseTemplate::new(304))
        .with_priority(1)
        .mount(server)
        .await;
}
