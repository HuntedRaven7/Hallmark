//! Detection and enforcement of the `jj` CLI version.
//!
//! Hallmark requires a `jj` binary new enough for the JSON template functions and
//! colocation commands used by [`crate::JjBackend`]. Detection never mutates a
//! repository and never installs anything.

use std::fmt;
use std::process::Command;

use hallmark_core::{CoreError, Result};

/// Minimum supported `jj` version (the version installed in CI).
pub const MIN_JJ_VERSION: JjVersion = JjVersion::new(0, 48, 0);

/// A parsed `major.minor.patch` version from `jj --version`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JjVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl JjVersion {
    /// Construct a version from its numeric components.
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Parse the leading `major.minor.patch` from `jj --version` output.
    ///
    /// Accepts release strings such as `jj 0.48.0` and development builds such as
    /// `jj 0.48.0-7c41378fabc3603d72c4b77fc3ab77cc0aab1412`.
    pub fn parse(output: &str) -> Option<Self> {
        let rest = output.trim().strip_prefix("jj")?.trim_start();
        let numeric: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let mut parts = numeric.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        // Reject trailing dots like "0.48.0." as malformed rather than silently accepting.
        if parts.next().is_some() || numeric.ends_with('.') {
            return None;
        }
        Some(Self::new(major, minor, patch))
    }

    /// Whether this version meets the minimum required by Hallmark.
    pub fn at_least(self, minimum: JjVersion) -> bool {
        self >= minimum
    }

    /// Human-readable `major.minor.patch` form.
    pub const fn as_tuple(self) -> (u64, u64, u64) {
        (self.major, self.minor, self.patch)
    }
}

impl fmt::Display for JjVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Result of probing the `jj` binary on `PATH`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VersionCheck {
    /// `jj` is available and meets [`MIN_JJ_VERSION`].
    Supported { version: JjVersion, raw: String },
    /// `jj` is available but too old.
    TooOld { version: JjVersion, raw: String },
    /// `jj --version` could not be parsed.
    Unparseable(String),
    /// No `jj` binary on `PATH`.
    Missing,
}

impl VersionCheck {
    /// Detect the installed `jj` binary using an explicit argv, never a shell.
    #[must_use]
    pub fn detect() -> Self {
        Self::detect_with(|_raw| {
            Command::new("jj")
                .arg("--version")
                .output()
                .ok()
                .filter(|out| out.status.success())
                .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        })
    }

    /// Detect using an injected command, useful for testing version enforcement.
    pub fn detect_with(mut probe: impl FnMut(&str) -> Option<String>) -> Self {
        let Some(raw) = probe("--version") else {
            return Self::Missing;
        };
        let trimmed = raw.trim();
        match JjVersion::parse(trimmed) {
            Some(version) if version.at_least(MIN_JJ_VERSION) => Self::Supported {
                version,
                raw: trimmed.to_owned(),
            },
            Some(version) => Self::TooOld {
                version,
                raw: trimmed.to_owned(),
            },
            None => Self::Unparseable(trimmed.to_owned()),
        }
    }

    /// The parsed version, if `jj` reports one.
    pub const fn version(&self) -> Option<JjVersion> {
        match self {
            Self::Supported { version, .. } | Self::TooOld { version, .. } => Some(*version),
            Self::Unparseable(_) | Self::Missing => None,
        }
    }

    /// Turn an unsupported or missing binary into a descriptive [`CoreError`].
    pub fn require_supported(&self) -> Result<JjVersion> {
        match self {
            Self::Supported { version, .. } => Ok(*version),
            Self::TooOld { version, raw } => Err(CoreError::Backend(format!(
                "jj {version} is too old (found `{raw}`); Hallmark requires jj >= {MIN_JJ_VERSION}"
            ))),
            Self::Unparseable(raw) => Err(CoreError::Backend(format!(
                "could not parse `jj --version` output `{raw}`; Hallmark requires jj >= {MIN_JJ_VERSION}"
            ))),
            Self::Missing => Err(CoreError::Backend(format!(
                "jj CLI not found on PATH; install jj >= {MIN_JJ_VERSION} or keep using the Git backend"
            ))),
        }
    }

    /// Whether `jj` is available and supported.
    pub const fn is_supported(&self) -> bool {
        matches!(self, Self::Supported { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_and_dev_version_strings() {
        assert_eq!(
            JjVersion::parse("jj 0.48.0"),
            Some(JjVersion::new(0, 48, 0))
        );
        assert_eq!(
            JjVersion::parse("jj 0.48.0-7c41378fabc3603d72c4b77fc3ab77cc0aab1412\n"),
            Some(JjVersion::new(0, 48, 0))
        );
        assert_eq!(JjVersion::parse("jj 1.2.3"), Some(JjVersion::new(1, 2, 3)));
        assert_eq!(JjVersion::parse("jj 0.48"), None);
        assert_eq!(JjVersion::parse("jj 0.48.0."), None);
        assert_eq!(JjVersion::parse("git version 2.45.0"), None);
    }

    #[test]
    fn enforces_minimum_version() {
        let supported = VersionCheck::detect_with(|_| Some("jj 0.48.0".to_owned()));
        assert!(supported.is_supported());
        assert_eq!(supported.require_supported(), Ok(MIN_JJ_VERSION));

        let newer = VersionCheck::detect_with(|_| Some("jj 0.50.1-abcdef".to_owned()));
        assert_eq!(newer.require_supported(), Ok(JjVersion::new(0, 50, 1)));

        let old = VersionCheck::detect_with(|_| Some("jj 0.20.0".to_owned()));
        assert!(!old.is_supported());
        let err = old.require_supported().unwrap_err();
        assert!(err.to_string().contains("0.48.0"), "{err}");
        assert!(err.to_string().contains("0.20.0"), "{err}");

        let unparseable = VersionCheck::detect_with(|_| Some("jj ???".to_owned()));
        assert!(unparseable.require_supported().is_err());

        let missing = VersionCheck::detect_with(|_| None);
        assert_eq!(missing, VersionCheck::Missing);
        assert!(
            missing
                .require_supported()
                .unwrap_err()
                .to_string()
                .contains("not found")
        );
    }
}
