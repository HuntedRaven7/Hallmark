//! Loopback-only endpoint configuration and CSPRNG authentication tokens.
//!
//! Tokens are 32 bytes from the OS CSPRNG, encoded as 64 lowercase hex chars,
//! wrapped in [`SecretToken`] (redacted `Debug`, zeroized on drop) and stored in
//! the OS keyring under [`KEYRING_SERVICE`]. They are never logged or serialized
//! into domain types. Starting a listener rotates the token, invalidating the
//! previous one.

use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hallmark_forge::credentials::{
    CredentialStore, NoopCredentialObserver, OsCredentialStore, SecretToken,
};

use crate::error::{AgentError, Result};

/// Keyring service used for the local loopback token (separate from forge tokens).
pub const KEYRING_SERVICE: &str = "dev.hallmark.agent";
/// Keyring account holding the current loopback token.
pub const TOKEN_ACCOUNT: &str = "loopback-token";
/// Environment variable for scripted/headless token injection.
pub const TOKEN_ENV: &str = "HALLMARK_AGENT_TOKEN";
/// Environment variable for scripted/headless endpoint selection.
pub const ENDPOINT_ENV: &str = "HALLMARK_AGENT_ENDPOINT";

/// Which local loopback transport a listener uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointKind {
    UnixSocket,
    NamedPipe,
    LoopbackTcp,
}

/// Concrete address a client connects to (never contains a token).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoopbackEndpoint {
    UnixSocket(PathBuf),
    NamedPipe(String),
    LoopbackTcp(SocketAddr),
}

impl LoopbackEndpoint {
    /// Transport kind of this endpoint.
    #[must_use]
    pub fn kind(self) -> EndpointKind {
        match self {
            Self::UnixSocket(_) => EndpointKind::UnixSocket,
            Self::NamedPipe(_) => EndpointKind::NamedPipe,
            Self::LoopbackTcp(_) => EndpointKind::LoopbackTcp,
        }
    }

    /// Display form suitable for `--endpoint` and diagnostics (never a secret).
    #[must_use]
    pub fn as_string(&self) -> String {
        match self {
            Self::UnixSocket(path) => path.to_string_lossy().into_owned(),
            Self::NamedPipe(name) => name.clone(),
            Self::LoopbackTcp(addr) => addr.to_string(),
        }
    }

    /// Parse an endpoint supplied via `--endpoint` or `HALLMARK_AGENT_ENDPOINT`.
    pub fn parse(input: &str) -> Result<Self> {
        if input.starts_with(r"\\.\pipe\") || input.starts_with("//./pipe/") {
            let name = input.replace("//./pipe/", r"\\.\pipe\");
            LoopbackConfig::NamedPipe { name: name.clone() }.validate()?;
            return Ok(Self::NamedPipe(name));
        }
        if let Ok(addr) = input.parse::<SocketAddr>() {
            LoopbackConfig::LoopbackTcp { addr }.validate()?;
            return Ok(Self::LoopbackTcp(addr));
        }
        let path = PathBuf::from(input);
        LoopbackConfig::UnixSocket { path: path.clone() }.validate()?;
        Ok(Self::UnixSocket(path))
    }
}

impl fmt::Display for LoopbackEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_string())
    }
}

/// Configuration for a local listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoopbackConfig {
    UnixSocket { path: PathBuf },
    NamedPipe { name: String },
    LoopbackTcp { addr: SocketAddr },
}

impl LoopbackConfig {
    /// Platform default local endpoint.
    #[must_use]
    pub fn default_local() -> Self {
        #[cfg(unix)]
        {
            Self::UnixSocket {
                path: default_unix_socket_path(),
            }
        }
        #[cfg(windows)]
        {
            Self::NamedPipe {
                name: default_named_pipe_name(),
            }
        }
    }

    /// Convert configuration into the concrete endpoint clients connect to.
    #[must_use]
    pub fn endpoint(&self) -> LoopbackEndpoint {
        match self {
            Self::UnixSocket { path } => LoopbackEndpoint::UnixSocket(path.clone()),
            Self::NamedPipe { name } => LoopbackEndpoint::NamedPipe(name.clone()),
            Self::LoopbackTcp { addr } => LoopbackEndpoint::LoopbackTcp(*addr),
        }
    }

    /// Reject non-loopback addresses, empty paths and malformed pipe names.
    /// The TCP check happens both here and on the bound `local_addr()`.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::UnixSocket { path } => {
                if path.as_os_str().is_empty() {
                    return Err(AgentError::Authentication(
                        "empty Unix socket path".to_owned(),
                    ));
                }
                Ok(())
            }
            Self::NamedPipe { name } => {
                let prefix = r"\\.\pipe\";
                if !name.starts_with(prefix) || name.len() <= prefix.len() || name.contains('/') {
                    return Err(AgentError::Authentication(format!(
                        "named pipe must start with '{prefix}' and have a name"
                    )));
                }
                Ok(())
            }
            Self::LoopbackTcp { addr } => {
                if !addr.ip().is_loopback() {
                    return Err(AgentError::Authentication(format!(
                        "listener must bind to loopback only; refusing {addr}"
                    )));
                }
                Ok(())
            }
        }
    }
}

/// Per-user Unix socket path under a `0700` runtime directory.
#[cfg(unix)]
#[must_use]
pub fn default_unix_socket_path() -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR")
        && !runtime.is_empty()
    {
        return PathBuf::from(runtime).join("hallmark").join("agent.sock");
    }
    let base = std::env::var_os("TMPDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let identity = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USER"))
        .unwrap_or_default();
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in identity.as_encoded_bytes() {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x1000_0000_01b3);
    }
    base.join(format!("hallmark-agent-{hash:016x}"))
        .join("agent.sock")
}

/// Default Windows named pipe name.
#[cfg(windows)]
#[must_use]
pub fn default_named_pipe_name() -> String {
    let user = std::env::var("USERNAME")
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect::<String>();
    if user.is_empty() {
        r"\\.\pipe\hallmark-agent".to_owned()
    } else {
        format!(r"\\.\pipe\hallmark-agent-{user}")
    }
}

/// Generate a fresh 256-bit token as 64 lowercase hex characters.
#[must_use]
pub fn generate_token() -> SecretToken {
    use std::fmt::Write;
    use zeroize::Zeroize;

    let mut bytes = rand::random::<[u8; 32]>();
    let mut text = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    bytes.zeroize();
    SecretToken::new(text)
}

/// Constant-time comparison of two 64-hex-character tokens (no early exit).
#[must_use]
pub fn constant_time_eq(left: &str, right: &str) -> bool {
    const LEN: usize = 64;
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != LEN || right.len() != LEN {
        return false;
    }
    let mut diff = 0_u8;
    for i in 0..LEN {
        diff |= left[i] ^ right[i];
    }
    diff == 0
}

/// OS-keyring-backed loopback token store with rotation.
#[derive(Clone, Debug)]
pub struct TokenStore {
    store: Arc<dyn CredentialStore>,
}

impl TokenStore {
    /// Use the system keyring (or Rune's headless in-memory fallback).
    #[must_use]
    pub fn system() -> Self {
        Self::from_store(OsCredentialStore::with_service(
            KEYRING_SERVICE,
            Arc::new(NoopCredentialObserver),
        ))
    }

    /// Wrap any [`CredentialStore`] (used by tests and custom hosts).
    #[must_use]
    pub fn from_store(store: Arc<dyn CredentialStore>) -> Self {
        Self { store }
    }

    /// Read the current token, if any.
    pub fn current(&self) -> Result<Option<SecretToken>> {
        self.store
            .get_token(TOKEN_ACCOUNT)
            .map_err(|e| AgentError::TokenStore(e.to_string()))
    }

    /// Install an explicit token (for scripted/headless runs), replacing any old one.
    pub fn set(&self, token: SecretToken) -> Result<()> {
        if token.expose().len() != 64 || !token.expose().bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(AgentError::Authentication(
                "token must be 64 lowercase hex characters".to_owned(),
            ));
        }
        self.store
            .set_token(TOKEN_ACCOUNT, &token)
            .map_err(|e| AgentError::TokenStore(e.to_string()))
    }

    /// Generate and store a fresh token, rotating out the previous one.
    pub fn rotate(&self) -> Result<SecretToken> {
        let token = generate_token();
        self.set(token.clone())?;
        Ok(token)
    }

    /// Verify a candidate token in constant time without logging it.
    pub fn verify(&self, candidate: &str) -> Result<bool> {
        match self.current()? {
            Some(current) => Ok(constant_time_eq(current.expose(), candidate)),
            None => Ok(false),
        }
    }
}

/// Validate a path for use as a local Unix socket (no NUL bytes).
pub fn validate_socket_path(path: &Path) -> Result<()> {
    let text = path.to_string_lossy();
    if text.is_empty() || text.contains('\0') {
        return Err(AgentError::Authentication("invalid socket path".to_owned()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_forge::credentials::MemoryCredentialStore;

    #[test]
    fn rejects_non_loopback_bind_addresses() {
        for bad in [
            "0.0.0.0:8765",
            "[::]:8765",
            "192.168.1.2:8765",
            "10.0.0.1:1",
        ] {
            let addr: SocketAddr = bad.parse().unwrap();
            assert!(
                LoopbackConfig::LoopbackTcp { addr }.validate().is_err(),
                "should reject {bad}"
            );
            assert!(LoopbackEndpoint::parse(bad).is_err());
        }
        for good in ["127.0.0.1:0", "127.0.0.2:8765", "[::1]:8765"] {
            let addr: SocketAddr = good.parse().unwrap();
            assert!(LoopbackConfig::LoopbackTcp { addr }.validate().is_ok());
        }
    }

    #[test]
    fn validates_pipe_and_socket_endpoints() {
        assert!(
            LoopbackConfig::NamedPipe {
                name: r"\\.\pipe\hallmark-agent".into()
            }
            .validate()
            .is_ok()
        );
        assert!(
            LoopbackConfig::NamedPipe {
                name: r"\\.\pipe\".into()
            }
            .validate()
            .is_err()
        );
        assert_eq!(
            LoopbackEndpoint::parse(r"\\.\pipe\hallmark-agent").unwrap(),
            LoopbackEndpoint::NamedPipe(r"\\.\pipe\hallmark-agent".into())
        );
        assert_eq!(
            LoopbackEndpoint::parse("/tmp/hallmark-test.sock").unwrap(),
            LoopbackEndpoint::UnixSocket("/tmp/hallmark-test.sock".into())
        );
    }

    #[test]
    fn token_rotation_and_constant_time_verification() {
        let store = TokenStore::from_store(Arc::new(MemoryCredentialStore::new()));
        assert!(!store.verify("a".repeat(64).as_str()).unwrap());
        let first = store.rotate().unwrap();
        assert_eq!(first.expose().len(), 64);
        assert!(store.verify(first.expose()).unwrap());
        let first_text = first.expose().to_owned();
        let second = store.rotate().unwrap();
        assert_ne!(second.expose(), first_text);
        assert!(store.verify(second.expose()).unwrap());
        assert!(!store.verify(&first_text).unwrap());
        assert!(!constant_time_eq(&first_text, "short"));
        assert!(format!("{first:?}").contains("<redacted>"));
    }
}
