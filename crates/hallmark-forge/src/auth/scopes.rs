//! Minimal, user-visible OAuth scopes for GitHub sign-in (issue #39).
//!
//! Classic GitHub OAuth scopes are coarse. Hallmark requests the narrowest set
//! that supports reviewing pull requests and posting reviews:
//!
//! - [`ScopeProfile::Review`] (default): `read:user repo`
//! - [`ScopeProfile::PublicOnly`]: `read:user public_repo`
//!
//! Both profiles are shown verbatim, with plain-language descriptions, before
//! the person authorizes the device code.

use serde::{Deserialize, Serialize};

/// GitHub OAuth scopes understood by Hallmark.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitHubScope {
    /// `read:user` — read the authenticated user's profile to resolve their login.
    ReadUser,
    /// `public_repo` — access public repositories, PRs and review comments.
    PublicRepo,
    /// `repo` — access private and public repositories, PRs and review comments.
    Repo,
    /// `read:org` — read organization membership for org-based account matching.
    ReadOrg,
}

impl GitHubScope {
    /// The exact GitHub OAuth scope string sent in the device-code request.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadUser => "read:user",
            Self::PublicRepo => "public_repo",
            Self::Repo => "repo",
            Self::ReadOrg => "read:org",
        }
    }

    /// Short heading for the consent UI.
    pub const fn title(self) -> &'static str {
        match self {
            Self::ReadUser => "Your GitHub identity",
            Self::PublicRepo => "Public repositories",
            Self::Repo => "Public and private repositories",
            Self::ReadOrg => "Organization membership",
        }
    }

    /// Plain-language explanation shown to the person before authorizing.
    pub const fn description(self) -> &'static str {
        match self {
            Self::ReadUser => "Read your username so Hallmark knows which account signed in.",
            Self::PublicRepo => "Read public pull requests and post review comments on them.",
            Self::Repo => {
                "Read private and public pull requests and post review comments. This is the narrowest classic GitHub OAuth scope that permits private-PR review."
            }
            Self::ReadOrg => {
                "Read the organizations you belong to so remotes can be matched to the right account."
            }
        }
    }

    /// Parse a scope string returned by GitHub (for display/diagnostics only).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "read:user" => Some(Self::ReadUser),
            "public_repo" => Some(Self::PublicRepo),
            "repo" => Some(Self::Repo),
            "read:org" => Some(Self::ReadOrg),
            _ => None,
        }
    }
}

impl std::fmt::Display for GitHubScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Named minimal scope profiles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeProfile {
    /// `read:user repo` — Hallmark's default for reviewing public and private PRs.
    #[default]
    Review,
    /// `read:user public_repo` — only public repositories; no private access.
    PublicOnly,
    /// `read:user repo read:org` — review plus organization membership lookup.
    ReviewWithOrgs,
}

impl ScopeProfile {
    /// The exact minimal scopes for this profile.
    pub const fn scopes(self) -> &'static [GitHubScope] {
        match self {
            Self::Review => &[GitHubScope::ReadUser, GitHubScope::Repo],
            Self::PublicOnly => &[GitHubScope::ReadUser, GitHubScope::PublicRepo],
            Self::ReviewWithOrgs => &[
                GitHubScope::ReadUser,
                GitHubScope::Repo,
                GitHubScope::ReadOrg,
            ],
        }
    }

    /// Build a [`ScopeRequest`] from this profile.
    pub const fn request(self) -> ScopeRequest {
        ScopeRequest {
            scopes: self.scopes().to_vec(),
        }
    }
}

/// The exact scopes that will be requested, formatted for consent UI and wire use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeRequest {
    /// Deduplicated, ordered scopes.
    pub scopes: Vec<GitHubScope>,
}

impl Default for ScopeRequest {
    fn default() -> Self {
        ScopeProfile::default().request()
    }
}

impl ScopeRequest {
    /// Construct a request from explicit scopes, preserving order and removing duplicates.
    pub fn new(scopes: impl IntoIterator<Item = GitHubScope>) -> Self {
        let mut result = Vec::new();
        for scope in scopes {
            if !result.contains(&scope) {
                result.push(scope);
            }
        }
        Self { scopes: result }
    }

    /// Space-delimited value for the OAuth `scope` parameter.
    pub fn as_space_delimited(&self) -> String {
        self.scopes
            .iter()
            .map(|scope| scope.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// User-facing consent summary: raw scope strings plus plain-language details.
    pub fn consent_items(&self) -> Vec<ScopeConsentItem> {
        self.scopes
            .iter()
            .map(|scope| ScopeConsentItem {
                scope: scope.as_str().to_owned(),
                title: scope.title().to_owned(),
                description: scope.description().to_owned(),
            })
            .collect()
    }

    /// Parse a space- or comma-delimited `scope` value into known scopes.
    ///
    /// Unknown server scopes are ignored; this is for display only, never for
    /// elevating permissions.
    pub fn from_server_scopes(raw: &str) -> Vec<GitHubScope> {
        let mut scopes = Vec::new();
        for token in raw.split([',', ' ']) {
            let trimmed = token.trim().trim_matches('\'');
            if let Some(scope) = GitHubScope::parse(trimmed)
                && !scopes.contains(&scope)
            {
                scopes.push(scope);
            }
        }
        scopes
    }

    /// Whether the request is empty (which GitHub would interpret as default scopes).
    pub fn is_empty(&self) -> bool {
        self.scopes.is_empty()
    }
}

/// A single scope row for the sign-in consent UI (no secrets).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeConsentItem {
    /// Exact OAuth scope string, e.g. `repo`.
    pub scope: String,
    /// Short heading.
    pub title: String,
    /// Plain-language description.
    pub description: String,
}
