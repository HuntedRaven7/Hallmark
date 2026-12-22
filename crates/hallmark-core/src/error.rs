//! Shared error type for Hallmark's domain and backend/forge trait contracts.

use thiserror::Error;

/// Errors returned by `hallmark-core` implementations and by `VcsBackend` /
/// `ForgeProvider` methods.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CoreError {
    /// A caller requested an action the backend or provider does not support.
    /// The UI checks capability flags *before* calling the action; this error is
    /// the defensive runtime guard for race conditions and direct API callers.
    #[error("{backend} does not support {capability}")]
    UnsupportedCapability { backend: String, capability: String },
    /// A requested entity does not exist in the backend or provider.
    #[error("{kind} not found: {id}")]
    NotFound { kind: &'static str, id: String },
    /// A diff violates the structural invariants documented in [`crate::diff`].
    #[error("invalid diff: {0}")]
    InvalidDiff(String),
    /// An unknown capability name was supplied (e.g. from a config or fixture).
    #[error("unknown capability: {0}")]
    UnknownCapability(String),
    /// A conflict could not be resolved as requested.
    #[error("conflict: {0}")]
    Conflict(String),
    /// A backend or forge-specific operation failed.
    #[error("{0}")]
    Backend(String),
}

/// Convenience result alias for domain and trait methods.
pub type Result<T> = std::result::Result<T, CoreError>;

impl CoreError {
    /// Construct an [`CoreError::UnsupportedCapability`] from a backend/provider
    /// name and a capability name. Backends use this in methods guarded by flags.
    pub fn unsupported(backend: impl Into<String>, capability: impl Into<String>) -> Self {
        Self::UnsupportedCapability {
            backend: backend.into(),
            capability: capability.into(),
        }
    }
}
