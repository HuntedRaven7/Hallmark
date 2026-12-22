//! OS keyring credential storage for forge tokens (issues #40).
//!
//! # Design choice
//!
//! Per [ADR 0001](../../../docs/adr/0001-rune-platform.md), Hallmark uses
//! `rune::credentials::Credentials::system()` behind one [`CredentialStore`] trait.
//! That single API already maps to Keychain on macOS, Credential Manager on Windows
//! and Secret Service over D-Bus on Linux, zeroizes secret copies on drop, redacts
//! secrets in `Debug`, and gives headless runs an in-memory store
//! (`RUNE_CREDENTIALS=memory`). No second keyring dependency is needed.
//!
//! The calls are blocking, so [`AsyncCredentialStore`] moves them onto Rune's
//! `rune::task::spawn` task pool instead of the UI thread. When no OS keyring is
//! available, [`OsCredentialStore::system`] falls back to an in-memory store and
//! emits a [`CredentialWarning`]. [`ForgeCredentials::sign_out`] clears every
//! Hallmark token, and [`ForgeCredentials::revoke_token`] also calls the forge's
//! revocation endpoint before clearing local storage.
//!
//! Tokens never appear in `Debug` output, logs, fixtures or crash reports:
//! [`SecretToken`] has no `Display` or `Serialize` and always prints `<redacted>`.

mod facade;
mod secret;
mod store;

pub use facade::{
    ForgeCredentials, RevocationEndpoint, RevocationOutcome, RevocationTokenLocation,
};
pub use secret::SecretToken;
pub use store::{
    AsyncCredentialStore, CredentialBackend, CredentialError, CredentialObserver, CredentialStore,
    CredentialWarning, DEFAULT_SERVICE, FnCredentialObserver, MemoryCredentialStore,
    NoopCredentialObserver, OsCredentialStore, SharedCredentialObserver,
};

#[cfg(test)]
mod tests;
