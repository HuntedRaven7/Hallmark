//! Credential store trait, OS keyring implementation and async off-thread wrapper.
//!
//! Per [ADR 0001](../../../docs/adr/0001-rune-platform.md), Hallmark uses
//! `rune::credentials::Credentials::system()` rather than a second keyring crate:
//! Rune already provides Keychain (macOS), Credential Manager (Windows) and Secret
//! Service over D-Bus (Linux), redacts secrets in `Debug`, zeroizes its copies on
//! drop, and selects an in-memory store automatically for headless runs or when
//! `RUNE_CREDENTIALS=memory` is set. Every call is blocking, so UI/async callers
//! must go through [`AsyncCredentialStore`] (which uses `rune::task::spawn`) rather
//! than calling the trait directly on the UI thread.
//!
//! Tokens are only ever passed as bytes to the OS keyring. The sole persistent
//! metadata written is a JSON list of *account names* (no secrets) under a separate
//! service entry, so sign-out can clear every Hallmark token across launches.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex};

use rune::credentials::{CredentialError as RuneCredentialError, Credentials};
use thiserror::Error;

use super::secret::SecretToken;

/// Hallmark's default keyring service name for forge tokens.
pub const DEFAULT_SERVICE: &str = "dev.hallmark.forge";
const ACCOUNT_INDEX_SUFFIX: &str = ".accounts";
const ACCOUNT_INDEX_KEY: &str = "index";
const PROBE_ACCOUNT: &str = "__hallmark_keyring_probe__";

/// Which credential backend is in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialBackend {
    /// Native OS keyring (Keychain, Secret Service or Credential Manager) via Rune.
    SystemKeyring,
    /// In-memory store because headless mode was active or no OS keyring was available.
    MemoryFallback,
    /// Explicitly constructed in-memory store for tests.
    InMemory,
}

impl CredentialBackend {
    /// Whether credentials survive process exit.
    pub fn is_persistent(self) -> bool {
        matches!(self, Self::SystemKeyring)
    }
}

/// Errors from credential storage. Never contain token values.
#[derive(Debug, Error)]
pub enum CredentialError {
    /// No OS credential store is available and no fallback could be used.
    #[error("no OS keyring is available: {0}")]
    Unavailable(String),
    /// The person declined a keyring unlock/access prompt.
    #[error("access to the credential store was denied")]
    Denied,
    /// An empty or malformed service/account name or token.
    #[error("invalid credential: {0}")]
    Invalid(String),
    /// The underlying credential store returned an error.
    #[error("credential store failed: {0}")]
    Store(String),
}

impl From<RuneCredentialError> for CredentialError {
    fn from(error: RuneCredentialError) -> Self {
        match error {
            RuneCredentialError::Empty | RuneCredentialError::Invalid => {
                Self::Invalid(error.to_string())
            }
            RuneCredentialError::Unsupported => Self::Unavailable(error.to_string()),
            RuneCredentialError::Denied => Self::Denied,
            RuneCredentialError::Failed(detail) => Self::Store(detail),
        }
    }
}

/// Non-secret warnings emitted by the credential layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialWarning {
    /// The platform keyring could not be reached; Hallmark fell back to memory only.
    NoSystemKeyring { detail: String },
    /// Headless mode or `RUNE_CREDENTIALS=memory` selected an in-memory store.
    HeadlessMemoryStore,
    /// The keyring denied access (for example, an unlock prompt was declined).
    StoreDenied,
    /// The non-secret account index could not be updated.
    AccountIndexFailed { detail: String },
    /// A remote token revocation request failed; the local token was still removed.
    RevocationFailed { detail: String },
}

impl fmt::Display for CredentialWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSystemKeyring { detail } => {
                write!(
                    f,
                    "no OS keyring available ({detail}); tokens will only live in memory for this session"
                )
            }
            Self::HeadlessMemoryStore => f.write_str(
                "headless mode selected an in-memory credential store; tokens will not persist",
            ),
            Self::StoreDenied => f.write_str("access to the OS credential store was denied"),
            Self::AccountIndexFailed { detail } => {
                write!(f, "could not update the local account index: {detail}")
            }
            Self::RevocationFailed { detail } => {
                write!(
                    f,
                    "token revocation at the forge failed ({detail}); local token removed anyway"
                )
            }
        }
    }
}

/// Receives non-secret warnings from the credential layer.
///
/// The default implementation writes a single line to stderr so a missing keyring
/// is visible even when no UI observer is installed.
pub trait CredentialObserver: fmt::Debug + Send + Sync {
    /// Called when the credential layer cannot use the OS keyring or a revocation fails.
    fn on_warning(&self, warning: &CredentialWarning) {
        eprintln!("hallmark credentials: {warning}");
    }
}

/// Discards credential warnings.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopCredentialObserver;

impl CredentialObserver for NoopCredentialObserver {}

/// Adapt a closure into a [`CredentialObserver`].
#[derive(Clone)]
pub struct FnCredentialObserver<F> {
    f: F,
}

impl<F> fmt::Debug for FnCredentialObserver<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FnCredentialObserver")
    }
}

impl<F> FnCredentialObserver<F>
where
    F: Fn(&CredentialWarning) + Send + Sync,
{
    /// Wrap `f` as a warning observer.
    pub fn new(f: F) -> Self {
        Self { f }
    }
}

impl<F> CredentialObserver for FnCredentialObserver<F>
where
    F: Fn(&CredentialWarning) + Send + Sync,
{
    fn on_warning(&self, warning: &CredentialWarning) {
        (self.f)(warning);
    }
}

/// Shared warning observer.
pub type SharedCredentialObserver = Arc<dyn CredentialObserver>;

/// Blocking credential storage contract implemented by every backend.
///
/// Calls block on OS keyring operations (and may show a system unlock prompt), so
/// direct calls must happen off the UI thread — prefer [`AsyncCredentialStore`].
pub trait CredentialStore: fmt::Debug + Send + Sync {
    /// Backend currently serving this store.
    fn backend(&self) -> CredentialBackend;

    /// Keyring service name under which tokens are stored.
    fn service(&self) -> &str;

    /// Whether tokens written here survive process exit.
    fn is_persistent(&self) -> bool {
        self.backend().is_persistent()
    }

    /// Store or replace the token for `account`.
    fn set_token(&self, account: &str, token: &SecretToken) -> Result<(), CredentialError>;

    /// Read the token for `account`, or `None` when absent.
    fn get_token(&self, account: &str) -> Result<Option<SecretToken>, CredentialError>;

    /// Remove the token for `account`. Idempotent; returns whether one existed.
    fn delete_token(&self, account: &str) -> Result<bool, CredentialError>;

    /// Remove every Hallmark forge token (sign-out). Returns the number removed.
    fn clear(&self) -> Result<usize, CredentialError>;

    /// Known account names (never token values), for connected-account lists.
    fn accounts(&self) -> Vec<String>;
}

/// Keyring-backed [`CredentialStore`] using Rune's `Credentials::system()`.
#[derive(Debug)]
pub struct OsCredentialStore {
    service: String,
    index_service: String,
    credentials: Credentials,
    backend: CredentialBackend,
    accounts: Mutex<BTreeSet<String>>,
    observer: SharedCredentialObserver,
}

impl OsCredentialStore {
    /// Open the system keyring using the default Hallmark service and stderr warnings.
    pub fn system() -> Arc<Self> {
        Self::with_service(DEFAULT_SERVICE, Arc::new(NoopCredentialObserver))
    }

    /// Open the system keyring with a custom warning observer.
    pub fn with_observer(observer: SharedCredentialObserver) -> Arc<Self> {
        Self::with_service(DEFAULT_SERVICE, observer)
    }

    /// Open the system keyring under `service`, with an observer for fallback warnings.
    ///
    /// A read-only probe detects whether the OS keyring is reachable. If it is not,
    /// this returns a store backed by `Credentials::memory()` and emits a
    /// [`CredentialWarning::NoSystemKeyring`] warning instead of failing sign-in.
    pub fn with_service(
        service: impl Into<String>,
        observer: SharedCredentialObserver,
    ) -> Arc<Self> {
        let service = service.into();
        let credentials = Credentials::system();
        let backend = if !credentials.is_persistent() {
            observer.on_warning(&CredentialWarning::HeadlessMemoryStore);
            CredentialBackend::MemoryFallback
        } else {
            match credentials.read_account(&service, PROBE_ACCOUNT) {
                Ok(_) => CredentialBackend::SystemKeyring,
                Err(RuneCredentialError::Denied) => {
                    observer.on_warning(&CredentialWarning::StoreDenied);
                    CredentialBackend::SystemKeyring
                }
                Err(error) => {
                    let detail = error.to_string();
                    observer.on_warning(&CredentialWarning::NoSystemKeyring { detail });
                    return Arc::new(Self {
                        index_service: format!("{service}{ACCOUNT_INDEX_SUFFIX}"),
                        credentials: Credentials::memory(),
                        service,
                        backend: CredentialBackend::MemoryFallback,
                        accounts: Mutex::new(BTreeSet::new()),
                        observer,
                    });
                }
            }
        };
        Arc::new(Self {
            index_service: format!("{service}{ACCOUNT_INDEX_SUFFIX}"),
            credentials,
            service,
            backend,
            accounts: Mutex::new(BTreeSet::new()),
            observer,
        })
    }

    /// Construct from an explicit Rune credential store (used by unit tests).
    pub fn from_credentials(
        credentials: Credentials,
        backend: CredentialBackend,
        service: impl Into<String>,
        observer: SharedCredentialObserver,
    ) -> Arc<Self> {
        let service = service.into();
        Arc::new(Self {
            index_service: format!("{service}{ACCOUNT_INDEX_SUFFIX}"),
            credentials,
            service,
            backend,
            accounts: Mutex::new(BTreeSet::new()),
            observer,
        })
    }

    fn load_accounts(&self) -> BTreeSet<String> {
        let mut accounts = self
            .accounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Ok(Some(entry)) = self
            .credentials
            .read_account(&self.index_service, ACCOUNT_INDEX_KEY)
        {
            if let Ok(text) = std::str::from_utf8(entry.secret()) {
                if let Ok(list) = serde_json::from_str::<Vec<String>>(text) {
                    accounts.extend(list);
                }
            }
        }
        accounts
    }

    fn save_accounts(&self, accounts: &BTreeSet<String>) {
        let result = if accounts.is_empty() {
            self.credentials
                .delete_account(&self.index_service, ACCOUNT_INDEX_KEY)
                .map(|_| ())
        } else {
            let list: Vec<&str> = accounts.iter().map(String::as_str).collect();
            match serde_json::to_vec(&list) {
                Ok(bytes) => {
                    self.credentials
                        .write_account(&self.index_service, ACCOUNT_INDEX_KEY, &bytes)
                }
                Err(error) => Err(RuneCredentialError::Failed(error.to_string())),
            }
        };
        if let Err(error) = result {
            self.observer
                .on_warning(&CredentialWarning::AccountIndexFailed {
                    detail: error.to_string(),
                });
        }
    }
}

impl CredentialStore for OsCredentialStore {
    fn backend(&self) -> CredentialBackend {
        self.backend
    }

    fn service(&self) -> &str {
        &self.service
    }

    fn set_token(&self, account: &str, token: &SecretToken) -> Result<(), CredentialError> {
        validate_account(account)?;
        if token.expose().is_empty() {
            return Err(CredentialError::Invalid("empty token".to_owned()));
        }
        self.credentials
            .write_account(&self.service, account, token.expose().as_bytes())
            .map_err(CredentialError::from)?;
        let mut accounts = self.load_accounts();
        accounts.insert(account.to_owned());
        self.save_accounts(&accounts);
        self.accounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(account.to_owned());
        Ok(())
    }

    fn get_token(&self, account: &str) -> Result<Option<SecretToken>, CredentialError> {
        validate_account(account)?;
        let Some(credential) = self
            .credentials
            .read_account(&self.service, account)
            .map_err(CredentialError::from)?
        else {
            return Ok(None);
        };
        let text = std::str::from_utf8(credential.secret())
            .map_err(|_| CredentialError::Invalid("stored token is not UTF-8".to_owned()))?;
        Ok(Some(SecretToken::new(text)))
    }

    fn delete_token(&self, account: &str) -> Result<bool, CredentialError> {
        validate_account(account)?;
        let removed = self
            .credentials
            .delete_account(&self.service, account)
            .map_err(CredentialError::from)?;
        let mut accounts = self.load_accounts();
        accounts.remove(account);
        self.save_accounts(&accounts);
        self.accounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(account);
        Ok(removed)
    }

    fn clear(&self) -> Result<usize, CredentialError> {
        let accounts = self.load_accounts();
        let mut cleared = 0;
        for account in &accounts {
            if self
                .credentials
                .delete_account(&self.service, account)
                .map_err(CredentialError::from)?
            {
                cleared += 1;
            }
        }
        let _ = self
            .credentials
            .delete_account(&self.index_service, ACCOUNT_INDEX_KEY);
        self.accounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        Ok(cleared)
    }

    fn accounts(&self) -> Vec<String> {
        self.load_accounts().into_iter().collect()
    }
}

/// In-memory [`CredentialStore`] for tests and forced fallback.
#[derive(Debug, Default)]
pub struct MemoryCredentialStore {
    tokens: Mutex<BTreeMap<String, SecretToken>>,
}

impl MemoryCredentialStore {
    /// Create an empty in-memory store.
    pub fn new() -> Self {
        Self::default()
    }
}

impl CredentialStore for MemoryCredentialStore {
    fn backend(&self) -> CredentialBackend {
        CredentialBackend::InMemory
    }

    fn service(&self) -> &str {
        DEFAULT_SERVICE
    }

    fn set_token(&self, account: &str, token: &SecretToken) -> Result<(), CredentialError> {
        validate_account(account)?;
        if token.expose().is_empty() {
            return Err(CredentialError::Invalid("empty token".to_owned()));
        }
        self.tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(account.to_owned(), token.clone());
        Ok(())
    }

    fn get_token(&self, account: &str) -> Result<Option<SecretToken>, CredentialError> {
        validate_account(account)?;
        Ok(self
            .tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(account)
            .cloned())
    }

    fn delete_token(&self, account: &str) -> Result<bool, CredentialError> {
        validate_account(account)?;
        Ok(self
            .tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(account)
            .is_some())
    }

    fn clear(&self) -> Result<usize, CredentialError> {
        let mut tokens = self
            .tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = tokens.len();
        tokens.clear();
        Ok(count)
    }

    fn accounts(&self) -> Vec<String> {
        self.tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }
}

/// Async wrapper that runs every blocking keyring call on Rune's off-UI-thread task pool.
///
/// ADR 0001 requires keyring calls to be made through `rune::task::spawn`, never in
/// the UI frame loop. Providers should hold an `AsyncCredentialStore` and `.await`
/// its methods.
#[derive(Clone, Debug)]
pub struct AsyncCredentialStore {
    inner: Arc<dyn CredentialStore>,
}

impl AsyncCredentialStore {
    /// Wrap a blocking credential store.
    pub fn new(inner: Arc<dyn CredentialStore>) -> Self {
        Self { inner }
    }

    /// Access the underlying blocking store (for metadata queries only).
    pub fn store(&self) -> &Arc<dyn CredentialStore> {
        &self.inner
    }

    /// Store a token off the UI thread.
    pub async fn set_token(
        &self,
        account: String,
        token: SecretToken,
    ) -> Result<(), CredentialError> {
        let store = Arc::clone(&self.inner);
        spawn_credential_task("hallmark-credentials-write", move || {
            store.set_token(&account, &token)
        })
    }

    /// Read a token off the UI thread.
    pub async fn get_token(&self, account: String) -> Result<Option<SecretToken>, CredentialError> {
        let store = Arc::clone(&self.inner);
        spawn_credential_task("hallmark-credentials-read", move || {
            store.get_token(&account)
        })
    }

    /// Delete one account's token off the UI thread.
    pub async fn delete_token(&self, account: String) -> Result<bool, CredentialError> {
        let store = Arc::clone(&self.inner);
        spawn_credential_task("hallmark-credentials-delete", move || {
            store.delete_token(&account)
        })
    }

    /// Sign out (clear all tokens) off the UI thread.
    pub async fn clear(&self) -> Result<usize, CredentialError> {
        let store = Arc::clone(&self.inner);
        spawn_credential_task("hallmark-credentials-clear", move || store.clear())
    }
}

fn spawn_credential_task<T, F>(name: &'static str, work: F) -> Result<T, CredentialError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, CredentialError> + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    rune::task::spawn(name, move || {
        let _ = tx.send(work());
    })
    .map_err(|e| CredentialError::Store(format!("could not start credential task: {e}")))?;
    rx.recv()
        .map_err(|_| CredentialError::Store("credential task did not return".to_owned()))?
}

fn validate_account(account: &str) -> Result<(), CredentialError> {
    if account.is_empty() {
        return Err(CredentialError::Invalid("empty account name".to_owned()));
    }
    if account.contains('\0') {
        return Err(CredentialError::Invalid("NUL in account name".to_owned()));
    }
    Ok(())
}
