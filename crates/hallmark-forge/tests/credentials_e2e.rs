//! End-to-end credential tests run on Linux, macOS and Windows in the CI matrix.
//!
//! The first test exercises the real OS keyring (`Credentials::system`) where one is
//! available and verifies the graceful in-memory fallback plus warning where no
//! keyring is reachable (for example a headless Linux runner without Secret Service).
//! All tests assert that tokens never appear in `Debug` output or warning messages.

#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use hallmark_forge::credentials::{
    AsyncCredentialStore, CredentialBackend, CredentialError, CredentialObserver, CredentialStore,
    CredentialWarning, ForgeCredentials, MemoryCredentialStore, OsCredentialStore,
    RevocationEndpoint, RevocationOutcome, RevocationTokenLocation, SecretToken,
};
use hallmark_forge::http::{ForgeHttpClient, HttpConfig};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const E2E_TOKEN: &str = "ghp_e2e_example_never_a_real_token";

#[derive(Debug, Default)]
struct WarningCollector {
    warnings: Mutex<Vec<CredentialWarning>>,
}

impl CredentialObserver for WarningCollector {
    fn on_warning(&self, warning: &CredentialWarning) {
        self.warnings.lock().unwrap().push(warning.clone());
    }
}

fn unique_service() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("dev.hallmark.forge.e2e.{}.{nanos}", std::process::id())
}

#[test]
fn platform_keyring_roundtrip_or_graceful_fallback() {
    let warnings = Arc::new(WarningCollector::default());
    let service = unique_service();
    let store: Arc<OsCredentialStore> = OsCredentialStore::with_service(&service, warnings.clone());
    let account = "github.com:e2e-user";

    let backend = store.backend();
    match backend {
        CredentialBackend::SystemKeyring => {
            // Real Keychain / Secret Service / Credential Manager path.
            assert!(store.is_persistent());
            assert_eq!(store.get_token(account).unwrap(), None);
            store
                .set_token(account, &SecretToken::new(E2E_TOKEN))
                .unwrap();
            assert_eq!(
                store
                    .get_token(account)
                    .unwrap()
                    .expect("token persisted by OS keyring")
                    .expose(),
                E2E_TOKEN
            );
            assert_eq!(store.accounts(), vec![account]);

            // A fresh handle on the same service sees the persisted account index.
            let reopened = OsCredentialStore::with_service(&service, warnings.clone());
            assert_eq!(reopened.backend(), CredentialBackend::SystemKeyring);
            assert_eq!(
                reopened
                    .get_token(account)
                    .unwrap()
                    .expect("token survived reopen")
                    .expose(),
                E2E_TOKEN
            );
            assert_eq!(reopened.clear().unwrap(), 1);
            assert_eq!(store.get_token(account).unwrap(), None);
            assert!(store.accounts().is_empty());
        }
        CredentialBackend::MemoryFallback => {
            // No keyring available: warning was emitted and the session still works.
            assert!(!store.is_persistent());
            let collected = warnings.warnings.lock().unwrap();
            assert!(
                collected.iter().any(|w| matches!(
                    w,
                    CredentialWarning::NoSystemKeyring { .. }
                        | CredentialWarning::HeadlessMemoryStore
                )),
                "expected a warning when falling back: {collected:?}"
            );
            drop(collected);
            store
                .set_token(account, &SecretToken::new(E2E_TOKEN))
                .unwrap();
            assert_eq!(
                store.get_token(account).unwrap().unwrap().expose(),
                E2E_TOKEN
            );
            assert_eq!(store.clear().unwrap(), 1);
            assert_eq!(store.get_token(account).unwrap(), None);
        }
        CredentialBackend::InMemory => unreachable!("system store cannot be InMemory"),
    }

    let debug = format!("{store:?}");
    assert!(!debug.contains(E2E_TOKEN), "token leaked in store Debug");
    let warnings_debug = format!("{:?}", warnings.warnings.lock().unwrap());
    assert!(
        !warnings_debug.contains(E2E_TOKEN),
        "token leaked in warning"
    );
}

#[tokio::test]
async fn off_thread_platform_credential_store_roundtrip() {
    let warnings = Arc::new(WarningCollector::default());
    let store: Arc<dyn CredentialStore> =
        OsCredentialStore::with_service(unique_service(), warnings.clone());
    let async_store = AsyncCredentialStore::new(store);
    let account = "codeberg.org:e2e-user".to_owned();

    assert_eq!(async_store.get_token(account.clone()).await.unwrap(), None);
    async_store
        .set_token(account.clone(), SecretToken::new(E2E_TOKEN))
        .await
        .unwrap();
    let found = async_store
        .get_token(account.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.expose(), E2E_TOKEN);
    assert!(!format!("{found:?}").contains(E2E_TOKEN));
    assert!(!format!("{async_store:?}").contains(E2E_TOKEN));

    assert_eq!(async_store.clear().await.unwrap(), 1);
    assert_eq!(async_store.get_token(account).await.unwrap(), None);
}

#[tokio::test]
async fn token_revocation_clears_storage_on_success_and_failure() {
    let server = MockServer::start().await;
    let warnings = Arc::new(WarningCollector::default());
    let creds = ForgeCredentials::new(Arc::new(MemoryCredentialStore::new()), warnings.clone());
    let account = "gitlab.com:e2e-user";
    creds
        .set_token(account, SecretToken::new(E2E_TOKEN))
        .unwrap();

    // Successful revocation with token in the Authorization header.
    Mock::given(method("DELETE"))
        .and(path("/oauth/revoke"))
        .and(header("authorization", &format!("Bearer {E2E_TOKEN}")))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let client = ForgeHttpClient::new(HttpConfig {
        retry: hallmark_forge::http::RetryPolicy {
            max_retries: 0,
            ..Default::default()
        },
        ..HttpConfig::default()
    })
    .unwrap();
    let endpoint = RevocationEndpoint {
        url: format!("{}/oauth/revoke", server.uri()),
        method: reqwest::Method::DELETE,
        token_in: RevocationTokenLocation::AuthorizationHeader,
    };
    let outcome = creds
        .revoke_token(account, &client, &endpoint)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        RevocationOutcome {
            local_cleared: true,
            remote_revoked: true
        }
    );
    assert_eq!(creds.token(account).unwrap(), None);

    // Failed revocation still clears local storage and emits a warning.
    creds
        .set_token(account, SecretToken::new(E2E_TOKEN))
        .unwrap();
    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/oauth/revoke"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({"error": "down"})))
        .expect(1)
        .mount(&server)
        .await;
    let failing_endpoint = RevocationEndpoint {
        url: format!("{}/oauth/revoke", server.uri()),
        method: reqwest::Method::POST,
        token_in: RevocationTokenLocation::JsonBody("token"),
    };
    let outcome = creds
        .revoke_token(account, &client, &failing_endpoint)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        RevocationOutcome {
            local_cleared: true,
            remote_revoked: false
        }
    );
    assert_eq!(creds.token(account).unwrap(), None);
    assert!(
        warnings
            .warnings
            .lock()
            .unwrap()
            .iter()
            .any(|w| matches!(w, CredentialWarning::RevocationFailed { .. }))
    );
    let warnings_debug = format!("{:?}", warnings.warnings.lock().unwrap());
    assert!(
        !warnings_debug.contains(E2E_TOKEN),
        "token leaked in warning"
    );
}

#[test]
fn credential_errors_never_embed_tokens() {
    let store = MemoryCredentialStore::new();
    let result = store.set_token("", &SecretToken::new(E2E_TOKEN));
    assert!(matches!(result, Err(CredentialError::Invalid(_))));
    assert!(!format!("{result:?}").contains(E2E_TOKEN));
}
