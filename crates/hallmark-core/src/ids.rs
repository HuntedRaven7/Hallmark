//! Opaque string-backed identifiers shared across backends, forges and fixtures.
//!
//! Identifiers are backend-defined strings rather than parsed hashes so that Git
//! OIDs, jj change IDs (which can be disambiguated prefixes), forge PR node IDs
//! and synthetic working-copy IDs all fit the same model. Never assume a fixed
//! length or hexadecimal encoding.

use std::fmt;

use serde::{Deserialize, Serialize};

macro_rules! string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            /// Wrap an opaque backend identifier.
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// Borrow the underlying identifier.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Consume the identifier and return its string.
            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}

string_id!(
    /// Stable identifier for an opened repository (e.g. canonical path or backend repo id).
    RepoId
);

string_id!(
    /// Identifier for a [`crate::Change`]: a jj change id, a Git OID, or a
    /// synthetic working-copy id such as `@` or `WORKTREE`.
    ChangeId
);

string_id!(
    /// Identifier for an immutable commit (Git OID or jj commit id).
    CommitId
);

string_id!(
    /// Identifier for an operation in a backend's op log or reflog.
    OperationId
);

string_id!(
    /// Identifier for a working tree.
    WorktreeId
);

/// A fully qualified ref name such as `refs/heads/main` or `refs/remotes/origin/main`.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RefName(pub String);

impl RefName {
    /// Wrap a fully qualified ref name.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Borrow the full ref name.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Strip well-known prefixes to produce the short name shown in the UI.
    pub fn short_name(&self) -> &str {
        self.0
            .strip_prefix("refs/heads/")
            .or_else(|| self.0.strip_prefix("refs/remotes/"))
            .or_else(|| self.0.strip_prefix("refs/tags/"))
            .or_else(|| self.0.strip_prefix("refs/bookmarks/"))
            .unwrap_or(&self.0)
    }
}

impl fmt::Display for RefName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for RefName {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for RefName {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl AsRef<str> for RefName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}
