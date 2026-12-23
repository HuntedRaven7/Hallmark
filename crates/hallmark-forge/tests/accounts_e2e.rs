//! End-to-end tests for #39 and #41 against a mock GitHub server.
//!
//! Exercises device-flow sign-in, `gh` import, multiple accounts per forge,
//! add/remove/switch, remote-URL-to-account mapping and token-scoped API calls
//! without touching the real keyring, `gh` state or the network.

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use hallmark_core::{ForgeKind, Remote};
use hallmark_forge::accounts::{
    AccountId, AccountMappingRule, AccountSource, AccountStore, RemoteIdentity,
};
use hallmark_forge::auth::{DeviceFlowConfig, GhImporter, GitHubDeviceFlow, ScopeRequest};
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver,
};
use hallmark_forge::http::{CacheMode, ForgeHttpClient, HttpConfig, Request, RetryPolicy};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ALICE_TOKEN: &str = "ghu_e2e_alice_example";
const BOB_TOKEN: &str = "ghu_e2e_bob_example";
const CAROL_TOKEN: &str = "ghu_e2e_carol_example";
const DAVE_TOKEN: &str = "gho_e2e_dave_example";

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

fn flow_for(server: &MockServer) -> GitHubDeviceFlow {
    let base = server.uri();
    GitHubDeviceFlow::new(
        DeviceFlowConfig {
            client_id: "Iv1.public_client_e2e".to_owned(),
            host: "github.com".to_owned(),
            device_code_url: format!("{base}/login/device/code"),
            token_url: format!("{base}/login/oauth/access_token"),
            api_base_url: base.clone(),
            scopes: ScopeRequest::default(),
            poll_timeout: Duration::from_secs(5),
            max_slow_downs: 2,
        },
        fast_client(),
    )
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

/// Mount device-flow + `/user` mocks that issue a distinct token per login.
async fn mount_sign_in(server: &MockServer, login: &str, token: &str) {
    Mock::given(method("POST"))
        .and(path("/login/device/code"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": format!("dc_e2e_{login}"),
            "user_code": "ABCD-EFGH",
            "verification_uri": "https://github.com/login/device",
            "expires_in": 900,
            "interval": 0
        })))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/login/oauth/access_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": token,
            "token_type": "bearer",
            "scope": "read:user,repo"
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .and(header("authorization", &format!("Bearer {token}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "login": login,
            "id": 1
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn end_to_end_sign_in_import_switch_and_repo_account_mapping() {
    let server = MockServer::start().await;
    let creds = credentials();
    let accounts = AccountStore::new(Arc::clone(&creds));
    let cancel = AtomicBool::new(false);
    let flow = flow_for(&server);

    // 1. Sign in three accounts by device flow against the mock server.
    for (login, token) in [
        ("alice", ALICE_TOKEN),
        ("bob", BOB_TOKEN),
        ("carol", CAROL_TOKEN),
    ] {
        mount_sign_in(&server, login, token).await;
        let signed_in = flow
            .sign_in(
                |prompt| {
                    assert_eq!(prompt.scopes.as_space_delimited(), "read:user repo");
                    assert_eq!(prompt.consent_items.len(), 2);
                },
                &creds,
                &cancel,
            )
            .await
            .unwrap();
        accounts
            .add_account(
                signed_in.account_id,
                signed_in.token,
                AccountSource::DeviceFlow,
                false,
            )
            .await
            .unwrap();
        server.reset().await;
    }

    // 2. Optional read-only gh config import adds a fourth account (dave) without
    // clobbering the device-flow accounts.
    let gh_config = std::env::temp_dir().join(format!(
        "hallmark-accounts-e2e-hosts-{}.yml",
        std::process::id()
    ));
    std::fs::write(
        &gh_config,
        format!(
            "github.com:\n    oauth_token: {DAVE_TOKEN}\n    user: dave\n    scopes:\n        - repo\n"
        ),
    )
    .unwrap();
    let importer = GhImporter::system().with_config_path(&gh_config);
    let imported = accounts.import_gh(&importer).await.unwrap();
    assert_eq!(imported.len(), 4);
    let dave = AccountId::new(ForgeKind::GitHub, "github.com", Some("dave"));
    assert!(imported.iter().any(|info| info.id == dave));
    let _ = std::fs::remove_file(&gh_config);

    // UI-serializable list contains no tokens.
    let ui_json = serde_json::to_string(&accounts.list()).unwrap();
    assert!(ui_json.contains("github/github.com/alice"));
    for token in [ALICE_TOKEN, BOB_TOKEN, CAROL_TOKEN, DAVE_TOKEN] {
        assert!(!ui_json.contains(token), "token leaked in account list");
    }

    // 3. Configure explicit per-repo, org and host rules.
    let secret_repo = remote("https://github.com/acme/secret-tool.git");
    let other_acme_repo = remote("git@github.com:acme/other-tool.git");
    let random_repo = remote("https://github.com/someone/else.git");
    let bob = AccountId::new(ForgeKind::GitHub, "github.com", Some("bob"));
    let carol = AccountId::new(ForgeKind::GitHub, "github.com", Some("carol"));
    let alice = AccountId::new(ForgeKind::GitHub, "github.com", Some("alice"));

    accounts
        .select_account_for_repo(
            &RemoteIdentity::parse(&secret_repo.url).unwrap(),
            bob.clone(),
        )
        .unwrap();
    accounts
        .select_account_for_org("github.com", "acme", carol.clone())
        .unwrap();
    accounts
        .select_account_for_host("github.com", alice.clone())
        .unwrap();

    assert_eq!(accounts.account_for_remote(&secret_repo).unwrap().id, bob);
    assert_eq!(
        accounts.account_for_remote(&other_acme_repo).unwrap().id,
        carol
    );
    assert_eq!(accounts.account_for_remote(&random_repo).unwrap().id, alice);

    // 4. Verify that API requests use the mapped account's bearer token.
    for (repo_url, expected_token) in [
        (&secret_repo.url, BOB_TOKEN),
        (&other_acme_repo.url, CAROL_TOKEN),
        (&random_repo.url, ALICE_TOKEN),
    ] {
        let identity = RemoteIdentity::parse(repo_url).unwrap();
        let api_url = format!(
            "{}/repos/{}/{}/pulls",
            server.uri(),
            identity.owner,
            identity.name
        );
        Mock::given(method("GET"))
            .and(path(format!(
                "/repos/{}/{}/pulls",
                identity.owner, identity.name
            )))
            .and(header("authorization", &format!("Bearer {expected_token}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"number": 7}])))
            .expect(1)
            .mount(&server)
            .await;
        let (info, token) = accounts
            .token_for_remote(&remote(repo_url))
            .await
            .unwrap()
            .expect("mapped account and token");
        assert_eq!(token.expose(), expected_token);
        let client = fast_client();
        let response: serde_json::Value = client
            .send(
                Request::get(api_url)
                    .bearer_token(token.expose())
                    .cache_mode(CacheMode::Bypass)
                    .scope(info.id.as_str()),
            )
            .await
            .unwrap()
            .body;
        assert_eq!(response[0]["number"], 7);
        server.reset().await;
    }

    // 5. Switch active/default accounts and remove an account with mappings.
    // Removing the explicit host rule lets the host default take effect.
    assert!(accounts.remove_mapping(&AccountMappingRule::Host {
        host: "github.com".to_owned(),
        account: alice.clone(),
        permissions: None,
    }));
    accounts.set_active(Some(carol.clone())).unwrap();
    assert_eq!(accounts.active_account().unwrap().id, carol);
    accounts.set_default(&carol).unwrap();
    assert_eq!(accounts.account_for_remote(&random_repo).unwrap().id, carol);

    assert!(accounts.remove_account(&bob).await.unwrap());
    assert_eq!(creds.token(bob.as_str()).unwrap(), None);
    // The repo rule was removed with bob, so the org rule now applies.
    assert_eq!(accounts.account_for_remote(&secret_repo).unwrap().id, carol);
    assert!(
        !accounts
            .mappings()
            .iter()
            .any(|rule| rule.account() == &bob)
    );

    accounts.sign_out().await.unwrap();
    assert!(accounts.list().is_empty());
    assert!(accounts.mappings().is_empty());
    assert_eq!(accounts.account_for_remote(&secret_repo), None);
}
