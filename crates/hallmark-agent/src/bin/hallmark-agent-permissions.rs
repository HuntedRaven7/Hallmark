//! CLI surface for reviewing per-repo permissions and granting or denying approvals.
//!
//! Usage:
//! ```text
//! hallmark-agent-permissions --config <permissions.json> --audit <audit.json> --status
//! hallmark-agent-permissions --config <permissions.json> --audit <audit.json> --list-approvals
//! hallmark-agent-permissions --config <permissions.json> --audit <audit.json> \
//!     --approve <approval-id> --digest <request-digest> --actor <name>
//! hallmark-agent-permissions --config <permissions.json> --audit <audit.json> \
//!     --grant <repo> <permission> --actor <name>
//! ```

use std::path::PathBuf;
use std::process::ExitCode;

use hallmark_agent::permissions::{PermissionManager, ProtectedAction, protected_action_digest};
use hallmark_agent::schema::Permission;
use hallmark_core::RepoId;

struct Args {
    config: PathBuf,
    audit: PathBuf,
    actor: String,
    status: bool,
    list_approvals: bool,
    approve: Option<String>,
    approve_protected: Option<String>,
    digest: Option<String>,
    deny: Option<String>,
    reason: Option<String>,
    grant: Option<(String, String)>,
    revoke: Option<(String, String)>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut out = Args {
        config: PathBuf::from(".hallmark/permissions.json"),
        audit: PathBuf::from(".hallmark/permission-audit.json"),
        actor: "human".to_owned(),
        status: false,
        list_approvals: false,
        approve: None,
        approve_protected: None,
        digest: None,
        deny: None,
        reason: None,
        grant: None,
        revoke: None,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => out.config = args.next().ok_or("--config requires a path")?.into(),
            "--audit" => out.audit = args.next().ok_or("--audit requires a path")?.into(),
            "--actor" => out.actor = args.next().ok_or("--actor requires a name")?,
            "--status" => out.status = true,
            "--list-approvals" => out.list_approvals = true,
            "--approve" => out.approve = Some(args.next().ok_or("--approve requires an id")?),
            "--approve-protected" => {
                out.approve_protected =
                    Some(args.next().ok_or("--approve-protected requires an id")?);
            }
            "--protected-action" => {
                let repo = args.next().ok_or("--protected-action requires a repo")?;
                let action = args.next().ok_or("--protected-action requires an action")?;
                let digest = protected_action_digest(&RepoId(repo), parse_action(&action)?);
                out.digest = Some(digest);
            }
            "--digest" => out.digest = Some(args.next().ok_or("--digest requires a value")?),
            "--deny" => out.deny = Some(args.next().ok_or("--deny requires an id")?),
            "--reason" => out.reason = Some(args.next().ok_or("--reason requires text")?),
            "--grant" => {
                let repo = args.next().ok_or("--grant requires a repo")?;
                let permission = args.next().ok_or("--grant requires a permission")?;
                out.grant = Some((repo, permission));
            }
            "--revoke" => {
                let repo = args.next().ok_or("--revoke requires a repo")?;
                let permission = args.next().ok_or("--revoke requires a permission")?;
                out.revoke = Some((repo, permission));
            }
            "--help" | "-h" => return Err("help".to_owned()),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(out)
}

fn parse_action(value: &str) -> Result<ProtectedAction, String> {
    match value {
        "push" => Ok(ProtectedAction::Push),
        "merge" => Ok(ProtectedAction::Merge),
        "force_push" => Ok(ProtectedAction::ForcePush),
        "rewrite_published_history" => Ok(ProtectedAction::RewritePublishedHistory),
        "write_main_working_tree" => Ok(ProtectedAction::WriteMainWorkingTree),
        other => Err(format!("unknown protected action {other:?}")),
    }
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(args) => args,
        Err(err) => {
            if err == "help" {
                println!("Hallmark per-repo permission and approval surface (issue #70)");
                println!("Defaults are read-only; all changes are audited.");
                return ExitCode::SUCCESS;
            }
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let manager = match PermissionManager::with_files(&args.config, &args.audit) {
        Ok(manager) => manager,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };

    let mut acted = false;
    if let Some((repo, permission)) = &args.grant {
        match permission.parse::<Permission>() {
            Ok(permission) => {
                if let Err(err) = manager.grant(
                    RepoId(repo.clone()),
                    permission,
                    &args.actor,
                    args.reason.as_deref(),
                ) {
                    eprintln!("{err}");
                    return ExitCode::FAILURE;
                }
                println!("Granted {permission:?} for {repo}");
                acted = true;
            }
            Err(err) => {
                eprintln!("{err}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Some((repo, permission)) = &args.revoke {
        match permission.parse::<Permission>() {
            Ok(permission) => {
                if let Err(err) = manager.revoke(&RepoId(repo.clone()), permission, &args.actor) {
                    eprintln!("{err}");
                    return ExitCode::FAILURE;
                }
                println!("Revoked {permission:?} for {repo}");
                acted = true;
            }
            Err(err) => {
                eprintln!("{err}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Some(id) = &args.approve {
        let digest = args.digest.as_deref().unwrap_or("");
        match manager.approve(id, digest, &args.actor) {
            Ok(ticket) => {
                println!("Approved {ticket}");
                acted = true;
            }
            Err(err) => {
                eprintln!("{err}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Some(id) = &args.approve_protected {
        let digest = args.digest.as_deref().unwrap_or("");
        match manager.approve_protected_action(id, digest, &args.actor) {
            Ok(()) => {
                println!("Approved protected action {id}");
                acted = true;
            }
            Err(err) => {
                eprintln!("{err}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Some(id) = &args.deny {
        match manager.deny(
            id,
            &args.actor,
            args.reason.as_deref().unwrap_or("denied by human"),
        ) {
            Ok(ticket) => {
                println!("Denied {ticket}");
                acted = true;
            }
            Err(err) => {
                eprintln!("{err}");
                return ExitCode::FAILURE;
            }
        }
    }

    if args.status || args.list_approvals || !acted {
        println!("{}", manager.render_ui());
    }
    ExitCode::SUCCESS
}
