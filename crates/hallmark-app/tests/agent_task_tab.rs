//! Unit and property-based tests for the agent task session tab (#131).

#![forbid(unsafe_code)]

use hallmark_app::agent_review::{
    self, AgentCompareSide, AgentReviewState, ApprovalItem, CheckpointSummary,
    compare_agents_detailed,
};
use hallmark_app::agent_task_tab::{self, AgentTaskState};
use hallmark_app::badge_cues::{
    AgentApprovalData, AgentPermissionData, BadgeJump, agent_approval_badge, agent_permission_badge,
};
use hallmark_app::diff_view::{AnnotationKind, DiffSide, LineAnchor};
use hallmark_app::session::{Session, SessionId};
use hallmark_app::shell::{self, ViewId};
use hallmark_app::tabs::{self, TabState};
use hallmark_app::{State, headless_runtime};
use hallmark_core::RepoId;
use hallmark_review::annotations::{
    AgentReviewMetadata, Finding, FindingLocation, FindingSeverity, FindingStore, IntentRecord,
    Provenance,
};
use proptest::prelude::*;
use rune::Tx;

fn sample_state() -> State {
    let mut s = State::new(80);
    let repo = RepoId::new("/repos/widget");
    let mut session = Session::from_agent_task(repo.clone(), "task-x", "claude", None, 0);
    session.id = SessionId::new("agent-task-1");
    let _ = s.sessions.add(session);
    s.agent_review.repo_root = None;
    s.agent_task = AgentTaskState {
        loaded: true,
        task_id: "task-x".to_owned(),
        agent: Some("claude".to_owned()),
        worktree: None,
        permissions: vec![AgentPermissionData {
            repo: repo.as_str().to_owned(),
            grants: 1,
            grant_names: vec!["comment".to_owned()],
            read_only: false,
            require_approval: true,
            protected_actions: Vec::new(),
        }],
        approvals: AgentApprovalData {
            pending: 1,
            first_approval_id: Some("approval-x".to_owned()),
            first_tool: Some("hallmark.comment".to_owned()),
            first_repo: Some(repo.as_str().to_owned()),
            first_digest: Some("deadbeef".to_owned()),
        },
        compare_tasks: vec!["task-x".to_owned()],
        status: String::new(),
    };
    s.agent_review.approvals.push(ApprovalItem {
        approval_id: "approval-x".to_owned(),
        tool: "hallmark.comment".to_owned(),
        repo: repo.as_str().to_owned(),
        permission: "comment".to_owned(),
        request_digest: "deadbeef".to_owned(),
        status: "pending".to_owned(),
    });
    agent_task_tab::sync_badges(&mut s);
    s
}

#[test]
fn agent_task_state_roundtrips_through_serde() {
    let state = sample_state();
    let json = serde_json::to_string(&state.agent_task).expect("serialize agent task state");
    let restored: AgentTaskState = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(restored, state.agent_task);
}

#[test]
fn actionable_tab_badges_open_the_agent_task_tab() {
    let mut s = sample_state();
    let mut tx = Tx::default();
    let id = s.sessions.active_id().cloned().expect("active session");
    let badges = tabs::badge_summary(
        s.sessions.find(&id).expect("session"),
        s.tabs.states.get(&id).expect("tab state"),
    );
    let permission = badges
        .badges
        .iter()
        .find(|b| b.key == "agent_permissions")
        .expect("permission badge");
    assert_eq!(permission.text, "[P] 1");
    assert!(permission.label.contains("no auto push or merge"));
    tabs::jump_to_badge(&mut s, &mut tx, &id, permission);
    assert_eq!(s.view, ViewId::AgentTask);
    assert!(s.status.contains("Per-repo agent permissions"));

    let badges = tabs::badge_summary(
        s.sessions.find(&id).expect("session"),
        s.tabs.states.get(&id).expect("tab state"),
    );
    let approval = badges
        .badges
        .iter()
        .find(|b| b.key == "agent_approvals")
        .expect("approval badge");
    assert_eq!(approval.text, "[A]1");
    tabs::jump_to_badge(&mut s, &mut tx, &id, approval);
    assert_eq!(s.view, ViewId::AgentTask);
    assert_eq!(
        s.agent_review.selected_approval.as_deref(),
        Some("approval-x")
    );
    assert!(s.status.contains("Single-use approval approval-x"));

    // Lane badges share the same actionable jump targets.
    let lane = agent_task_tab::lane_badges(&s);
    assert_eq!(lane.len(), 2);
    agent_task_tab::activate_badge(&mut s, &mut tx, &lane[1]);
    assert_eq!(s.view, ViewId::AgentTask);
    assert_eq!(
        s.agent_review.selected_approval.as_deref(),
        Some("approval-x")
    );
}

#[test]
fn agent_task_headless_view_renders_metadata_and_no_chat_console() {
    let mut s = sample_state();
    s.view = ViewId::AgentTask;
    s.agent_review.metadata = AgentReviewMetadata {
        findings: FindingStore {
            findings: vec![Finding::new(
                "f-x",
                "claude",
                FindingSeverity::Warning,
                FindingLocation::new("src/lib.rs", hallmark_review::annotations::DiffSide::New, 1),
                "check input",
                "*",
            )],
        },
        provenance: vec![Provenance {
            agent: "claude".to_owned(),
            task_id: Some("task-x".to_owned()),
            prompt: Some("Harden parser".to_owned()),
            plan: vec!["inspect".to_owned()],
            ..Provenance::default()
        }],
        intents: vec![IntentRecord::new(
            "i-x",
            "Harden parser",
            "claude",
            ["src/lib.rs"],
        )],
    };
    let cp = |id: &str, agent: &str, step: usize| CheckpointSummary {
        id: id.to_owned(),
        task_id: "task-x".to_owned(),
        agent: agent.to_owned(),
        step,
        label: format!("{agent} step {step}"),
        commit: "deadbeef".to_owned(),
        root: std::env::temp_dir(),
        verification: None,
    };
    s.agent_review.checkpoints = vec![
        cp("cp-c-0", "claude", 0),
        cp("cp-c-1", "claude", 1),
        cp("cp-o-0", "codex", 0),
    ];
    agent_review::sync_view(&mut s);
    assert_eq!(s.diff_view.annotations.len(), 1);
    assert_eq!(s.diff_view.annotations[0].kind, AnnotationKind::Comment);

    let rt = headless_runtime(s);
    let tree = rt.accessibility_json().to_string();
    for key in [
        "agent-task-tab",
        "agent-task-header",
        "agent-task-permissions",
        "agent-task-no-push",
        "agent-task-compare-task-x",
        "agent-task-compare-task-x-left",
        "agent-task-compare-task-x-right",
        "agent-review-panel",
        "agent-provenance",
        "agent-groups",
        "agent-checkpoints",
        "agent-rollback-0",
        "agent-approval-grant-0",
    ] {
        assert!(tree.contains(key), "missing {key} in element tree");
    }
    assert!(tree.contains("Prompt: Harden parser"));
    assert!(tree.contains("Side-by-side compare"));
    assert!(tree.contains("no auto push or merge"));
    assert!(
        !rt.elements()
            .iter()
            .any(|element| element.role == "textbox")
            && !tree.contains("chat-input"),
        "agent task tab must have no chat or prompt console"
    );
}

#[test]
fn view_id_labels_are_unique_and_cover_the_agent_task_tab() {
    let views = [
        ViewId::Changes,
        ViewId::Review,
        ViewId::History,
        ViewId::Worktrees,
        ViewId::Keymap,
        ViewId::Focus,
        ViewId::AgentTask,
    ];
    let mut labels = std::collections::BTreeSet::new();
    for view in views {
        assert!(
            labels.insert(view.label()),
            "duplicate label: {}",
            view.label()
        );
    }
    let mut registry =
        hallmark_app::command::CommandRegistry::new(shell::default_commands()).expect("commands");
    hallmark_app::theme::register_commands(&mut registry).expect("theme commands");
    for platform in [
        rune::KeyPlatform::Linux,
        rune::KeyPlatform::Mac,
        rune::KeyPlatform::Windows,
    ] {
        assert!(
            registry.conflicts(platform).is_empty(),
            "{platform:?}: {:?}",
            registry.conflicts(platform)
        );
    }
    assert!(registry.get("agent.open_task_tab").is_some());
    assert!(registry.get("agent.create_worktree").is_some());
}

proptest! {
    #[test]
    fn permission_badges_always_carry_shape_and_no_auto_push_cue(
        repo in "[a-z]{2,12}",
        grants in 0usize..6,
        read_only in any::<bool>(),
        require_approval in any::<bool>(),
    ) {
        let data = AgentPermissionData {
            repo,
            grants,
            grant_names: Vec::new(),
            read_only,
            require_approval,
            protected_actions: Vec::new(),
        };
        let badge = agent_permission_badge(&data).expect("permission badge");
        let expected_shape = if read_only { "[RO]" } else { "[P]" };
        let has_permission_jump = matches!(badge.jump, Some(BadgeJump::AgentPermissions { .. }));
        prop_assert_eq!(badge.key, "agent_permissions");
        prop_assert!(badge.text.starts_with(expected_shape), "badge text {}", badge.text);
        prop_assert!(badge.label.contains("no auto push or merge"));
        prop_assert!(has_permission_jump, "permission badge needs a jump target");
    }

    #[test]
    fn approval_badges_are_actionable_exactly_when_pending(
        pending in 0usize..9,
        approval_id in "[a-z0-9-]{1,12}",
    ) {
        let data = AgentApprovalData {
            pending,
            first_approval_id: (pending > 0).then_some(approval_id.clone()),
            first_tool: Some("hallmark.comment".to_owned()),
            first_repo: Some("acme/widget".to_owned()),
            first_digest: Some("deadbeef".to_owned()),
        };
        match agent_approval_badge(&data) {
            None => prop_assert_eq!(pending, 0),
            Some(badge) => {
                prop_assert!(pending > 0);
                prop_assert!(badge.text.starts_with("[A]"));
                prop_assert_eq!(badge.key, "agent_approvals");
                prop_assert!(badge.label.contains("no auto push or merge"));
                let expected_id = data.first_approval_id.clone().unwrap_or_default();
                let has_approval_jump = matches!(
                    badge.jump,
                    Some(BadgeJump::AgentApproval { ref approval_id, .. })
                        if approval_id == &expected_id
                );
                prop_assert!(has_approval_jump, "approval badge needs a jump target");
            }
        }
    }

    #[test]
    fn comparison_keeps_two_distinct_agents_in_sorted_order(
        left_steps in 1usize..8,
        right_steps in 1usize..8,
    ) {
        let mut state = AgentReviewState::default();
        for step in 0..left_steps {
            state.checkpoints.push(CheckpointSummary {
                id: format!("claude-{step}"),
                task_id: "task-compare".to_owned(),
                agent: "claude".to_owned(),
                step,
                label: "step".to_owned(),
                commit: "abc".to_owned(),
                root: std::env::temp_dir(),
                verification: None,
            });
        }
        for step in 0..right_steps {
            state.checkpoints.push(CheckpointSummary {
                id: format!("codex-{step}"),
                task_id: "task-compare".to_owned(),
                agent: "codex".to_owned(),
                step,
                label: "step".to_owned(),
                commit: "def".to_owned(),
                root: std::env::temp_dir(),
                verification: None,
            });
        }
        let (left, right): (AgentCompareSide, AgentCompareSide) =
            compare_agents_detailed(&state, "task-compare").expect("two agents");
        prop_assert_eq!(left.agent, "claude");
        prop_assert_eq!(right.agent, "codex");
        prop_assert_eq!(left.checkpoints, left_steps);
        prop_assert_eq!(right.checkpoints, right_steps);
        prop_assert!(compare_agents_detailed(&state, "unknown-task").is_none());
    }

    #[test]
    fn line_anchor_keys_are_stable_and_ignore_row_indices(
        path in "[a-z/]{1,16}",
        new_line in 1u64..500,
        hunk_index in 0usize..20,
        line_index in 0usize..100,
    ) {
        let anchor = LineAnchor {
            path: path.clone(),
            side: DiffSide::New,
            old_line: None,
            new_line: Some(new_line),
            hunk_index,
            line_index,
        };
        let other = LineAnchor {
            path: path.clone(),
            side: DiffSide::New,
            old_line: None,
            new_line: Some(new_line),
            hunk_index: hunk_index + 1,
            line_index: line_index + 1,
        };
        prop_assert_eq!(anchor.key(), format!("{path}:new:0:{new_line}"));
        prop_assert!(anchor.same_target(&other));
    }
}

#[test]
fn finding_annotations_are_attached_to_line_anchors_and_removed_on_dismiss() {
    let mut s = sample_state();
    let key = hallmark_review::verify::diff_digest(&s.diff_view.diff);
    s.agent_review.diff_key = key.clone();
    s.agent_review
        .metadata
        .findings
        .record(Finding::new(
            "f-inline",
            "claude",
            FindingSeverity::High,
            FindingLocation::new("src/lib.rs", hallmark_review::annotations::DiffSide::New, 1),
            "check input",
            key,
        ))
        .expect("record finding");
    agent_review::sync_view(&mut s);
    assert_eq!(s.diff_view.annotations.len(), 1);
    assert_eq!(s.diff_view.annotations[0].kind, AnnotationKind::Comment);
    agent_review::dismiss_finding(&mut s, "f-inline");
    assert!(s.diff_view.annotations.is_empty());
}

#[test]
fn tab_state_defaults_preserve_all_agent_badge_fields() {
    let state = TabState::default();
    assert!(state.agent_permissions.is_none());
    assert!(state.agent_approvals.is_none());
}
