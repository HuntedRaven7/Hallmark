//! Contract tests for GitHub device-flow sign-in and read-only `gh` import.
//!
//! Recorded, sanitized fixtures under `tests/fixtures/auth/` are replayed through
//! `wiremock`. These assert the wire format (no client secret, minimal scopes,
//! RFC 8628 polling errors, correct auth header on `/user`) and secret hygiene.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hallmark_forge::accounts::{AccountId, AccountSource, AccountStore};
use hallmark_forge::auth::{
    DeviceFlowConfig, DeviceFlowError, DeviceFlowSession, DevicePollOutcome, GhCliOutput,
    GhCliRunner, GhImporter, GhTokenSource, GitHubDeviceFlow, ScopeRequest,
};
use hallmark_forge::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver,
};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig, RetryPolicy};
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CLIENT_ID: &str = "Iv1.public_client_id_only";
const DEVICE_TOKEN: &str = "ghu_example_token_alice";
const GH_CONFIG_TOKEN: &str = "gho_fixture_alice";

fn fixture(name: &str) -> String {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/auth")
        .join(name);
    fs::read_to_string(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()))
}

fn fixture_json(name: &str) -> serde_json::Value {
    serde_json::from_str(&fixture(name)).expect("valid JSON fixture")
}

fn fast_client() -> ForgeHttpClient {
    ForgeHttpClient::new(HttpConfig {
        retry: RetryPolicy {
            max_retries: 0,
            ..RetryPolicy::default()
        },
        timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(2),
        ..HttpConfig::default()
    })
    .unwrap()
}

fn flow_for(server: &MockServer) -> GitHubDeviceFlow {
    let base = server.uri();
    let config = DeviceFlowConfig {
        client_id: CLIENT_ID.to_owned(),
        host: "github.com".to_owned(),
        device_code_url: format!("{base}/login/device/code"),
        token_url: format!("{base}/login/oauth/access_token"),
        api_base_url: base,
        scopes: ScopeRequest::default(),
        poll_timeout: Duration::from_secs(5),
        max_slow_downs: 2,
    };
    GitHubDeviceFlow::new(config, fast_client()).unwrap()
}

#[tokio::test]
async fn device_flow_requests_only_public_client_id_and_minimal_scopes() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/login/device/code"))
        .and(header("content-type", "application/x-www-form-urlencoded"))
        .and(body_string_contains("client_id=Iv1.public_client_id_only"))
        .and(body_string_contains("scope=read%3Auser+repo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("device_code.json")))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/login/oauth/access_token"))
        .and(body_string_contains(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("token_success.json")))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .and(header("authorization", &format!("Bearer {DEVICE_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("user_alice.json")))
        .expect(1)
        .mount(&server)
        .await;

    let mut seen_prompt = false;
    let signed_in = flow_for(&server)
        .authorize(
            |prompt| {
                seen_prompt = true;
                assert_eq!(prompt.user_code, "WDJB-MJHT");
                assert_eq!(prompt.verification_uri, "https://github.com/login/device");
                assert_eq!(prompt.scopes.as_space_delimited(), "read:user repo");
                assert_eq!(prompt.consent_items.len(), 2);
                assert!(prompt.consent_items[0].description.contains("username"));
                assert!(!format!("{prompt:?}").contains("dc_example_device_code"));
                let serialized = serde_json::to_string(prompt).unwrap();
                assert!(serialized.contains("read:user"));
                assert!(!serialized.contains("dc_example_device_code"));
            },
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
    assert!(seen_prompt, "UI prompt must be shown before polling");
    assert_eq!(signed_in.account_id.as_str(), "github/github.com/alice");
    assert_eq!(signed_in.login, "alice");
    assert_eq!(signed_in.token.expose(), DEVICE_TOKEN);
    assert_eq!(signed_in.granted_scopes.as_deref(), Some("read:user,repo"));
    assert!(!format!("{signed_in:?}").contains(DEVICE_TOKEN));

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        let body = String::from_utf8_lossy(&request.body);
        assert!(
            !body.contains("client_secret"),
            "client secret must never be sent"
        );
        assert!(!body.to_ascii_lowercase().contains("secret"));
        for (name, value) in &request.headers {
            assert!(!name.as_str().to_ascii_lowercase().contains("secret"));
            assert!(!value.to_str().unwrap_or_default().contains("client_secret"));
        }
    }
}

#[tokio::test]
async fn device_flow_polling_honours_pending_slow_down_and_interval() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/login/device/code"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("device_code.json")))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/login/oauth/access_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("token_pending.json")))
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/login/oauth/access_token"))
        .respond_with(
            ResponseTemplate::new(400).set_body_json(fixture_json("token_slow_down.json")),
        )
        .up_to_n_times(1)
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/login/oauth/access_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("token_success.json")))
        .with_priority(3)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("user_alice.json")))
        .expect(1)
        .mount(&server)
        .await;

    let flow = flow_for(&server);
    let mut session: DeviceFlowSession = flow.begin().await.unwrap();
    assert_eq!(session.prompt().interval, Duration::ZERO);
    assert!(matches!(
        session.poll().await.unwrap(),
        DevicePollOutcome::Pending
    ));
    match session.poll().await.unwrap() {
        DevicePollOutcome::SlowDown { interval } => {
            assert_eq!(interval, Duration::from_secs(5));
        }
        other => panic!("expected SlowDown, got {other:?}"),
    }
    match session.poll().await.unwrap() {
        DevicePollOutcome::Authorized { token, .. } => {
            assert_eq!(token.expose(), DEVICE_TOKEN);
        }
        other => panic!("expected Authorized, got {other:?}"),
    }
    assert!(!format!("{session:?}").contains("dc_example_device_code"));
    assert!(!format!("{session:?}").contains(DEVICE_TOKEN));
}

#[tokio::test]
async fn device_flow_maps_denial_expiry_and_disabled_app() {
    for (fixture_name, status, expected) in [
        ("token_denied.json", 200, "denied"),
        ("token_expired.json", 400, "expired"),
        ("token_pending.json", 400, "pending"),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/login/device/code"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(fixture_json("device_code.json")),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/login/oauth/access_token"))
            .respond_with(ResponseTemplate::new(status).set_body_json(fixture_json(fixture_name)))
            .expect(1)
            .mount(&server)
            .await;
        let flow = flow_for(&server);
        let mut session = flow.begin().await.unwrap();
        let outcome = session.poll().await.unwrap();
        match expected {
            "denied" => assert!(matches!(outcome, DevicePollOutcome::Denied)),
            "expired" => assert!(matches!(outcome, DevicePollOutcome::Expired)),
            "pending" => assert!(matches!(outcome, DevicePollOutcome::Pending)),
            _ => unreachable!(),
        }
    }

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/login/device/code"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "error": "device_flow_disabled"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let error = flow_for(&server).begin().await.unwrap_err();
    assert!(matches!(error, DeviceFlowError::DeviceFlowDisabled));
    assert!(error.to_string().contains("enable device flow"));
}

#[tokio::test]
async fn device_flow_sign_in_stores_token_in_forge_credentials() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/login/device/code"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("device_code.json")))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/login/oauth/access_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("token_success.json")))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("user_alice.json")))
        .mount(&server)
        .await;

    let creds = ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    );
    let signed_in = flow_for(&server)
        .sign_in(|_| {}, &creds, &AtomicBool::new(false))
        .await
        .unwrap();
    assert_eq!(
        creds
            .token(signed_in.account_id.as_str())
            .unwrap()
            .unwrap()
            .expose(),
        DEVICE_TOKEN
    );
    assert_eq!(creds.store().accounts(), vec!["github/github.com/alice"]);
}

#[tokio::test]
async fn gh_config_import_contract_is_read_only_and_secret_free() {
    let config = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth/gh_hosts.yml");
    let importer = GhImporter::system().with_config_path(config);
    let preview = importer.preview().unwrap();
    assert_eq!(preview.accounts.len(), 2);
    let json = serde_json::to_string(&preview).unwrap();
    assert!(json.contains("github/github.com/alice"));
    assert!(json.contains("github/enterprise.example.com/bob"));
    assert!(!json.contains(GH_CONFIG_TOKEN));
    assert!(!json.contains("gho_fixture_bob"));

    let creds = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let accounts = AccountStore::new(Arc::clone(&creds));
    let imported = accounts.import_gh(&importer).await.unwrap();
    assert_eq!(imported.len(), 2);
    assert_eq!(
        creds
            .token("github/github.com/alice")
            .unwrap()
            .unwrap()
            .expose(),
        GH_CONFIG_TOKEN
    );
    assert_eq!(
        creds
            .token("github/enterprise.example.com/bob")
            .unwrap()
            .unwrap()
            .expose(),
        "gho_fixture_bob"
    );
    assert!(imported.iter().any(|a| a.source == AccountSource::GhConfig));
    assert!(!format!("{imported:?}").contains(GH_CONFIG_TOKEN));
}

#[tokio::test]
async fn gh_cli_import_contract_uses_only_read_only_commands() {
    let calls = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let sink = Arc::clone(&calls);
    let runner = Arc::new(hallmark_forge::auth::FnGhCliRunner::new(
        move |args: &[String]| {
            sink.lock().unwrap().push(args.to_vec());
            Ok(GhCliOutput {
                stdout: match args {
                    [a, b] if a == "auth" && b == "status" => fixture("gh_auth_status.txt"),
                    [a, b, flag, host] if a == "auth" && b == "token" && flag == "--hostname" => {
                        match host.as_str() {
                            "github.com" => fixture("gh_auth_token.txt"),
                            "enterprise.example.com" => "gho_fixture_cli_token_bob\n".to_owned(),
                            _ => panic!("unexpected host {host}"),
                        }
                    }
                    other => panic!("unexpected gh invocation: {other:?}"),
                },
                ..GhCliOutput::default()
            })
        },
    ));
    // Ensure the allowlist rejects mutating commands through the same runner.
    assert!(matches!(
        runner.run(&["auth".into(), "login".into()]),
        Err(hallmark_forge::auth::GhImportError::UnsafeCommand)
    ));

    let importer = GhImporter::system()
        .with_config_path(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth/does_not_exist.yml"),
        )
        .with_runner(runner as Arc<dyn GhCliRunner>);
    let preview = importer.preview().unwrap();
    assert_eq!(preview.accounts.len(), 2);
    assert_eq!(preview.accounts[0].source, GhTokenSource::Cli);
    assert_eq!(preview.accounts[0].login.as_deref(), Some("alice"));
    assert_eq!(
        preview.accounts[0].scopes,
        vec!["gist", "read:org", "repo", "workflow"]
    );

    let creds = ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    );
    let imported = importer.import_async(&creds).await.unwrap();
    assert_eq!(imported.len(), 2);
    assert_eq!(
        creds
            .token("github/github.com/alice")
            .unwrap()
            .unwrap()
            .expose(),
        "gho_fixture_cli_token_alice"
    );
    assert_eq!(
        creds
            .token("github/enterprise.example.com/bob")
            .unwrap()
            .unwrap()
            .expose(),
        "gho_fixture_cli_token_bob"
    );
    let calls = calls.lock().unwrap();
    // `preview` and `import_async` each discover once: 2 × (one auth status + two auth token).
    assert_eq!(calls.len(), 6);
    assert_eq!(calls[0], vec!["auth", "status"]);
    assert_eq!(calls[3], vec!["auth", "status"]);
    assert!(calls.iter().all(|args| args[0] == "auth"));
    assert!(!format!("{preview:?}").contains("gho_fixture_cli_token_alice"));
    assert_eq!(
        AccountId::parse(&imported[0].account_id).unwrap().login(),
        Some("alice")
    );
}
