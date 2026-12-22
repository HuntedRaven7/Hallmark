//! Sign-in flows for forge providers (issues #39 and #41).
//!
//! This module owns GitHub's public-client OAuth device flow, minimal scope
//! selection, the optional read-only `gh` credential import and the errors shared
//! by both. Tokens are always wrapped in [`SecretToken`](crate::credentials::SecretToken):
//! they are never serialized into UI state, logged or written to disk outside the
//! OS keyring.
//!
//! See [ADR 0004](../../../docs/adr/0004-github-auth-and-accounts.md) for the
//! design rationale and configuration.

mod device_flow;
mod gh_import;
mod scopes;

pub use device_flow::{
    DEFAULT_API_URL, DEFAULT_DEVICE_CODE_URL, DEFAULT_TOKEN_URL, DEVICE_GRANT_TYPE,
    DeviceAuthorizationPrompt, DeviceFlowConfig, DeviceFlowError, DeviceFlowSession,
    DevicePollOutcome, GitHubDeviceFlow, SignedInAccount,
};
pub use gh_import::{
    FnGhCliRunner, GhAccountCandidate, GhAccountPreview, GhCliOutput, GhCliRunner, GhHostConfig,
    GhImportError, GhImportPreview, GhImporter, GhStatusEntry, GhTokenSource, ProcessGhCliRunner,
    parse_gh_auth_status, parse_gh_hosts_yaml,
};
pub use scopes::{GitHubScope, ScopeProfile, ScopeRequest};

use thiserror::Error;

/// Umbrella error for interactive and imported forge sign-in.
///
/// No variant carries a token, device code or client secret.
#[derive(Debug, Error)]
pub enum AuthError {
    /// Sign-in configuration (for example a missing public client ID) is invalid.
    #[error("sign-in configuration error: {0}")]
    Config(String),
    /// The OAuth device flow failed.
    #[error("GitHub device flow failed: {0}")]
    DeviceFlow(#[from] DeviceFlowError),
    /// Importing tokens from `gh` failed.
    #[error("gh credential import failed: {0}")]
    GhImport(#[from] GhImportError),
    /// The HTTP transport failed.
    #[error("HTTP error during sign-in: {0}")]
    Http(#[from] crate::http::HttpError),
    /// The credential store rejected a token.
    #[error("credential storage failed: {0}")]
    Credential(#[from] crate::credentials::CredentialError),
}

#[cfg(test)]
mod tests;
