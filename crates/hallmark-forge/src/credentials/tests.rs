//! Unit tests for the credential store (no real OS keyring is touched).

use std::sync::Arc;

use rune::credentials::Credentials;

use super::secret::SecretToken;
use super::store::{
    AsyncCredentialStore, CredentialBackend, CredentialError, CredentialStore, CredentialWarning,
    FnCredentialObserver, MemoryCredentialStore, NoopCredentialObserver, OsCredentialStore,
};

const TOKEN: &str = "ghp_unit_test_example_not_real";

#[test]
fn secret_token_never_prints_its_value() {
    let token = SecretToken::new(TOKEN);
    assert_eq!(token.expose(), TOKEN);
    let debug = format!("{token:?}");
    assert!(!debug.contains(TOKEN));
    assert!(debug.contains("<redacted>"));
}

#[test]
fn memory_store_round_trip_and_clear() {
    let store = MemoryCredentialStore::new();
    assert_eq!(store.backend(), CredentialBackend::InMemory);
    assert!(!store.is_persistent());
    assert_eq!(store.service(), super::store::DEFAULT_SERVICE);

    assert_eq!(store.get_token("github.com:alice").unwrap(), None);
    store
        .set_token("github.com:alice", &SecretToken::new(TOKEN))
        .unwrap();
    assert_eq!(
        store
            .get_token("github.com:alice")
            .unwrap()
            .unwrap()
            .expose(),
        TOKEN
    );
    assert_eq!(store.accounts(), vec!["github.com:alice"]);
    assert!(!format!("{store:?}").contains(TOKEN));

    assert!(store.delete_token("github.com:alice").unwrap());
    assert!(!store.delete_token("github.com:alice").unwrap());
    assert_eq!(store.get_token("github.com:alice").unwrap(), None);

    store
        .set_token("github.com:alice", &SecretToken::new(TOKEN))
        .unwrap();
    store
        .set_token("gitlab.com:alice", &SecretToken::new("other-example"))
        .unwrap();
    assert_eq!(store.clear().unwrap(), 2);
    assert!(store.accounts().is_empty());
}

#[test]
fn credential_validation_and_warning_messages() {
    let store = MemoryCredentialStore::new();
    assert!(matches!(
        store.set_token("", &SecretToken::new(TOKEN)),
        Err(CredentialError::Invalid(_))
    ));
    assert!(matches!(
        store.set_token("bad\0account", &SecretToken::new(TOKEN)),
        Err(CredentialError::Invalid(_))
    ));
    assert!(matches!(
        store.set_token("github.com:alice", &SecretToken::new("")),
        Err(CredentialError::Invalid(_))
    ));

    let warning = CredentialWarning::NoSystemKeyring {
        detail: "D-Bus unavailable".to_owned(),
    };
    let message = warning.to_string();
    assert!(message.contains("no OS keyring available"));
    assert!(!message.contains(TOKEN));
}

#[test]
fn os_store_over_rune_memory_backend_persists_account_index_and_clears_all() {
    let rune = Credentials::memory();
    let warnings = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&warnings);
    let observer = Arc::new(FnCredentialObserver::new(move |w: &CredentialWarning| {
        sink.lock().unwrap().push(w.clone());
    }));

    let store = OsCredentialStore::from_credentials(
        rune.clone(),
        CredentialBackend::MemoryFallback,
        "dev.hallmark.forge.test",
        observer,
    );
    assert!(!store.is_persistent());
    assert!(!format!("{store:?}").contains(TOKEN));

    store
        .set_token("github.com:alice", &SecretToken::new(TOKEN))
        .unwrap();
    store
        .set_token("codeberg.org:bob", &SecretToken::new("other-example"))
        .unwrap();
    assert_eq!(
        store
            .get_token("github.com:alice")
            .unwrap()
            .unwrap()
            .expose(),
        TOKEN
    );

    // A second handle sharing the same Rune store sees the non-secret account index.
    let reopened = OsCredentialStore::from_credentials(
        rune,
        CredentialBackend::MemoryFallback,
        "dev.hallmark.forge.test",
        Arc::new(NoopCredentialObserver),
    );
    assert_eq!(
        reopened.accounts(),
        vec!["codeberg.org:bob", "github.com:alice"]
    );
    assert_eq!(
        reopened
            .get_token("github.com:alice")
            .unwrap()
            .unwrap()
            .expose(),
        TOKEN
    );

    // Sign-out clears every token and the index.
    assert_eq!(reopened.clear().unwrap(), 2);
    assert_eq!(store.get_token("github.com:alice").unwrap(), None);
    assert_eq!(store.get_token("codeberg.org:bob").unwrap(), None);
    assert!(store.accounts().is_empty());
    assert!(warnings.lock().unwrap().is_empty());
}

#[test]
fn async_store_runs_blocking_keyring_calls_off_the_ui_thread() {
    let blocking: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::new());
    let store = AsyncCredentialStore::new(blocking);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    runtime.block_on(async {
        store
            .set_token("github.com:alice".to_owned(), SecretToken::new(TOKEN))
            .await
            .unwrap();
        assert_eq!(
            store
                .get_token("github.com:alice".to_owned())
                .await
                .unwrap()
                .unwrap()
                .expose(),
            TOKEN
        );
        assert!(
            store
                .delete_token("github.com:alice".to_owned())
                .await
                .unwrap()
        );
        assert!(
            store
                .get_token("github.com:alice".to_owned())
                .await
                .unwrap()
                .is_none()
        );
    });
}
