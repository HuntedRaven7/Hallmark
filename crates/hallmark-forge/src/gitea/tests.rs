//! Unit tests for Gitea configuration, capability profile and Forgejo differences.

use std::sync::Arc;

use hallmark_core::{
    CapabilitySet, CoreError, ForgeCapabilities, ForgeCapability, ForgeKind, ForgeProvider,
    NewComment, Remote,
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
        forge: Some(ForgeKind::Gitea),
    }
}

fn provider(config: GiteaConfig) -> GiteaProvider {
    let credentials = Arc::new(ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    ));
    let account = AccountId::new(ForgeKind::Gitea, "gitea.com", Some("alice"));
    credentials
        .set_token(account.as_str(), SecretToken::new("unit-test-token"))
        .unwrap();
    GiteaProvider::new(
        config,
        ForgeHttpClient::new(HttpConfig::default()).unwrap(),
        credentials,
        account,
    )
}

#[test]
fn gitea_cloud_and_self_hosted_presets() {
    let p = provider(GiteaConfig::gitea_com());
    assert_eq!(p.config().api_base, GITEA_COM_API);
    assert_eq!(p.config().api_url("user"), "https://gitea.com/api/v1/user");

    let p = provider(GiteaConfig::for_host("git.acme.example:3000"));
    assert_eq!(
        p.config().api_url("repos/acme/widget/pulls"),
        "https://git.acme.example:3000/api/v1/repos/acme/widget/pulls"
    );
    let p = provider(
        GiteaConfig::default()
            .with_api_base("http://127.0.0.1:3000/api/v1")
            .with_auth_scheme(GiteaAuth::Bearer),
    );
    assert_eq!(p.config().auth_scheme, GiteaAuth::Bearer);
}

#[test]
fn declares_gitea_capabilities_and_isolates_differences_from_forgejo() {
    let p = provider(GiteaConfig::gitea_com());
    assert_eq!(p.name(), "gitea");
    assert_eq!(p.kind(), ForgeKind::Gitea);
    assert_eq!(
        p.capabilities(),
        CapabilitySet::forge(ForgeCapabilities::gitea())
    );
    assert_eq!(
        ForgeCapabilities::gitea(),
        ForgeCapabilities::forgejo(),
        "Gitea and Forgejo share the conservative baseline"
    );
    assert!(p.supports(&[
        ForgeCapability::PullRequests,
        ForgeCapability::InlineComments,
        ForgeCapability::Approvals,
        ForgeCapability::RequestChanges,
        ForgeCapability::CiStatus,
    ]));
    assert!(!p.supports(&[ForgeCapability::CiLogs]));
    assert!(!p.supports(&[ForgeCapability::Graphql]));

    let repo = GiteaRepo::from_remote(&remote("https://gitea.com/acme/widget.git")).unwrap();
    assert_eq!(repo.slug(), "acme/widget");
    assert_eq!(
        repo.api_path("statuses/abc123"),
        "repos/acme/widget/statuses/abc123"
    );
}

#[tokio::test]
async fn guard_rejects_unsupported_capabilities() {
    let p = provider(GiteaConfig::gitea_com());
    let r = remote("https://gitea.com/acme/widget.git");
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
                path: Some("src/lib.rs".to_owned()),
                line: Some(3),
                side: None,
                thread_id: None,
                suggestion: Some("let x = 2;".to_owned()),
            }
        )
        .await,
        Err(CoreError::UnsupportedCapability { .. })
    ));
    // Approvals and RequestChanges are supported by the conservative baseline.
    assert!(p.supports(&[ForgeCapability::Approvals, ForgeCapability::RequestChanges]));
}
