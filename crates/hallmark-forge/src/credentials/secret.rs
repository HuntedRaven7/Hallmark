//! Secret wrapper that never prints its contents.

use std::fmt;

use zeroize::Zeroizing;

/// An API token or password held in memory and zeroized on drop.
///
/// There is intentionally no [`fmt::Display`] or `serde::Serialize` implementation:
/// secrets must never be formatted into logs, crash reports or fixtures. Use
/// [`SecretToken::expose`] only at the point of constructing an HTTP header or
/// writing to the OS keyring.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretToken(Zeroizing<String>);

impl SecretToken {
    /// Wrap a token string. Empty tokens are rejected by the credential store.
    pub fn new(token: impl Into<String>) -> Self {
        Self(Zeroizing::new(token.into()))
    }

    /// Borrow the secret value for use in an authentication header or keyring write.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretToken(<redacted>)")
    }
}
