//! Standalone MCP stdio server backed by an optional review snapshot fixture.

#![forbid(unsafe_code)]

use std::sync::Arc;

use hallmark_agent::{
    AgentServer, ApprovalStore, InMemoryPermissionStore, InMemoryReviewContext, ReviewSnapshot,
    schema::Permission,
};

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("hallmark-agent-mcp: {err}");
        std::process::exit(1);
    }
}

async fn run() -> hallmark_agent::Result<()> {
    let mut fixture: Option<String> = None;
    let mut allowed: Vec<Permission> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--fixture" => {
                fixture = Some(args.next().ok_or_else(|| {
                    hallmark_agent::AgentError::InvalidRequest("--fixture needs a path".to_owned())
                })?);
            }
            "--allow" => {
                let value = args.next().ok_or_else(|| {
                    hallmark_agent::AgentError::InvalidRequest(
                        "--allow needs a permission".to_owned(),
                    )
                })?;
                for name in value.split(',') {
                    allowed.push(
                        name.parse::<Permission>()
                            .map_err(hallmark_agent::AgentError::InvalidRequest)?,
                    );
                }
            }
            "--help" => {
                println!(
                    "usage: hallmark-agent-mcp [--fixture <snapshot.json>] [--allow <permission[,...]>]"
                );
                return Ok(());
            }
            other => {
                return Err(hallmark_agent::AgentError::InvalidRequest(format!(
                    "unknown argument: {other}"
                )));
            }
        }
    }

    let snapshot = match fixture {
        Some(path) => {
            let text = std::fs::read_to_string(&path).map_err(|e| {
                hallmark_agent::AgentError::InvalidRequest(format!("cannot read fixture: {e}"))
            })?;
            ReviewSnapshot::from_json(&text)?
        }
        None => ReviewSnapshot::default(),
    };
    let permissions = InMemoryPermissionStore::new();
    if !allowed.is_empty() {
        for repo in &snapshot.repos {
            for permission in &allowed {
                permissions.grant(repo.id.clone(), *permission);
            }
        }
    }
    let server = AgentServer::new(InMemoryReviewContext::new(snapshot))
        .with_permissions(Arc::new(permissions))
        .with_approvals(Arc::new(ApprovalStore::new()));
    server.serve_stdio().await
}
