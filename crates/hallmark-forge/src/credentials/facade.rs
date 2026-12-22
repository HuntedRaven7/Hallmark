//! High-level forge credential lifecycle: sign-in, sign-out and token revocation.

use std::sync::Arc;

use crate::http::{CacheMode, ForgeHttpClient, Request};

use super::secret::SecretToken;
use super::store::{
    AsyncCredentialStore, CredentialError, CredentialStore, CredentialWarning,
    NoopCredentialObserver, OsCredentialStore, SharedCredentialObserver,
};

/// Where a forge expects the token in a revocation request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevocationTokenLocation {
    /// `Authorization: Bearer <token>` header (e.g. GitHub OAuth app token revocation).
    AuthorizationHeader,
    /// JSON body field name (e.g. `"token"` for GitLab's `DELETE /oauth/revoke`).
    JsonBody(&'static str),
}

/// A forge's token revocation endpoint.
#[derive(Clone, Debug)]
pub struct RevocationEndpoint {
    /// Absolute URL of the revocation endpoint.
    pub url: String,
    /// HTTP method the forge requires.
    pub method: reqwest::Method,
    /// How the token is transmitted.
    pub token_in: RevocationTokenLocation,
}

/// Result of revoking a token: local removal is independent of remote success.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RevocationOutcome {
    /// The token was deleted from local storage.
    pub local_cleared: bool,
    /// The forge accepted the revocation request.
    pub remote_revoked: bool,
}

/// Manages Hallmark's forge tokens in the OS keyring.
///
/// Tokens are keyed by an account identifier such as `"github.com:alice"` or
/// `"gitlab.com:alice"` and are never serialized into `hallmark-core` domain types,
/// fixtures, logs or crash reports.
#[derive(Debug)]
pub struct ForgeCredentials {
    store: Arc<dyn CredentialStore>,
    observer: SharedCredentialObserver,
}

impl ForgeCredentials {
    /// Open the system keyring with the default warning observer.
    pub fn system() -> Self {
        Self::new(
            OsCredentialStore::system(),
            Arc::new(NoopCredentialObserver),
        )
    }

    /// Construct from a store and warning observer.
    pub fn new(store: Arc<dyn CredentialStore>, observer: SharedCredentialObserver) -> Self {
        Self { store, observer }
    }

    /// Access the underlying store.
    pub fn store(&self) -> &Arc<dyn CredentialStore> {
        &self.store
    }

    /// Get an off-UI-thread async wrapper around the store.
    pub fn async_store(&self) -> AsyncCredentialStore {
        AsyncCredentialStore::new(Arc::clone(&self.store))
    }

    /// Save a token for `account` (sign-in). Blocks; call off the UI thread.
    pub fn set_token(&self, account: &str, token: SecretToken) -> Result<(), CredentialError> {
        self.store.set_token(account, &token)
    }

    /// Read a token for `account`, if signed in. Blocks; call off the UI thread.
    pub fn token(&self, account: &str) -> Result<Option<SecretToken>, CredentialError> {
        self.store.get_token(account)
    }

    /// Delete one account's token. Blocks; call off the UI thread.
    pub fn delete_token(&self, account: &str) -> Result<bool, CredentialError> {
        self.store.delete_token(account)
    }

    /// Sign out of every forge: clears all Hallmark tokens from the keyring.
    /// Blocks; call off the UI thread.
    pub fn sign_out(&self) -> Result<usize, CredentialError> {
        self.store.clear()
    }

    /// Revoke a token at the forge and clear local storage regardless of the outcome.
    ///
    /// A failed revocation emits a [`CredentialWarning::RevocationFailed`] warning but
    /// still deletes the local token so Hallmark never keeps a stale credential.
    pub async fn revoke_token(
        &self,
        account: &str,
        http: &ForgeHttpClient,
        endpoint: &RevocationEndpoint,
    ) -> Result<RevocationOutcome, CredentialError> {
        let Some(token) = self.store.get_token(account)? else {
            return Ok(RevocationOutcome {
                local_cleared: false,
                remote_revoked: false,
            });
        };

        let mut request = Request::new(endpoint.method.clone(), endpoint.url.clone())
            .cache_mode(CacheMode::Bypass);
        request = match endpoint.token_in {
            RevocationTokenLocation::AuthorizationHeader => request.bearer_token(token.expose()),
            RevocationTokenLocation::JsonBody(field) => {
                let mut body = serde_json::Map::new();
                let value = zeroize::Zeroizing::new(token.expose().to_owned());
                body.insert(
                    field.to_owned(),
                    serde_json::Value::String((*value).clone()),
                );
                request
                    .json(&serde_json::Value::Object(body))
                    .map_err(|e| {
                        CredentialError::Invalid(format!("could not encode revocation body: {e}"))
                    })?
            }
        };

        let remote_revoked = match http.send_bytes(request).await {
            Ok(response) => (200..300).contains(&response.status),
            Err(error) => {
                self.observer
                    .on_warning(&CredentialWarning::RevocationFailed {
                        detail: error.to_string(),
                    });
                false
            }
        };
        let local_cleared = self.store.delete_token(account)?;
        Ok(RevocationOutcome {
            local_cleared,
            remote_revoked,
        })
    }
}
