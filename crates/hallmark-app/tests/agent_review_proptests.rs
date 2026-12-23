//! Property-based tests for agent finding stores and intent grouping invariants (#67, #68).

#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashSet};

use hallmark_app::agent_review::{self, ApprovalItem};
use hallmark_review::annotations::{
    Finding, FindingLocation, FindingStatus, FindingStore, GroupBy, IntentRecord, group_changes,
};
use hallmark_review::risk::Severity as RiskSeverity;
use proptest::prelude::*;

fn finding(id: &str, diff: &str, severity: RiskSeverity, message: &str) -> Finding {
    Finding::new(
        id,
        "agent",
        severity,
        FindingLocation::new("src/lib.rs", hallmark_review::annotations::DiffSide::New, 3),
        message,
        diff,
    )
}

proptest! {
    #[test]
    fn finding_store_preserves_unique_ids_and_per_diff_isolation(
        ids in prop::collection::vec("[a-z0-9]{1,6}", 1..12),
        diffs in prop::collection::vec("[a-z0-9]{1,4}", 1..4),
        messages in prop::collection::vec("[a-z][a-z ]{0,19}", 1..12),
        severities in prop::collection::vec(prop_oneof![
            Just(RiskSeverity::Info), Just(RiskSeverity::Warning), Just(RiskSeverity::High)
        ], 1..12),
    ) {
        let mut store = FindingStore::new();
        for (i, id) in ids.iter().enumerate() {
            let diff = &diffs[i % diffs.len()];
            let message = &messages[i % messages.len()];
            let severity = severities[i % severities.len()];
            store.record(finding(id, diff, severity, message)).unwrap();
        }
        let unique: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
        prop_assert_eq!(store.findings.len(), unique.len());
        for (i, id) in ids.iter().enumerate() {
            let diff = &diffs[i % diffs.len()];
            let recorded = store.get(id).unwrap();
            prop_assert_eq!(&recorded.diff_key, diff);
            prop_assert!(store.for_diff(diff).iter().any(|f| f.id == *id));
            prop_assert!(store.for_diff("other-diff").is_empty());
            prop_assert_eq!(recorded.status, FindingStatus::Open);
        }
        // Dismissing one finding never affects any other finding.
        let target = &ids[0];
        store.dismiss(target, "false positive").unwrap();
        prop_assert_eq!(store.get(target).unwrap().status, FindingStatus::Dismissed);
        for other in ids.iter().skip(1).filter(|id| *id != target) {
            prop_assert_eq!(store.get(other).unwrap().status, FindingStatus::Open);
        }
        // Serialization round-trip preserves every finding.
        let json = serde_json::to_string(&store).unwrap();
        let decoded: FindingStore = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(decoded, store);
    }
}

proptest! {
    #[test]
    fn intent_grouping_is_a_partition_of_diff_files(
        paths in prop::collection::btree_set("[a-z]{1,8}\\.rs", 1..8),
        intent_count in 0usize..5,
    ) {
        let mut diff = hallmark_core::Diff::default();
        for path in &paths {
            diff.files.push(hallmark_core::FileDiff {
                path: path.clone(),
                status: hallmark_core::FileStatus::Modified,
                old_mode: None,
                new_mode: None,
                rename: None,
                binary: None,
                hunks: vec![hallmark_core::Hunk::from_parts(
                    1,
                    1,
                    None,
                    &[(hallmark_core::LineKind::Added, "let x = 1;")],
                )],
                mode_change_only: false,
            });
        }
        let mut intents = Vec::new();
        for i in 0..intent_count {
            let assigned: Vec<String> = paths.iter().step_by(i + 1).cloned().collect();
            intents.push(IntentRecord::new(format!("intent-{i}"), format!("Goal {i}"), "agent", assigned));
        }
        for by in [GroupBy::ByFile, GroupBy::ByIntent] {
            let groups = group_changes(&diff, &intents, by, &[]);
            let mut seen = HashSet::new();
            for group in &groups {
                for path in &group.paths {
                    prop_assert!(paths.contains(path));
                    prop_assert!(seen.insert(path.clone()), "path {path} appeared in two groups");
                }
            }
            prop_assert_eq!(seen.len(), paths.len());
        }
    }
}

proptest! {
    #[test]
    fn approval_decisions_are_idempotent_for_terminal_states(
        unique_ids in prop::collection::btree_set("[a-z0-9]{1,6}", 1..8),
        grants in prop::collection::vec(any::<bool>(), 1..8),
    ) {
        let ids: Vec<String> = unique_ids.into_iter().collect();
        let mut app = hallmark_app::State::default();
        for (i, id) in ids.iter().enumerate() {
            app.agent_review.approvals.push(ApprovalItem {
                approval_id: id.clone(),
                tool: "hallmark.comment".to_owned(),
                repo: "r1".to_owned(),
                permission: "comment".to_owned(),
                request_digest: format!("digest-{i}"),
                status: "pending".to_owned(),
            });
        }
        for (i, id) in ids.iter().enumerate() {
            agent_review::decide_approval(&mut app, id, grants[i % grants.len()]);
            let expected = if grants[i % grants.len()] { "granted" } else { "denied" };
            prop_assert_eq!(app.agent_review.approvals[i].status.as_str(), expected);
            // A second decision on the same id does not change the terminal status.
            agent_review::decide_approval(&mut app, id, !grants[i % grants.len()]);
            prop_assert_eq!(app.agent_review.approvals[i].status.as_str(), expected);
        }
        prop_assert_eq!(app.agent_review.pending_approvals().len(), 0);
    }
}
