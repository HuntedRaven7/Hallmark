//! Unit tests for OAuth scopes, device-flow helpers and read-only `gh` parsing.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::device_flow::{DeviceFlowConfig, form_encode};
use super::gh_import::{
    FnGhCliRunner, GhCliOutput, GhCliRunner, GhImportError, GhImporter, parse_gh_auth_status,
    parse_gh_hosts_yaml,
};
use super::scopes::{GitHubScope, ScopeProfile, ScopeRequest};
use crate::credentials::{ForgeCredentials, MemoryCredentialStore};

const EXAMPLE_TOKEN: &str = "gho_unit_example_never_real";

#[test]
fn default_scope_profile_is_minimal_and_showable() {
    let request = ScopeRequest::default();
    assert_eq!(
        request.scopes,
        vec![GitHubScope::ReadUser, GitHubScope::Repo]
    );
    assert_eq!(request.as_space_delimited(), "read:user repo");
    let items = request.consent_items();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].scope, "read:user");
    assert_eq!(items[1].scope, "repo");
    assert!(items[0].description.contains("username"));
    assert!(items[1].description.contains("private"));
    assert!(!format!("{items:?}").contains("client_secret"));

    let public = ScopeProfile::PublicOnly.request();
    assert_eq!(public.as_space_delimited(), "read:user public_repo");
    let with_orgs = ScopeProfile::ReviewWithOrgs.request();
    assert_eq!(with_orgs.as_space_delimited(), "read:user repo read:org");

    // Parsing server scopes never elevates permissions.
    let parsed = ScopeRequest::from_server_scopes("'gist', repo, read:user, admin:org");
    assert_eq!(parsed, vec![GitHubScope::Repo, GitHubScope::ReadUser]);
}

#[test]
fn device_flow_config_has_no_client_secret_and_validates_inputs() {
    let config = DeviceFlowConfig::for_host("github.com", "public_client_id");
    assert_eq!(
        config.device_code_url,
        super::device_flow::DEFAULT_DEVICE_CODE_URL
    );
    assert_eq!(config.token_url, super::device_flow::DEFAULT_TOKEN_URL);
    assert_eq!(config.api_base_url, super::device_flow::DEFAULT_API_URL);
    assert!(config.validate().is_ok());

    let enterprise = DeviceFlowConfig::for_host("github.acme.com", "public_client_id");
    assert_eq!(
        enterprise.device_code_url,
        "https://github.acme.com/login/device/code"
    );
    assert_eq!(
        enterprise.token_url,
        "https://github.acme.com/login/oauth/access_token"
    );
    assert_eq!(enterprise.api_base_url, "https://github.acme.com/api/v3");

    let mut invalid = config.clone();
    invalid.client_id.clear();
    assert!(invalid.validate().is_err());
    invalid.client_id = "with space".to_owned();
    assert!(invalid.validate().is_err());
    invalid.client_id = "public_client_id".to_owned();
    invalid.device_code_url = "ftp://example.com/code".to_owned();
    assert!(invalid.validate().is_err());
    let mut empty_scopes = config.clone();
    empty_scopes.scopes = ScopeRequest::new([]);
    assert!(empty_scopes.validate().is_err());
    let mut zero_timeout = config;
    zero_timeout.poll_timeout = Duration::ZERO;
    assert!(zero_timeout.validate().is_err());
}

#[test]
fn form_encoding_escapes_scopes_and_device_grant_type() {
    let body = form_encode(&[
        ("client_id", "Iv1.abc+123"),
        ("scope", "read:user repo"),
        ("grant_type", super::device_flow::DEVICE_GRANT_TYPE),
    ]);
    assert!(body.contains("client_id=Iv1.abc%2B123"));
    assert!(body.contains("scope=read%3Auser+repo"));
    assert!(body.contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code"));
}

#[test]
fn hosts_yaml_parser_reads_host_scoped_tokens_only() {
    let yaml = r#"
# gh configuration, read-only
github.com:
    oauth_token: gho_alice_secret # inline comment
    git_protocol: https
    user: alice
    scopes:
        - repo
        - read:org
enterprise.example.com:
    user: "bob"
    oauth_token: 'gho_bob_secret'
    scopes:
        - read:user
other.example.com:
    git_protocol: ssh
    user: carol
"#;
    let hosts = parse_gh_hosts_yaml(yaml).unwrap();
    assert_eq!(hosts.len(), 3);
    assert_eq!(hosts[0].host, "enterprise.example.com");
    assert_eq!(
        hosts[0].oauth_token.as_ref().unwrap().expose(),
        "gho_bob_secret"
    );
    assert_eq!(hosts[0].user.as_deref(), Some("bob"));
    assert_eq!(hosts[0].scopes, vec!["read:user"]);

    assert_eq!(hosts[1].host, "github.com");
    assert_eq!(
        hosts[1].oauth_token.as_ref().unwrap().expose(),
        "gho_alice_secret"
    );
    assert_eq!(hosts[1].user.as_deref(), Some("alice"));
    assert_eq!(hosts[1].scopes, vec!["repo", "read:org"]);
    assert!(hosts[2].oauth_token.is_none());
    assert!(!format!("{hosts:?}").contains("gho_alice_secret"));
    assert!(!format!("{hosts:?}").contains("gho_bob_secret"));

    assert!(matches!(
        parse_gh_hosts_yaml("not a mapping"),
        Err(GhImportError::ConfigParse { line: 1 })
    ));
}

#[test]
fn gh_auth_status_parser_extracts_hosts_logins_and_scopes() {
    let status = "\x1b[32mgithub.com\x1b[0m\n  ✓ Logged in to github.com account HuntedRaven7 (keyring)\n  - Active account: true\n  - Token: gho_********\n  - Token scopes: 'gist', 'read:org', 'repo', 'workflow'\nenterprise.example.com\n  ✓ Logged in to enterprise.example.com account bob (keyring)\n  - Token scopes: 'read:user'\n";
    let entries = parse_gh_auth_status(status);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].host, "github.com");
    assert_eq!(entries[0].login.as_deref(), Some("HuntedRaven7"));
    assert_eq!(
        entries[0].scopes,
        vec!["gist", "read:org", "repo", "workflow"]
    );
    assert_eq!(entries[1].host, "enterprise.example.com");
    assert_eq!(entries[1].login.as_deref(), Some("bob"));
    assert_eq!(entries[1].scopes, vec!["read:user"]);
}

#[test]
fn gh_cli_allowlist_rejects_mutating_commands() {
    let runner = FnGhCliRunner::new(|_| {
        Ok(GhCliOutput {
            stdout: String::new(),
            ..GhCliOutput::default()
        })
    });
    assert!(runner.run(&["auth".into(), "status".into()]).is_ok());
    assert!(
        runner
            .run(&[
                "auth".into(),
                "token".into(),
                "--hostname".into(),
                "github.com".into()
            ])
            .is_ok()
    );
    for forbidden in [
        vec!["auth", "login"],
        vec!["auth", "logout"],
        vec!["auth", "refresh"],
        vec!["auth", "set", "user", "bob"],
        vec!["config", "set", "git_protocol", "ssh"],
        vec!["auth", "token", "--hostname", "-evil"],
    ] {
        let args: Vec<String> = forbidden.into_iter().map(str::to_owned).collect();
        assert!(matches!(
            runner.run(&args),
            Err(GhImportError::UnsafeCommand)
        ));
    }
}

#[tokio::test]
async fn gh_importer_prefers_config_and_falls_back_to_read_only_cli() {
    let calls = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let sink = Arc::clone(&calls);
    let runner = FnGhCliRunner::new(move |args| {
        sink.lock().unwrap().push(args.to_vec());
        Ok(match args[1].as_str() {
            "status" => GhCliOutput {
                stdout: "github.com\n  ✓ Logged in to github.com account cli-user (keyring)\n  - Token scopes: 'repo'\n"
                    .to_owned(),
                ..GhCliOutput::default()
            },
            "token" => GhCliOutput {
                stdout: format!("{EXAMPLE_TOKEN}\n"),
                ..GhCliOutput::default()
            },
            _ => unreachable!("allowlist rejects other commands"),
        })
    });

    // Config path is authoritative when it contains tokens.
    let dir = std::env::temp_dir().join(format!("hallmark-gh-unit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("hosts.yml");
    std::fs::write(
        &config,
        "github.com:\n    oauth_token: gho_from_config\n    user: config-user\n    scopes:\n        - repo\n",
    )
    .unwrap();
    let importer = GhImporter::system()
        .with_config_path(&config)
        .with_runner(Arc::new(runner));
    let candidates = importer.discover().unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].login.as_deref(), Some("config-user"));
    assert_eq!(candidates[0].token.expose(), "gho_from_config");
    assert_eq!(
        candidates[0].account_id().as_str(),
        "github/github.com/config-user"
    );
    assert!(
        calls.lock().unwrap().is_empty(),
        "CLI must not run when config has tokens"
    );
    let preview = importer.preview().unwrap();
    let json = serde_json::to_string(&preview).unwrap();
    assert!(json.contains("config-user"));
    assert!(!json.contains("gho_from_config"));
    assert!(!format!("{candidates:?}").contains("gho_from_config"));

    // Missing config: fall back to read-only CLI.
    let missing = dir.join("missing.yml");
    let cli_importer = GhImporter::system().with_config_path(&missing)
        .with_runner(Arc::new(FnGhCliRunner::new(|args| {
            Ok(match args[1].as_str() {
                "status" => GhCliOutput {
                    stdout: "github.com\n  ✓ Logged in to github.com account cli-user (keyring)\n  - Token scopes: 'repo', 'read:org'\n".to_owned(),
                    ..GhCliOutput::default()
                },
                "token" => GhCliOutput {
                    stdout: format!("{EXAMPLE_TOKEN}\n"),
                    ..GhCliOutput::default()
                },
                _ => unreachable!(),
            })
        })));
    let creds = ForgeCredentials::new(
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(crate::credentials::NoopCredentialObserver),
    );
    let imported = cli_importer.import_async(&creds).await.unwrap();
    assert_eq!(imported.len(), 1);
    assert_eq!(imported[0].login.as_deref(), Some("cli-user"));
    assert_eq!(imported[0].scopes, vec!["repo", "read:org"]);
    assert_eq!(
        creds
            .token("github/github.com/cli-user")
            .unwrap()
            .unwrap()
            .expose(),
        EXAMPLE_TOKEN
    );
    let accounts = creds.store().accounts();
    assert_eq!(accounts, vec!["github/github.com/cli-user"]);
    assert!(!format!("{imported:?}").contains(EXAMPLE_TOKEN));

    let _ = std::fs::remove_dir_all(&dir);
}
