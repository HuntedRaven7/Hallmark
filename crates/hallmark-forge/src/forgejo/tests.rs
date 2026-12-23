//! Unit tests for Forgejo configuration, presets and capability profile.

use std::sync::Arc;

use hallmark_core::{
    CoreError, ForgeCapabilities, ForgeCapability, ForgeKind, ForgeProvider, NewComment,
    PullRequestFilter, Remote,
};

use crate::accounts::AccountId;
use crate::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};
use crate::http::{ForgeHttpClient, HttpConfig};

use super::*;

fn remote(url: &str) -> Remote {
    Remote {
        name: "origin".to_owned(),
        url: url.to_owned(),
        forge: Some(ForgeKind::Forgejo),
    }
}

fn provider(config: ForgejoConfig) -> ForgejoProvider {
    let credentials = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let account = AccountId::new(ForgeKind::Forgejo, "codeberg.org", Some("alice"));
    credentials
        .set_token(account.as_str(), SecretToken::new("unit-test-token"))
        .unwrap();
    ForgejoProvider::new(
        config,
        ForgeHttpClient::new(HttpConfig::default()).unwrap(),
        credentials,
        account,
    )
}

#[test]
fn codeberg_and_self_hosted_presets() {
    let p = provider(ForgejoConfig::codeberg());
    assert_eq!(p.config().api_base, CODEBERG_API);
    assert_eq!(
        p.config().api_url("user"),
        "https://codeberg.org/api/v1/user"
    );
    assert_eq!(p.config().auth_scheme, ForgejoAuth::Token);

    let p = provider(ForgejoConfig::for_host("forge.acme.example:8443"));
    assert_eq!(
        p.config().api_url("repos/acme/widget/pulls"),
        "https://forge.acme.example:8443/api/v1/repos/acme/widget/pulls"
    );
    let p = provider(ForgejoConfig::default().with_api_base("http://127.0.0.1:8080/api/v1"));
    assert_eq!(
        p.config().api_url("version"),
        "http://127.0.0.1:8080/api/v1/version"
    );
}

#[test]
fn declares_forgejo_capabilities_and_repo_parsing() {
    let p = provider(ForgejoConfig::codeberg());
    assert_eq!(p.name(), "forgejo");
    assert_eq!(p.kind(), ForgeKind::Forgejo);
    assert_eq!(
        p.capabilities(),
        CapabilitySet::forge(ForgeCapabilities::forgejo())
    );
    assert!(p.supports(&[
        ForgeCapability::PullRequests,
        ForgeCapability::Approvals,
        ForgeCapability::RequestChanges,
        ForgeCapability::CiStatus,
    ]));
    assert!(!p.supports(&[ForgeCapability::ResolveThreads]));
    assert!(!p.supports(&[ForgeCapability::CiLogs]));

    let repo = ForgejoRepo::from_remote(&remote("git@codeberg.org:acme/widget.git")).unwrap();
    assert_eq!(repo.slug(), "acme/widget");
    assert_eq!(repo.api_path("pulls/7"), "repos/acme/widget/pulls/7");
}

#[tokio::test]
async fn unsupported_capability_guards() {
    let p = provider(ForgejoConfig::codeberg());
    let r = remote("https://codeberg.org/acme/widget.git");
    assert!(matches!(
        p.check_logs(&r, 7, "ctx").await,
        Err(CoreError::UnsupportedCapability { .. })
    ));
    assert!(matches!(
        p.post_comment(
            &r,
            7,
            &NewComment {
                body: "hi".to_owned(),
                path: None,
                line: None,
                side: None,
                thread_id: Some("42".to_owned()),
                suggestion: None,
            }
        )
        .await,
        Err(CoreError::UnsupportedCapability { .. })
    ));
    assert!(matches!(
        p.post_comment(
            &r,
            7,
            &NewComment {
                body: "hi".to_owned(),
                path: None,
                line: None,
                side: None,
                thread_id: None,
                suggestion: Some("let x = 2;".to_owned()),
            }
        )
        .await,
        Err(CoreError::UnsupportedCapability { .. })
    ));
    assert_eq!(p.http().cache_stats().entries, 0);
    let _ = PullRequestFilter::default();
}
