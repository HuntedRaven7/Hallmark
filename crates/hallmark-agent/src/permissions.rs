//! Per-repo permissions, human approval gates and audit log for issue #70.
//!
//! Defaults are read-only: no repository grants any mutating permission until a person
//! changes its policy. Every mutation requires both a per-repo grant and a single-use
//! human approval bound to the exact canonical request bytes. Hallmark never pushes,
//! merges or force-pushes for an agent: [`ProtectedAction`]s require a separate explicit
//! human approval even when all MCP permissions are granted.
//!
//! This module builds on [`crate::approval`] and plugs directly into
//! [`crate::mcp::AgentServer`] via `with_permissions` / `with_gate` / `with_approvals`,
//! providing both a UI surface ([`PermissionManager::render_ui`]) and a CLI surface
//! (`hallmark-agent-permissions`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hallmark_core::RepoId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use crate::approval::{
    ApprovalDecision, ApprovalGate, ApprovalRequest, ApprovalStore, PermissionStore,
    RequireHumanApproval, canonical_arguments, request_digest,
};
use crate::mcp::AgentServer;
use crate::schema::Permission;

/// Errors from permission policy, approval and audit operations.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum PermissionError {
    #[error("unknown approval id")]
    UnknownApproval(String),
    #[error("approval is not pending")]
    ApprovalNotPending(String),
    #[error("approval digest or arguments do not match the request")]
    ApprovalMismatch,
    #[error("permission '{0}' is not granted for repository '{1}'")]
    PermissionDenied(String, String),
    #[error("protected action '{0}' requires explicit human approval")]
    ProtectedActionDenied(String),
    #[error("I/O error: {0}")]
    Io(String),
    #[error("permission config error: {0}")]
    Config(String),
}

pub type Result<T> = std::result::Result<T, PermissionError>;

/// Actions an agent may never perform without a separate explicit human approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtectedAction {
    Push,
    Merge,
    ForcePush,
    RewritePublishedHistory,
    WriteMainWorkingTree,
}

impl ProtectedAction {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::Merge => "merge",
            Self::ForcePush => "force_push",
            Self::RewritePublishedHistory => "rewrite_published_history",
            Self::WriteMainWorkingTree => "write_main_working_tree",
        }
    }

    /// Stable tool name used in approval requests for this action.
    #[must_use]
    pub fn approval_tool(self) -> String {
        format!("hallmark.action.{}", self.as_str())
    }
}

/// Kind of decision or permission change recorded in the audit log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditEvent {
    PermissionGranted,
    PermissionRevoked,
    PolicyChanged,
    ApprovalRequested,
    ApprovalGranted,
    ApprovalDenied,
    MutationExecuted,
    MutationBlocked,
    ProtectedActionRequested,
    ProtectedActionApproved,
    ProtectedActionExecuted,
    ProtectedActionBlocked,
}

impl AuditEvent {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PermissionGranted => "permission_granted",
            Self::PermissionRevoked => "permission_revoked",
            Self::PolicyChanged => "policy_changed",
            Self::ApprovalRequested => "approval_requested",
            Self::ApprovalGranted => "approval_granted",
            Self::ApprovalDenied => "approval_denied",
            Self::MutationExecuted => "mutation_executed",
            Self::MutationBlocked => "mutation_blocked",
            Self::ProtectedActionRequested => "protected_action_requested",
            Self::ProtectedActionApproved => "protected_action_approved",
            Self::ProtectedActionExecuted => "protected_action_executed",
            Self::ProtectedActionBlocked => "protected_action_blocked",
        }
    }
}

/// One append-only audit record. Never contains credentials or secret values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditEntry {
    pub seq: u64,
    pub at: i64,
    pub event: AuditEvent,
    pub repo: Option<RepoId>,
    pub actor: String,
    pub tool: Option<String>,
    pub permission: Option<Permission>,
    pub approval_id: Option<String>,
    pub request_digest: Option<String>,
    pub outcome: String,
    pub reason: Option<String>,
}

/// Append-only audit log of permission changes and approval decisions.
#[derive(Debug, Default)]
pub struct AuditLog {
    entries: Mutex<Vec<AuditEntry>>,
}

impl AuditLog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one entry and return its 1-based sequence number.
    pub fn record(&self, mut entry: AuditEntry) -> u64 {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seq = entries.len() as u64 + 1;
        entry.seq = seq;
        if entry.at == 0 {
            entry.at = now_secs();
        }
        entries.push(entry);
        seq
    }

    /// Convenience constructor for a record with an automatic timestamp and sequence.
    #[must_use]
    pub fn entry(
        event: AuditEvent,
        actor: impl Into<String>,
        outcome: impl Into<String>,
    ) -> AuditEntry {
        AuditEntry {
            seq: 0,
            at: now_secs(),
            event,
            repo: None,
            actor: actor.into(),
            tool: None,
            permission: None,
            approval_id: None,
            request_digest: None,
            outcome: outcome.into(),
            reason: None,
        }
    }

    #[must_use]
    pub fn entries(&self) -> Vec<AuditEntry> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn for_repo(&self, repo: &RepoId) -> Vec<AuditEntry> {
        self.entries()
            .into_iter()
            .filter(|entry| entry.repo.as_ref() == Some(repo))
            .collect()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn save_json(&self, path: &Path) -> Result<()> {
        let text = serde_json::to_string_pretty(&self.entries())
            .map_err(|e| PermissionError::Config(e.to_string()))?;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| PermissionError::Io(e.to_string()))?;
        std::fs::write(path, text).map_err(|e| PermissionError::Io(e.to_string()))
    }

    pub fn load_json(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| PermissionError::Io(e.to_string()))?;
        let entries: Vec<AuditEntry> =
            serde_json::from_str(&text).map_err(|e| PermissionError::Config(e.to_string()))?;
        let log = Self::default();
        {
            let mut target = log
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *target = entries;
        }
        Ok(log)
    }
}

/// Per-repository permission rules. Least privilege by default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RepoRules {
    /// Explicitly granted MCP permissions; empty by default.
    pub grants: BTreeSet<Permission>,
    /// Whether a human must approve each individual mutation (always true in production).
    pub require_approval: bool,
    /// Explicit one-time approvals for protected actions (push/merge/force-push).
    #[serde(default)]
    pub approved_protected_actions: BTreeSet<ProtectedAction>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

impl RepoRules {
    /// Fresh read-only policy with human approval required.
    #[must_use]
    pub fn read_only() -> Self {
        Self {
            grants: BTreeSet::new(),
            require_approval: true,
            approved_protected_actions: BTreeSet::new(),
            updated_at: None,
        }
    }

    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.grants.is_empty() && self.approved_protected_actions.is_empty()
    }
}

/// Persisted per-repo permission configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionConfig {
    pub repos: BTreeMap<RepoId, RepoRules>,
}

impl PermissionConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| PermissionError::Io(e.to_string()))?;
        serde_json::from_str(&text).map_err(|e| PermissionError::Config(e.to_string()))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| PermissionError::Config(e.to_string()))?;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| PermissionError::Io(e.to_string()))?;
        std::fs::write(path, text).map_err(|e| PermissionError::Io(e.to_string()))
    }
}

/// Per-repo permission store with audited grants and read-only defaults.
#[derive(Debug)]
pub struct PolicyPermissionStore {
    config: Mutex<PermissionConfig>,
    config_path: Option<PathBuf>,
    audit: Arc<AuditLog>,
}

impl PolicyPermissionStore {
    #[must_use]
    pub fn new(audit: Arc<AuditLog>) -> Self {
        Self {
            config: Mutex::new(PermissionConfig::default()),
            config_path: None,
            audit,
        }
    }

    pub fn with_config(audit: Arc<AuditLog>, path: &Path) -> Result<Self> {
        let config = if path.exists() {
            PermissionConfig::load(path)?
        } else {
            PermissionConfig::default()
        };
        Ok(Self {
            config: Mutex::new(config),
            config_path: Some(path.to_path_buf()),
            audit,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PermissionConfig> {
        self.config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Grant `permission` in `repo`, recording the change in the audit log.
    pub fn grant(
        &self,
        repo: RepoId,
        permission: Permission,
        actor: &str,
        reason: Option<&str>,
    ) -> Result<()> {
        {
            let mut config = self.lock();
            let rules = config
                .repos
                .entry(repo.clone())
                .or_insert_with(RepoRules::read_only);
            rules.grants.insert(permission);
            rules.require_approval = true;
            rules.updated_at = Some(now_secs());
        }
        self.persist()?;
        let mut entry = AuditLog::entry(AuditEvent::PermissionGranted, actor, "granted");
        entry.repo = Some(repo);
        entry.permission = Some(permission);
        entry.reason = reason.map(str::to_owned);
        self.audit.record(entry);
        Ok(())
    }

    /// Revoke `permission` in `repo`, recording the change in the audit log.
    pub fn revoke(&self, repo: &RepoId, permission: Permission, actor: &str) -> Result<()> {
        {
            let mut config = self.lock();
            if let Some(rules) = config.repos.get_mut(repo) {
                rules.grants.remove(&permission);
                rules.updated_at = Some(now_secs());
            }
        }
        self.persist()?;
        let mut entry = AuditLog::entry(AuditEvent::PermissionRevoked, actor, "revoked");
        entry.repo = Some(repo.clone());
        entry.permission = Some(permission);
        self.audit.record(entry);
        Ok(())
    }

    /// Replace all rules for `repo` with a read-only policy.
    pub fn reset_repo(&self, repo: &RepoId, actor: &str) -> Result<()> {
        self.lock()
            .repos
            .insert(repo.clone(), RepoRules::read_only());
        self.persist()?;
        let mut entry = AuditLog::entry(AuditEvent::PolicyChanged, actor, "reset to read-only");
        entry.repo = Some(repo.clone());
        self.audit.record(entry);
        Ok(())
    }

    fn persist(&self) -> Result<()> {
        if let Some(path) = &self.config_path {
            self.snapshot().save(path)?;
        }
        Ok(())
    }

    #[must_use]
    pub fn rules_for(&self, repo: &RepoId) -> RepoRules {
        self.lock()
            .repos
            .get(repo)
            .cloned()
            .unwrap_or_else(RepoRules::read_only)
    }

    #[must_use]
    pub fn snapshot(&self) -> PermissionConfig {
        self.lock().clone()
    }

    /// Text rendering for the UI/CLI permission review surface.
    #[must_use]
    pub fn render_policy(&self) -> String {
        let config = self.snapshot();
        if config.repos.is_empty() {
            return "Permissions: read-only by default (no repo grants)".to_owned();
        }
        let mut lines = vec!["Per-repo permissions:".to_owned()];
        for (repo, rules) in &config.repos {
            let grants = if rules.grants.is_empty() {
                "none (read-only)".to_owned()
            } else {
                rules
                    .grants
                    .iter()
                    .map(|p| p.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            lines.push(format!("  {}: {grants} · human approval required", repo.0));
        }
        lines.join("\n")
    }
}

impl PermissionStore for PolicyPermissionStore {
    fn allows(&self, repo: &RepoId, permission: Permission) -> bool {
        self.rules_for(repo).grants.contains(&permission)
    }
}

/// Current state of one approval request as shown in the UI/CLI surface.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Granted,
    Denied,
}

/// Human-readable approval ticket bound to an exact canonical request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalTicket {
    pub approval_id: String,
    pub tool: String,
    pub repo: RepoId,
    pub permission: Permission,
    pub request_digest: String,
    pub arguments: Value,
    pub status: ApprovalStatus,
    pub created_at: i64,
    pub decided_at: Option<i64>,
    pub actor: Option<String>,
    pub reason: Option<String>,
}

impl ApprovalTicket {
    #[must_use]
    pub fn from_request(request: &ApprovalRequest, approval_id: String) -> Self {
        Self {
            approval_id,
            tool: request.tool.clone(),
            repo: request.repo.clone(),
            permission: request.permission,
            request_digest: request.request_digest.clone(),
            arguments: request.arguments.clone(),
            status: ApprovalStatus::Pending,
            created_at: now_secs(),
            decided_at: None,
            actor: None,
            reason: None,
        }
    }
}

/// An [`ApprovalGate`] that records tickets and audit entries for every decision.
#[derive(Debug)]
pub struct AuditedApprovalGate {
    inner: Arc<dyn ApprovalGate>,
    approvals: Arc<ApprovalStore>,
    audit: Arc<AuditLog>,
    tickets: Mutex<BTreeMap<String, ApprovalTicket>>,
}

impl AuditedApprovalGate {
    #[must_use]
    pub fn new(approvals: Arc<ApprovalStore>, audit: Arc<AuditLog>) -> Self {
        Self {
            inner: Arc::new(RequireHumanApproval),
            approvals,
            audit,
            tickets: Mutex::new(BTreeMap::new()),
        }
    }

    #[must_use]
    pub fn with_inner(
        inner: Arc<dyn ApprovalGate>,
        approvals: Arc<ApprovalStore>,
        audit: Arc<AuditLog>,
    ) -> Self {
        Self {
            inner,
            approvals,
            audit,
            tickets: Mutex::new(BTreeMap::new()),
        }
    }

    fn tickets(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, ApprovalTicket>> {
        self.tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Approve a pending request by id and exact digest (single-use, human action).
    pub fn grant(&self, approval_id: &str, digest: &str, actor: &str) -> Result<ApprovalTicket> {
        let mut tickets = self.tickets();
        let ticket = tickets
            .get_mut(approval_id)
            .ok_or_else(|| PermissionError::UnknownApproval(approval_id.to_owned()))?;
        if ticket.status != ApprovalStatus::Pending {
            return Err(PermissionError::ApprovalNotPending(approval_id.to_owned()));
        }
        if ticket.request_digest != digest {
            return Err(PermissionError::ApprovalMismatch);
        }
        self.approvals
            .approve(approval_id, digest)
            .map_err(|_| PermissionError::ApprovalMismatch)?;
        ticket.status = ApprovalStatus::Granted;
        ticket.actor = Some(actor.to_owned());
        ticket.decided_at = Some(now_secs());
        let approved = ticket.clone();
        drop(tickets);

        let mut entry = AuditLog::entry(AuditEvent::ApprovalGranted, actor, "approved");
        entry.repo = Some(approved.repo.clone());
        entry.tool = Some(approved.tool.clone());
        entry.permission = Some(approved.permission);
        entry.approval_id = Some(approved.approval_id.clone());
        entry.request_digest = Some(approved.request_digest.clone());
        self.audit.record(entry);
        Ok(approved)
    }

    /// Deny a pending request, recording the reason in the audit log.
    pub fn deny(&self, approval_id: &str, actor: &str, reason: &str) -> Result<ApprovalTicket> {
        let mut tickets = self.tickets();
        let ticket = tickets
            .get_mut(approval_id)
            .ok_or_else(|| PermissionError::UnknownApproval(approval_id.to_owned()))?;
        if ticket.status != ApprovalStatus::Pending {
            return Err(PermissionError::ApprovalNotPending(approval_id.to_owned()));
        }
        ticket.status = ApprovalStatus::Denied;
        ticket.actor = Some(actor.to_owned());
        ticket.reason = Some(reason.to_owned());
        ticket.decided_at = Some(now_secs());
        let denied = ticket.clone();
        drop(tickets);

        let mut entry = AuditLog::entry(AuditEvent::ApprovalDenied, actor, "denied");
        entry.repo = Some(denied.repo.clone());
        entry.tool = Some(denied.tool.clone());
        entry.permission = Some(denied.permission);
        entry.approval_id = Some(denied.approval_id.clone());
        entry.request_digest = Some(denied.request_digest.clone());
        entry.reason = Some(reason.to_owned());
        self.audit.record(entry);
        Ok(denied)
    }

    /// Pending approvals for the UI/CLI review surface.
    #[must_use]
    pub fn pending_tickets(&self) -> Vec<ApprovalTicket> {
        self.tickets()
            .values()
            .filter(|t| t.status == ApprovalStatus::Pending)
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn all_tickets(&self) -> Vec<ApprovalTicket> {
        self.tickets().values().cloned().collect()
    }

    #[must_use]
    pub fn ticket(&self, approval_id: &str) -> Option<ApprovalTicket> {
        self.tickets().get(approval_id).cloned()
    }

    /// Text rendering of pending approvals for the UI/CLI surface.
    #[must_use]
    pub fn render_approvals(&self) -> String {
        let pending = self.pending_tickets();
        if pending.is_empty() {
            return "Approvals: none pending".to_owned();
        }
        let mut lines = vec![format!("Approvals: {} pending", pending.len())];
        for ticket in pending {
            lines.push(format!(
                "  {} {} {} on {} (digest {})",
                ticket.approval_id,
                ticket.tool,
                ticket.permission.as_str(),
                ticket.repo.0,
                &ticket.request_digest[..16.min(ticket.request_digest.len())]
            ));
        }
        lines.join("\n")
    }

    #[must_use]
    pub fn approvals(&self) -> &Arc<ApprovalStore> {
        &self.approvals
    }

    #[must_use]
    pub fn audit(&self) -> &Arc<AuditLog> {
        &self.audit
    }
}

impl ApprovalGate for AuditedApprovalGate {
    fn decide(&self, request: &ApprovalRequest, approvals: &ApprovalStore) -> ApprovalDecision {
        let decision = self.inner.decide(request, approvals);
        let mut entry = match &decision {
            ApprovalDecision::ApprovalRequired { approval_id } => {
                let mut tickets = self.tickets();
                tickets
                    .entry(approval_id.clone())
                    .or_insert_with(|| ApprovalTicket::from_request(request, approval_id.clone()));
                AuditLog::entry(AuditEvent::ApprovalRequested, "agent", "approval_required")
            }
            ApprovalDecision::Denied { reason } => {
                AuditLog::entry(AuditEvent::ApprovalDenied, "policy", reason.clone())
            }
            ApprovalDecision::Approved => {
                AuditLog::entry(AuditEvent::MutationExecuted, "policy", "approved")
            }
        };
        entry.repo = Some(request.repo.clone());
        entry.tool = Some(request.tool.clone());
        entry.permission = Some(request.permission);
        entry.request_digest = Some(request.request_digest.clone());
        if let ApprovalDecision::ApprovalRequired { approval_id } = &decision {
            entry.approval_id = Some(approval_id.clone());
        }
        self.audit.record(entry);
        decision
    }
}

/// Canonical digest for a protected action approval request.
#[must_use]
pub fn protected_action_digest(repo: &RepoId, action: ProtectedAction) -> String {
    request_digest(&json!({ "repo": repo.0, "action": action.as_str() }))
}

fn protected_action_request(repo: &RepoId, action: ProtectedAction) -> ApprovalRequest {
    let arguments = json!({ "repo": repo.0, "action": action.as_str() });
    ApprovalRequest {
        tool: action.approval_tool(),
        repo: repo.clone(),
        permission: Permission::WorktreeCheckout,
        request_digest: request_digest(&canonical_arguments(&arguments)),
        arguments,
    }
}

/// Complete permission and approval manager for the host app, UI and CLI.
#[derive(Debug)]
pub struct PermissionManager {
    policy: Arc<PolicyPermissionStore>,
    gate: Arc<AuditedApprovalGate>,
    approvals: Arc<ApprovalStore>,
    protected_approvals: Arc<ApprovalStore>,
    audit: Arc<AuditLog>,
    config_path: Option<PathBuf>,
    audit_path: Option<PathBuf>,
}

impl Default for PermissionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PermissionManager {
    /// Create an in-memory, read-only-by-default manager.
    #[must_use]
    pub fn new() -> Self {
        let audit = Arc::new(AuditLog::new());
        let approvals = Arc::new(ApprovalStore::new());
        let gate = Arc::new(AuditedApprovalGate::new(
            Arc::clone(&approvals),
            Arc::clone(&audit),
        ));
        Self {
            policy: Arc::new(PolicyPermissionStore::new(Arc::clone(&audit))),
            gate,
            approvals,
            protected_approvals: Arc::new(ApprovalStore::new()),
            audit,
            config_path: None,
            audit_path: None,
        }
    }

    /// Create a manager backed by persisted policy and audit files.
    pub fn with_files(
        config_path: impl Into<PathBuf>,
        audit_path: impl Into<PathBuf>,
    ) -> Result<Self> {
        let config_path = config_path.into();
        let audit_path = audit_path.into();
        let audit = Arc::new(if audit_path.exists() {
            AuditLog::load_json(&audit_path)?
        } else {
            AuditLog::new()
        });
        let policy = Arc::new(PolicyPermissionStore::with_config(
            Arc::clone(&audit),
            &config_path,
        )?);
        let approvals = Arc::new(ApprovalStore::new());
        let gate = Arc::new(AuditedApprovalGate::new(
            Arc::clone(&approvals),
            Arc::clone(&audit),
        ));
        Ok(Self {
            policy,
            gate,
            approvals,
            protected_approvals: Arc::new(ApprovalStore::new()),
            audit,
            config_path: Some(config_path),
            audit_path: Some(audit_path),
        })
    }

    fn persist(&self) -> Result<()> {
        if let Some(path) = &self.config_path {
            self.policy.snapshot().save(path)?;
        }
        if let Some(path) = &self.audit_path {
            self.audit.save_json(path)?;
        }
        Ok(())
    }

    /// Install this manager's policy, approval gate and approval store on an MCP server.
    #[must_use]
    pub fn install_on(&self, server: AgentServer) -> AgentServer {
        server
            .with_permissions(Arc::clone(&self.policy) as Arc<dyn PermissionStore>)
            .with_gate(Arc::clone(&self.gate) as Arc<dyn ApprovalGate>)
            .with_approvals(Arc::clone(&self.approvals))
    }

    #[must_use]
    pub fn policy(&self) -> &Arc<PolicyPermissionStore> {
        &self.policy
    }

    #[must_use]
    pub fn gate(&self) -> &Arc<AuditedApprovalGate> {
        &self.gate
    }

    #[must_use]
    pub fn approvals(&self) -> &Arc<ApprovalStore> {
        &self.approvals
    }

    #[must_use]
    pub fn audit(&self) -> &Arc<AuditLog> {
        &self.audit
    }

    /// Grant a per-repo MCP permission with an audited actor and reason.
    pub fn grant(
        &self,
        repo: RepoId,
        permission: Permission,
        actor: &str,
        reason: Option<&str>,
    ) -> Result<()> {
        self.policy.grant(repo, permission, actor, reason)?;
        self.persist()
    }

    /// Revoke a per-repo MCP permission with an audit record.
    pub fn revoke(&self, repo: &RepoId, permission: Permission, actor: &str) -> Result<()> {
        self.policy.revoke(repo, permission, actor)?;
        self.persist()
    }

    /// Approve an MCP mutation ticket by id and exact digest.
    pub fn approve(&self, approval_id: &str, digest: &str, actor: &str) -> Result<ApprovalTicket> {
        let ticket = self.gate.grant(approval_id, digest, actor)?;
        self.persist()?;
        Ok(ticket)
    }

    /// Deny an MCP mutation ticket.
    pub fn deny(&self, approval_id: &str, actor: &str, reason: &str) -> Result<ApprovalTicket> {
        let ticket = self.gate.deny(approval_id, actor, reason)?;
        self.persist()?;
        Ok(ticket)
    }

    /// Request an explicit human approval for a protected action (push, merge, force-push).
    pub fn request_protected_action(&self, repo: &RepoId, action: ProtectedAction) -> String {
        let request = protected_action_request(repo, action);
        let digest = self.protected_approvals.register_pending(&request);
        let mut entry = AuditLog::entry(
            AuditEvent::ProtectedActionRequested,
            "agent",
            "approval_required",
        );
        entry.repo = Some(repo.clone());
        entry.tool = Some(request.tool.clone());
        entry.approval_id = Some(digest.clone());
        entry.request_digest = Some(request.request_digest.clone());
        self.audit.record(entry);
        let _ = self.persist();
        digest
    }

    /// Explicitly approve one protected action for one repository (single-use).
    pub fn approve_protected_action(
        &self,
        approval_id: &str,
        digest: &str,
        actor: &str,
    ) -> Result<()> {
        let action = self
            .audit
            .entries()
            .into_iter()
            .rev()
            .find(|entry| entry.approval_id.as_deref() == Some(approval_id))
            .and_then(|entry| entry.tool)
            .and_then(|tool| {
                [
                    ProtectedAction::Push,
                    ProtectedAction::Merge,
                    ProtectedAction::ForcePush,
                    ProtectedAction::RewritePublishedHistory,
                    ProtectedAction::WriteMainWorkingTree,
                ]
                .into_iter()
                .find(|action| action.approval_tool() == tool)
            })
            .ok_or_else(|| PermissionError::UnknownApproval(approval_id.to_owned()))?;
        let repo = self
            .audit
            .entries()
            .into_iter()
            .rev()
            .find(|entry| entry.approval_id.as_deref() == Some(approval_id))
            .and_then(|entry| entry.repo)
            .ok_or_else(|| PermissionError::UnknownApproval(approval_id.to_owned()))?;
        if protected_action_digest(&repo, action) != digest {
            return Err(PermissionError::ApprovalMismatch);
        }
        let request = protected_action_request(&repo, action);
        self.protected_approvals
            .approve(approval_id, &request.request_digest)
            .map_err(|_| PermissionError::ApprovalMismatch)?;
        let mut entry = AuditLog::entry(AuditEvent::ProtectedActionApproved, actor, "approved");
        entry.repo = Some(repo);
        entry.tool = Some(action.approval_tool());
        entry.approval_id = Some(approval_id.to_owned());
        entry.request_digest = Some(digest.to_owned());
        self.audit.record(entry);
        self.persist()
    }

    /// Authorize a protected action: succeeds only after an explicit, single-use
    /// human approval bound to the exact `(repo, action)` request.
    pub fn authorize_protected_action(
        &self,
        repo: &RepoId,
        action: ProtectedAction,
        approval_id: &str,
    ) -> Result<()> {
        let request = protected_action_request(repo, action);
        let result = self
            .protected_approvals
            .verify_and_consume(approval_id, &request);
        let (event, outcome) = match &result {
            Ok(()) => (AuditEvent::ProtectedActionExecuted, "approved"),
            Err(_) => (AuditEvent::ProtectedActionBlocked, "denied"),
        };
        let mut entry = AuditLog::entry(event, "agent", outcome);
        entry.repo = Some(repo.clone());
        entry.tool = Some(action.approval_tool());
        entry.approval_id = Some(approval_id.to_owned());
        entry.request_digest = Some(request.request_digest.clone());
        self.audit.record(entry);
        let _ = self.persist();
        result.map_err(|_| PermissionError::ProtectedActionDenied(action.as_str().to_owned()))
    }

    /// Combined UI/CLI surface: policy, pending approvals and recent audit decisions.
    #[must_use]
    pub fn render_ui(&self) -> String {
        let mut lines = vec![
            self.policy.render_policy(),
            self.gate.render_approvals(),
            format!("Audit: {} recorded decision(s)", self.audit.len()),
        ];
        for entry in self.audit.entries().into_iter().rev().take(5) {
            lines.push(format!(
                "  #{} {} {} {}",
                entry.seq,
                entry.event.as_str(),
                entry
                    .repo
                    .as_ref()
                    .map_or("-", hallmark_core::RepoId::as_str),
                entry.outcome
            ));
        }
        lines.join("\n")
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

impl fmt::Display for ApprovalTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {:?} {} {} on {}",
            self.approval_id,
            self.status,
            self.tool,
            self.permission.as_str(),
            self.repo.0
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::InMemoryReviewContext;

    fn request(repo: &str, body: &str) -> ApprovalRequest {
        let args = json!({ "repo": repo, "body": body });
        ApprovalRequest {
            tool: "hallmark.comment".to_owned(),
            repo: RepoId(repo.to_owned()),
            permission: Permission::Comment,
            request_digest: request_digest(&canonical_arguments(&args)),
            arguments: canonical_arguments(&args),
        }
    }

    #[test]
    fn defaults_are_read_only_and_every_grant_is_audited() {
        let manager = PermissionManager::new();
        let repo = RepoId("r1".into());
        assert!(manager.policy().rules_for(&repo).is_read_only());
        assert!(!manager.policy().allows(&repo, Permission::Comment));
        assert!(
            !manager
                .policy()
                .allows(&RepoId("r2".into()), Permission::Comment)
        );

        manager
            .grant(
                repo.clone(),
                Permission::Comment,
                "quinn",
                Some("trusted agent"),
            )
            .unwrap();
        assert!(manager.policy().allows(&repo, Permission::Comment));
        assert!(
            !manager
                .policy()
                .allows(&RepoId("r2".into()), Permission::Comment)
        );
        assert!(!manager.policy().allows(&repo, Permission::SuggestChange));
        let entries = manager.audit().entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].event, AuditEvent::PermissionGranted);
        assert_eq!(entries[0].actor, "quinn");
        assert_eq!(entries[0].reason.as_deref(), Some("trusted agent"));
        manager.revoke(&repo, Permission::Comment, "quinn").unwrap();
        assert!(!manager.policy().allows(&repo, Permission::Comment));
        assert_eq!(manager.audit().entries().len(), 2);
        assert_eq!(
            manager.audit().entries()[1].event,
            AuditEvent::PermissionRevoked
        );
    }

    #[test]
    fn approvals_are_single_use_bound_to_canonical_request_bytes() {
        let manager = PermissionManager::new();
        let req = request("r1", "check this");
        let _server = manager.install_on(AgentServer::new(InMemoryReviewContext::default()));

        // The gate issues an approval ticket through the audited gate.
        let ApprovalDecision::ApprovalRequired { approval_id } =
            manager.gate().decide(&req, manager.approvals())
        else {
            panic!("expected approval required");
        };
        assert_eq!(manager.gate().pending_tickets().len(), 1);
        assert!(
            manager
                .gate()
                .grant(&approval_id, "wrong-digest", "quinn")
                .is_err()
        );
        assert!(
            manager
                .approvals()
                .verify_and_consume(&approval_id, &request("r1", "tampered"))
                .is_err()
        );
        manager
            .approve(&approval_id, &req.request_digest, "quinn")
            .unwrap();
        assert!(manager.gate().pending_tickets().is_empty());
        assert!(
            manager
                .approve(&approval_id, &req.request_digest, "quinn")
                .is_err()
        );
        assert_eq!(
            manager
                .approvals()
                .verify_and_consume(&approval_id, &request("r1", "check this"))
                .ok(),
            Some(())
        );
        assert!(
            manager
                .approvals()
                .verify_and_consume(&approval_id, &request("r1", "check this"))
                .is_err()
        );
        drop(_server);
    }

    #[test]
    fn protected_actions_require_explicit_single_use_approval() {
        let manager = PermissionManager::new();
        let repo = RepoId("r1".into());
        for action in [
            ProtectedAction::Push,
            ProtectedAction::Merge,
            ProtectedAction::ForcePush,
            ProtectedAction::RewritePublishedHistory,
        ] {
            let id = manager.request_protected_action(&repo, action);
            let digest = protected_action_digest(&repo, action);
            assert!(
                manager
                    .authorize_protected_action(&repo, action, &id)
                    .is_err()
            );
            assert!(
                manager
                    .approve_protected_action(&id, "bogus", "quinn")
                    .is_err()
            );
            manager
                .approve_protected_action(&id, &digest, "quinn")
                .unwrap();
            manager
                .authorize_protected_action(&repo, action, &id)
                .expect("explicit approval honored");
            assert!(
                manager
                    .authorize_protected_action(&repo, action, &id)
                    .is_err()
            );
        }
        assert!(
            manager
                .audit()
                .entries()
                .iter()
                .any(|e| e.event == AuditEvent::ProtectedActionBlocked)
        );
    }

    #[test]
    fn config_and_audit_persist_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("permissions.json");
        let audit = dir.path().join("audit.json");
        let repo = RepoId("r1".into());
        {
            let manager = PermissionManager::with_files(&config, &audit).unwrap();
            manager
                .grant(repo.clone(), Permission::SuggestChange, "quinn", None)
                .unwrap();
        }
        let reloaded = PermissionManager::with_files(&config, &audit).unwrap();
        assert!(reloaded.policy().allows(&repo, Permission::SuggestChange));
        assert!(
            reloaded
                .audit()
                .entries()
                .iter()
                .any(|e| e.event == AuditEvent::PermissionGranted)
        );
        assert!(reloaded.render_ui().contains("suggest_change"));
        assert!(reloaded.render_ui().contains("Audit:"));
    }
}
