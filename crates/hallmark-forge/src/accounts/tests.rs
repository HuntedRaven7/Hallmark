//! Unit tests for account IDs, remote URL parsing and mapping precedence.

use std::sync::Arc;

use hallmark_core::{ForgeKind, Remote};

use super::{
    AccountError, AccountId, AccountInfo, AccountMappingRule, AccountSource, AccountStore,
    Permission, PermissionGrants, PermissionLevel, PermissionOrigin, RemoteIdentity,
    forge_for_host,
};
use crate::credentials::{
    ForgeCredentials, MemoryCredentialStore, NoopCredentialObserver, SecretToken,
};

const ALICE_TOKEN: &str = "gho_alice_unit_example";
const BOB_TOKEN: &str = "gho_bob_unit_example";

fn store() -> AccountStore {
    let creds = ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(NoopCredentialObserver),
    );
    AccountStore::new(Arc::new(creds))
}

fn remote(url: &str, forge: Option<ForgeKind>) -> Remote {
    Remote {
        name: "origin".to_owned(),
        url: url.to_owned(),
        forge,
    }
}

fn account_id(raw: &str) -> AccountId {
    AccountId::parse(raw).unwrap()
}

#[test]
fn account_id_roundtrips_and_rejects_malformed_values() {
    let id = AccountId::new(ForgeKind::GitHub, "GitHub.com", Some("Alice"));
    assert_eq!(id.as_str(), "github/github.com/Alice");
    assert_eq!(id.to_string(), "github/github.com/Alice");
    assert_eq!(id.forge(), ForgeKind::GitHub);
    assert_eq!(id.host(), "github.com");
    assert_eq!(id.login(), Some("Alice"));
    assert_eq!(AccountId::parse(id.as_str()).unwrap(), id);

    let no_login = AccountId::new(ForgeKind::Forgejo, "codeberg.org", None);
    assert_eq!(no_login.as_str(), "forgejo/codeberg.org");
    assert_eq!(no_login.login(), None);
    assert_eq!(AccountId::parse(no_login.as_str()).unwrap(), no_login);

    let with_port = AccountId::new(ForgeKind::Gitea, "git.example.com:8443", Some("bob"));
    assert_eq!(with_port.as_str(), "gitea/git.example.com:8443/bob");

    for bad in [
        "",
        "unknown/github.com/alice",
        "github//alice",
        "github/a/b/c",
        "github/github.com/bad login",
    ] {
        assert!(matches!(
            AccountId::parse(bad),
            Err(AccountError::InvalidAccountId(_))
        ));
    }
    assert_eq!(forge_for_host("GITLAB.COM"), ForgeKind::GitLab);
    assert_eq!(forge_for_host("codeberg.org"), ForgeKind::Forgejo);
    assert_eq!(forge_for_host("gitea.com"), ForgeKind::Gitea);
    assert_eq!(forge_for_host("git.example.com"), ForgeKind::GitHub);
}

#[test]
fn remote_identity_parses_all_common_git_url_forms() {
    let cases = [
        (
            "https://github.com/acme/widget.git",
            "github.com",
            "acme",
            "widget",
            None,
        ),
        (
            "https://alice@github.com/acme/widget",
            "github.com",
            "acme",
            "widget",
            Some("alice"),
        ),
        (
            "https://git@github.com:443/acme/widget.git/",
            "github.com",
            "acme",
            "widget",
            None,
        ),
        (
            "git@github.com:acme/widget.git",
            "github.com",
            "acme",
            "widget",
            None,
        ),
        (
            "alice@github.com:acme/widget.git",
            "github.com",
            "acme",
            "widget",
            Some("alice"),
        ),
        (
            "ssh://git@git.example.com:2222/team/app.git",
            "git.example.com:2222",
            "team",
            "app",
            None,
        ),
        (
            "git://codeberg.org/acme/widget.git",
            "codeberg.org",
            "acme",
            "widget",
            None,
        ),
    ];
    for (url, host, owner, name, user) in cases {
        let identity = RemoteIdentity::parse(url).unwrap_or_else(|| panic!("parse {url}"));
        assert_eq!(identity.host, host, "host for {url}");
        assert_eq!(identity.owner, owner, "owner for {url}");
        assert_eq!(identity.name, name, "name for {url}");
        assert_eq!(identity.user.as_deref(), user, "user for {url}");
    }
    assert_eq!(RemoteIdentity::parse("/home/alice/src/widget"), None);
    assert_eq!(RemoteIdentity::parse("https://github.com/only-owner"), None);
    assert_eq!(
        RemoteIdentity::parse("ftp://github.com/acme/widget.git"),
        None
    );
    assert_eq!(RemoteIdentity::parse(""), None);

    let explicit = remote(
        "https://git.internal.corp/team/app.git",
        Some(ForgeKind::Gitea),
    );
    assert_eq!(
        RemoteIdentity::from_remote(&explicit).unwrap().forge,
        ForgeKind::Gitea
    );
}

#[test]
fn mapping_rules_match_hosts_repos_and_orgs() {
    let identity = RemoteIdentity::parse("https://github.com/acme/widget.git").unwrap();
    let repo = AccountMappingRule::Repo {
        host: "GitHub.COM.".to_owned(),
        repo: "ACME/Widget".to_owned(),
        account: account_id("github/github.com/alice"),
        permissions: None,
    };
    let org = AccountMappingRule::Org {
        host: "github.com".to_owned(),
        org: "acme".to_owned(),
        account: account_id("github/github.com/bob"),
        permissions: None,
    };
    let host = AccountMappingRule::Host {
        host: "github.com".to_owned(),
        account: account_id("github/github.com/carol"),
        permissions: None,
    };
    assert!(repo.matches(&identity));
    assert!(org.matches(&identity));
    assert!(host.matches(&identity));
    assert!(!repo.matches(&RemoteIdentity::parse("https://github.com/acme/other.git").unwrap()));
    assert!(!host.matches(&RemoteIdentity::parse("https://gitlab.com/acme/widget.git").unwrap()));
}

#[tokio::test]
async fn add_remove_and_switch_accounts_keeps_ui_list_secret_free() {
    let accounts = store();
    let alice = account_id("github/github.com/alice");
    let bob = account_id("github/github.com/bob");

    assert!(accounts.list().is_empty());
    accounts
        .add_account(
            alice.clone(),
            SecretToken::new(ALICE_TOKEN),
            AccountSource::DeviceFlow,
            false,
        )
        .await
        .unwrap();
    let added = accounts
        .add_account(
            bob.clone(),
            SecretToken::new(BOB_TOKEN),
            AccountSource::GhConfig,
            true,
        )
        .await
        .unwrap();
    assert_eq!(added.id, bob);
    assert_eq!(added.source, AccountSource::GhConfig);

    let list = accounts.list();
    assert_eq!(list.len(), 2);
    let alice_info = list.iter().find(|i| i.id == alice).unwrap();
    let bob_info = list.iter().find(|i| i.id == bob).unwrap();
    assert!(!alice_info.is_active);
    assert!(bob_info.is_active);
    assert!(alice_info.is_default, "first account is the host default");
    assert!(!bob_info.is_default);
    let serialized = serde_json::to_string(&list).unwrap();
    assert!(serialized.contains("github/github.com/alice"));
    assert!(!serialized.contains(ALICE_TOKEN));
    assert!(!serialized.contains(BOB_TOKEN));
    assert!(!format!("{list:?}").contains(ALICE_TOKEN));

    assert_eq!(accounts.active_account().unwrap().id, bob);
    accounts.set_active(Some(alice.clone())).unwrap();
    assert_eq!(accounts.active_account().unwrap().id, alice);
    accounts.set_default(&bob).unwrap();
    assert!(accounts.account(&bob).unwrap().is_default);
    assert!(!accounts.account(&alice).unwrap().is_default);

    assert!(
        accounts
            .set_active(Some(account_id("github/github.com/stranger")))
            .is_err()
    );
    assert!(accounts.remove_account(&alice).await.unwrap());
    assert!(!accounts.remove_account(&alice).await.unwrap());
    assert_eq!(accounts.list().len(), 1);
    assert_eq!(accounts.active_account().unwrap().id, bob);
    assert_eq!(
        accounts
            .token_for_remote(&remote("https://github.com/acme/widget.git", None))
            .await
            .unwrap()
            .unwrap()
            .1
            .expose(),
        BOB_TOKEN
    );
}

#[tokio::test]
async fn remote_to_account_precedence_and_ambiguity() {
    let accounts = store();
    let alice = account_id("github/github.com/alice");
    let bob = account_id("github/github.com/bob");
    let carol = account_id("github/github.com/carol");
    let dave = account_id("github/github.com/dave");
    for (id, token) in [
        (&alice, ALICE_TOKEN),
        (&bob, BOB_TOKEN),
        (&carol, "gho_carol_unit_example"),
        (&dave, "gho_dave_unit_example"),
    ] {
        accounts
            .add_account(
                (*id).clone(),
                SecretToken::new(token),
                AccountSource::DeviceFlow,
                false,
            )
            .await
            .unwrap();
    }
    // Default for github.com is alice (first added); active is bob.
    accounts.set_active(Some(bob.clone())).unwrap();
    let widget = remote("https://github.com/acme/widget.git", None);
    assert_eq!(accounts.account_for_remote(&widget).unwrap().id, alice);

    // 1. Repo rule beats org/host/default/active.
    accounts
        .select_account_for_repo(&RemoteIdentity::parse(&widget.url).unwrap(), carol.clone())
        .unwrap();
    assert_eq!(accounts.account_for_remote(&widget).unwrap().id, carol);
    assert_eq!(
        accounts
            .token_for_remote(&widget)
            .await
            .unwrap()
            .unwrap()
            .1
            .expose(),
        "gho_carol_unit_example"
    );

    // 2. Org rule beats host/default/active for other repos of that org.
    accounts
        .select_account_for_org("github.com", "acme", dave.clone())
        .unwrap();
    let other = remote("https://github.com/acme/other.git", None);
    assert_eq!(accounts.account_for_remote(&other).unwrap().id, dave);
    // Repo rule still wins for widget.
    assert_eq!(accounts.account_for_remote(&widget).unwrap().id, carol);

    // 3. Host rule beats default/active for other orgs.
    accounts
        .select_account_for_host("github.com", bob.clone())
        .unwrap();
    let unrelated = remote("git@github.com:someone/else.git", None);
    assert_eq!(accounts.account_for_remote(&unrelated).unwrap().id, bob);

    // 4. Removing a referenced account cleans up mappings and restores fallback.
    assert!(accounts.remove_account(&carol).await.unwrap());
    assert!(
        !accounts
            .mappings()
            .iter()
            .any(|rule| rule.account() == &carol)
    );
    assert_eq!(accounts.account_for_remote(&widget).unwrap().id, dave);
}

#[tokio::test]
async fn ambiguous_host_and_url_user_matching() {
    let accounts = store();
    let alice = account_id("github/github.com/alice");
    let bob = account_id("github/github.com/bob");
    accounts
        .add_account(
            alice.clone(),
            SecretToken::new(ALICE_TOKEN),
            AccountSource::GhCli,
            false,
        )
        .await
        .unwrap();
    accounts
        .add_account(
            bob.clone(),
            SecretToken::new(BOB_TOKEN),
            AccountSource::DeviceFlow,
            false,
        )
        .await
        .unwrap();
    accounts.set_active(None).unwrap();

    // Two accounts on github.com, no rule: alice is the host default.
    let normal = remote("https://github.com/acme/widget.git", None);
    assert_eq!(accounts.account_for_remote(&normal).unwrap().id, alice);

    // The URL user can select a specific account on the same host.
    accounts
        .add_account(
            account_id("github/github.acme.com/alice"),
            SecretToken::new("gho_enterprise_example"),
            AccountSource::DeviceFlow,
            false,
        )
        .await
        .unwrap();
    let with_user = remote("https://bob@github.com/acme/widget.git", None);
    assert_eq!(accounts.account_for_remote(&with_user).unwrap().id, bob);
    let without_user = remote("https://github.com/acme/widget.git", None);
    assert_eq!(
        accounts.account_for_remote(&without_user).unwrap().id,
        alice
    );

    // Explicit forge on Remote overrides host inference for account selection.
    let explicit = remote(
        "https://git.corp.local/team/app.git",
        Some(ForgeKind::GitLab),
    );
    accounts
        .add_account(
            account_id("gitlab/git.corp.local/bob"),
            SecretToken::new("glpat_example"),
            AccountSource::Manual,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        accounts.account_for_remote(&explicit).unwrap().id,
        account_id("gitlab/git.corp.local/bob")
    );

    // Local paths never map to an account.
    assert_eq!(
        accounts.account_for_remote(&remote("/tmp/widget", None)),
        None
    );
    assert_eq!(
        accounts
            .token_for_remote(&remote("/tmp/widget", None))
            .await
            .unwrap(),
        None
    );

    accounts.sign_out().await.unwrap();
    assert!(accounts.list().is_empty());
    assert!(accounts.mappings().is_empty());
}

#[tokio::test]
async fn least_privilege_defaults_and_explicit_overrides() {
    let accounts = store();
    let alice = account_id("github/github.com/alice");
    let bob = account_id("gitlab/gitlab.com/bob");
    accounts
        .add_account(
            alice.clone(),
            SecretToken::new(ALICE_TOKEN),
            AccountSource::Manual,
            false,
        )
        .await
        .unwrap();
    accounts
        .add_account(
            bob.clone(),
            SecretToken::new(BOB_TOKEN),
            AccountSource::Manual,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        accounts.account_permissions(&alice),
        PermissionGrants::least_privilege()
    );
    assert_eq!(
        accounts.forge_permissions(ForgeKind::GitLab),
        PermissionGrants::least_privilege()
    );
    assert_eq!(accounts.permission_rows()[0].summary, "read-only review");
    for row in accounts.forge_permission_rows() {
        assert_eq!(row.summary, "read-only review");
    }

    accounts
        .set_account_permissions(&alice, PermissionLevel::Comment)
        .unwrap();
    assert!(
        accounts
            .account_permissions(&alice)
            .allows(Permission::Comment)
    );
    assert!(
        !accounts
            .account_permissions(&alice)
            .allows(Permission::Approve)
    );
    assert_eq!(
        accounts.permission_rows()[0].origin,
        PermissionOrigin::Account
    );
    assert_eq!(accounts.permission_rows()[0].summary, "review + comment");

    accounts.set_forge_permissions(ForgeKind::GitLab, PermissionLevel::Approve);
    assert!(
        accounts
            .account_permissions(&bob)
            .allows(Permission::Approve)
    );
    assert!(!accounts.account_permissions(&bob).allows(Permission::Push));
    assert_eq!(
        accounts.forge_permission_rows()[1].summary,
        "review + comment + approve"
    );

    accounts
        .set_account_permission_flags(
            &alice,
            PermissionGrants {
                read: true,
                comment: true,
                approve: true,
                push: true,
            },
        )
        .unwrap();
    assert_eq!(
        accounts.account_permissions(&alice).summary(),
        "review + comment + approve + push"
    );
}

#[tokio::test]
async fn remote_scoped_rules_and_permission_overrides() {
    let accounts = store();
    let alice = account_id("github/github.com/alice");
    let bob = account_id("github/github.com/bob");
    accounts
        .add_account(
            alice.clone(),
            SecretToken::new(ALICE_TOKEN),
            AccountSource::Manual,
            false,
        )
        .await
        .unwrap();
    accounts
        .add_account(
            bob.clone(),
            SecretToken::new(BOB_TOKEN),
            AccountSource::Manual,
            false,
        )
        .await
        .unwrap();
    let url = "https://github.com/acme/widget.git";
    let target = remote("https://github.com/acme/widget.git", None);

    accounts
        .select_account_for_remote(url, bob.clone(), Some(PermissionLevel::Approve))
        .unwrap();
    assert_eq!(accounts.account_for_remote(&target).unwrap().id, bob);
    let (info, grants, origin) = accounts.permission_details_for_remote(&target).unwrap();
    assert_eq!(info.id, bob);
    assert!(grants.allows(Permission::Approve));
    assert_eq!(origin, PermissionOrigin::Rule);
    assert!(
        accounts
            .check_permission(&target, Permission::Approve)
            .is_ok()
    );
    assert!(matches!(
        accounts.check_permission(&target, Permission::Push),
        Err(AccountError::PermissionDenied { .. })
    ));

    // A Remote rule overrides a Repo rule and can be serialized/deserialized.
    accounts
        .select_account_for_repo(&RemoteIdentity::parse(url).unwrap(), alice.clone())
        .unwrap();
    assert_eq!(accounts.account_for_remote(&target).unwrap().id, bob);
    let json = serde_json::to_string(&accounts.mappings()).unwrap();
    let rules: Vec<AccountMappingRule> = serde_json::from_str(&json).unwrap();
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0].permissions(), Some(PermissionLevel::Approve));

    // Legacy rules without a permissions field still deserialize.
    let legacy: AccountMappingRule = serde_json::from_str(
        r#"{"scope":"host","host":"github.com","account":"github/github.com/alice"}"#,
    )
    .unwrap();
    assert_eq!(legacy.permissions(), None);

    // Explicit account/forge overrides apply when no rule permission is set.
    accounts
        .select_account_for_remote(url, bob.clone(), None)
        .unwrap();
    accounts
        .set_account_permissions(&bob, PermissionLevel::Comment)
        .unwrap();
    assert_eq!(
        accounts.permissions_for_remote(&target),
        Some(PermissionLevel::Comment.grants())
    );
    assert_eq!(
        accounts.permission_details_for_remote(&target).unwrap().2,
        PermissionOrigin::Account
    );

    // Least-privilege capable selection chooses the narrowest eligible account.
    let carol = account_id("github/github.com/carol");
    accounts
        .add_account(
            carol.clone(),
            SecretToken::new("gho_carol_unit_example"),
            AccountSource::Manual,
            false,
        )
        .await
        .unwrap();
    accounts
        .set_account_permissions(&carol, PermissionLevel::Approve)
        .unwrap();
    let comment_remote = remote("https://github.com/other/project.git", None);
    accounts.set_active(Some(alice.clone())).unwrap();
    assert_eq!(
        accounts
            .account_for_remote_with_permission(&comment_remote, Permission::Approve)
            .unwrap()
            .0
            .id,
        carol
    );
    assert_eq!(
        accounts.account_for_remote_with_permission(&comment_remote, Permission::Push),
        None
    );
}

#[test]
fn account_info_is_serializable() {
    let info = AccountInfo {
        id: account_id("github/github.com/alice"),
        forge: ForgeKind::GitHub,
        host: "github.com".to_owned(),
        login: Some("alice".to_owned()),
        source: AccountSource::DeviceFlow,
        is_active: true,
        is_default: true,
    };
    let json = serde_json::to_string(&info).unwrap();
    let back: AccountInfo = serde_json::from_str(&json).unwrap();
    assert_eq!(info, back);
}
