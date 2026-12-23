//! Per-repo permissions and the human approval extension point for issue #70.
//!
//! Read-only tools are always allowed. Mutating tools require both:
//! 1. a per-repo permission granted in [`PermissionStore`], and
//! 2. a single-use human approval bound to the exact canonical request bytes.
//!
//! The default [`RequireHumanApproval`] gate never executes a mutation on the
//! first call; it returns a structured `approval_required` result. A future UI
//! permission gate (#70) can call [`ApprovalStore::approve`] and supply the
//! resulting `approval_id` in a retry, or install its own [`ApprovalGate`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex};

use hallmark_core::RepoId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{AgentError, Result};
use crate::schema::Permission;

/// Description of a mutation awaiting permission and human approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub tool: String,
    pub repo: RepoId,
    pub permission: Permission,
    /// Digest of the canonical request arguments (excluding `approval_id`).
    pub request_digest: String,
    pub arguments: Value,
}

/// Outcome of consulting an [`ApprovalGate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalDecision {
    Approved,
    ApprovalRequired { approval_id: String },
    Denied { reason: String },
}

/// Host policy deciding whether a permitted mutation may proceed.
pub trait ApprovalGate: fmt::Debug + Send + Sync {
    fn decide(&self, request: &ApprovalRequest, approvals: &ApprovalStore) -> ApprovalDecision;
}

/// Production default: every mutation returns a structured approval request.
#[derive(Clone, Copy, Debug, Default)]
pub struct RequireHumanApproval;

impl ApprovalGate for RequireHumanApproval {
    fn decide(&self, request: &ApprovalRequest, approvals: &ApprovalStore) -> ApprovalDecision {
        let approval_id = approvals.register_pending(request);
        ApprovalDecision::ApprovalRequired { approval_id }
    }
}

/// Test/demo gate that permits mutations without a human approval step.
#[derive(Clone, Copy, Debug, Default)]
pub struct PreApproved;

impl ApprovalGate for PreApproved {
    fn decide(&self, _request: &ApprovalRequest, _approvals: &ApprovalStore) -> ApprovalDecision {
        ApprovalDecision::Approved
    }
}

/// Gate that rejects every mutation.
#[derive(Clone, Copy, Debug, Default)]
pub struct DenyAll;

impl ApprovalGate for DenyAll {
    fn decide(&self, _request: &ApprovalRequest, _approvals: &ApprovalStore) -> ApprovalDecision {
        ApprovalDecision::Denied {
            reason: "mutations are disabled".to_owned(),
        }
    }
}

#[derive(Clone, Debug)]
struct PendingApproval {
    request_digest: String,
    arguments: Value,
    approved: bool,
}

/// Single-use approval ids bound to exact canonical request bytes.
#[derive(Debug, Default)]
pub struct ApprovalStore {
    pending: Mutex<BTreeMap<String, PendingApproval>>,
}

impl ApprovalStore {
    /// Create an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a pending approval id, or reuse an existing pending one for the
    /// same request so duplicate previews do not create unbounded state.
    pub fn register_pending(&self, request: &ApprovalRequest) -> String {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = pending
            .iter()
            .find(|(_, entry)| !entry.approved && entry.request_digest == request.request_digest)
        {
            return existing.0.clone();
        }
        let id = random_hex();
        pending.insert(
            id.clone(),
            PendingApproval {
                request_digest: request.request_digest.clone(),
                arguments: request.arguments.clone(),
                approved: false,
            },
        );
        id
    }

    /// Approve a pending request by id and digest (called by the human/UI gate).
    pub fn approve(&self, approval_id: &str, expected_digest: &str) -> Result<()> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = pending
            .get_mut(approval_id)
            .ok_or_else(|| AgentError::InvalidApproval("unknown approval id".to_owned()))?;
        if entry.request_digest != expected_digest {
            return Err(AgentError::InvalidApproval(
                "approval digest does not match request".to_owned(),
            ));
        }
        entry.approved = true;
        Ok(())
    }

    /// Non-consuming check used before executing an approved retry.
    #[must_use]
    pub fn is_approved_for(&self, approval_id: &str, request: &ApprovalRequest) -> bool {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.get(approval_id).is_some_and(|entry| {
            entry.approved
                && entry.request_digest == request.request_digest
                && entry.arguments == request.arguments
        })
    }

    /// Verify an approval id and consume it (single use).
    pub fn verify_and_consume(&self, approval_id: &str, request: &ApprovalRequest) -> Result<()> {
        if !self.is_approved_for(approval_id, request) {
            return Err(AgentError::InvalidApproval(
                "approval is unknown, already consumed, or does not match the request".to_owned(),
            ));
        }
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(approval_id);
        Ok(())
    }

    /// Number of pending approval records (for diagnostics and tests).
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

/// Structured non-error result returned when a mutation awaits approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequiredResult {
    pub status: &'static str,
    pub tool: String,
    pub repo: RepoId,
    pub permission: Permission,
    pub approval_id: String,
    pub request_digest: String,
    pub message: String,
}

impl ApprovalRequiredResult {
    /// Build an approval-required result from a request and approval id.
    #[must_use]
    pub fn new(request: &ApprovalRequest, approval_id: String) -> Self {
        Self {
            status: "approval_required",
            tool: request.tool.clone(),
            repo: request.repo.clone(),
            permission: request.permission,
            approval_id,
            request_digest: request.request_digest.clone(),
            message: format!(
                "Human approval required before '{}' can record a {} finding in {}.",
                request.tool,
                request.permission.as_str(),
                request.repo.0
            ),
        }
    }
}

/// Per-repo permission policy (extension point for persisted config in #70).
pub trait PermissionStore: fmt::Debug + Send + Sync {
    fn allows(&self, repo: &RepoId, permission: Permission) -> bool;
}

/// In-memory per-repo grants; denies everything by default.
#[derive(Debug, Default)]
pub struct InMemoryPermissionStore {
    grants: Mutex<BTreeMap<RepoId, BTreeSet<Permission>>>,
}

impl InMemoryPermissionStore {
    /// Empty store (read-only for every repository).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Grant `permission` in `repo`.
    pub fn grant(&self, repo: RepoId, permission: Permission) {
        self.grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(repo)
            .or_default()
            .insert(permission);
    }

    /// Revoke `permission` in `repo`.
    pub fn revoke(&self, repo: &RepoId, permission: Permission) {
        if let Some(set) = self
            .grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(repo)
        {
            set.remove(&permission);
        }
    }

    /// Remove all grants.
    pub fn clear(&self) {
        self.grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

impl PermissionStore for InMemoryPermissionStore {
    fn allows(&self, repo: &RepoId, permission: Permission) -> bool {
        self.grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(repo)
            .is_some_and(|set| set.contains(&permission))
    }
}

/// Stable non-cryptographic digest binding an approval to canonical arguments.
#[must_use]
pub fn request_digest(arguments: &Value) -> String {
    let bytes = serde_json::to_vec(arguments).unwrap_or_default();
    let mut h1 = 0xcbf2_9ce4_8422_2325_u64;
    let mut h2 = 0x9e37_79b9_7f4a_7c15_u64;
    for &byte in &bytes {
        h1 = (h1 ^ u64::from(byte)).wrapping_mul(0x1000_0000_01b3);
    }
    for &byte in bytes.iter().rev() {
        h2 = (h2 ^ u64::from(byte)).wrapping_mul(0x1000_0000_01b3);
    }
    format!("{h1:016x}{h2:016x}")
}

/// Remove `approval_id` from arguments so approval binds only to tool inputs.
#[must_use]
pub fn canonical_arguments(arguments: &Value) -> Value {
    let mut canonical = arguments.clone();
    if let Some(obj) = canonical.as_object_mut() {
        obj.remove("approval_id");
    }
    canonical
}

/// 256-bit CSPRNG id encoded as lowercase hex (never logged).
#[must_use]
pub fn random_hex() -> String {
    let mut bytes = rand::random::<[u8; 32]>();
    let mut text = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(text, "{byte:02x}");
    }
    use zeroize::Zeroize;
    bytes.zeroize();
    text
}

/// Shared approval store type.
pub type SharedApprovalStore = Arc<ApprovalStore>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(body: &str) -> ApprovalRequest {
        let args = json!({ "repo": "repo-1", "body": body });
        ApprovalRequest {
            tool: "hallmark.comment".to_owned(),
            repo: RepoId("repo-1".into()),
            permission: Permission::Comment,
            request_digest: request_digest(&args),
            arguments: args,
        }
    }

    #[test]
    fn approval_is_bound_to_exact_request_and_single_use() {
        let store = ApprovalStore::new();
        let gate = RequireHumanApproval;
        let req = request("hello");
        let ApprovalDecision::ApprovalRequired { approval_id } = gate.decide(&req, &store) else {
            panic!("expected approval required");
        };
        assert_eq!(approval_id.len(), 64);
        assert!(store.verify_and_consume(&approval_id, &req).is_err());

        let other = request("different");
        assert!(store.approve(&approval_id, &other.request_digest).is_err());
        store.approve(&approval_id, &req.request_digest).unwrap();
        assert!(store.verify_and_consume(&approval_id, &other).is_err());
        store.verify_and_consume(&approval_id, &req).unwrap();
        assert!(store.verify_and_consume(&approval_id, &req).is_err());
    }

    #[test]
    fn permissions_are_per_repo_and_denied_by_default() {
        let store = InMemoryPermissionStore::new();
        assert!(!store.allows(&RepoId("r1".into()), Permission::Comment));
        store.grant(RepoId("r1".into()), Permission::Comment);
        assert!(store.allows(&RepoId("r1".into()), Permission::Comment));
        assert!(!store.allows(&RepoId("r2".into()), Permission::Comment));
        assert!(!store.allows(&RepoId("r1".into()), Permission::SuggestChange));
        store.revoke(&RepoId("r1".into()), Permission::Comment);
        assert!(!store.allows(&RepoId("r1".into()), Permission::Comment));
    }

    #[test]
    fn canonical_arguments_exclude_approval_id() {
        let args = json!({ "repo": "r1", "body": "hi", "approval_id": "abc" });
        let canonical = canonical_arguments(&args);
        assert_eq!(canonical, json!({ "repo": "r1", "body": "hi" }));
        assert_eq!(canonical_arguments(&canonical), canonical);
        assert_ne!(request_digest(&canonical), request_digest(&args));
    }
}
