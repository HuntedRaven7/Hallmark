//! Backend-agnostic `VcsBackend` conformance suite (issue #37).
//!
//! The suite talks only to [`VcsBackend`] and plain filesystem writes. Any
//! backend-specific preparation is supplied through [`ConformanceHooks`], so the
//! exact same checks run against `GitBackend` and `JjBackend` on real
//! repositories. Every capability-dependent check is gated explicitly and prints
//! a human-readable skip reason; trait methods that are declared but still
//! unimplemented by a backend are reported as `Pending` so CI can stay green
//! without hiding what did not execute.

use std::fmt::{Debug, Write as _};
use std::path::Path;

use hallmark_core::{
    CapabilitySet, ChangeId, CoreError, HunkSelection, OperationKind, RepoId, Result, VcsBackend,
    VcsCapabilities, VcsCapability, VcsKind,
};

/// Backend-specific setup hooks that cannot be expressed through `VcsBackend` alone.
///
/// The default implementation is a no-op; concrete runners pass a Git-specific or
/// jj-specific implementation (staging for Git's index, discard snapshots for
/// Git's reflog, bookmarks/branches and conflict fixtures).
pub trait ConformanceHooks: Debug {
    /// Called immediately before `VcsBackend::commit`.
    ///
    /// Git stages working-copy changes into its index; jj commits the working-copy
    /// change directly and needs no preparation.
    fn before_commit(&self, _repo: &RepoId) -> Result<()> {
        Ok(())
    }

    /// Called before `undo` checks to create a recoverable operation and establish
    /// the expected post-undo state.
    fn prepare_undo(&self, _repo: &RepoId, _root: &Path) -> Result<()> {
        Ok(())
    }

    /// Assert that `VcsBackend::undo(None)` restored the state created by
    /// [`Self::prepare_undo`].
    fn verify_undo(&self, _root: &Path) -> Result<()> {
        Ok(())
    }
}

/// No-op hooks for backends that need no scenario-specific setup.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoHooks;

impl ConformanceHooks for NoHooks {}

/// Inputs from the caller that cannot be derived from `VcsBackend`.
#[derive(Clone, Copy, Debug)]
pub struct ConformanceScenario<'a> {
    /// Root of a freshly initialized repository for `backend`.
    pub root: &'a Path,
    /// Expected backend kind, used to verify capability declarations.
    pub kind: VcsKind,
    /// Change id of the working-copy change (`"@"` for jj, `"WORKTREE"` for Git).
    pub working_copy_id: &'a str,
    /// Name of a bookmark or branch created by the caller before running the suite.
    pub ref_name: Option<&'a str>,
    /// `(revision id, path)` of a conflict created by the caller.
    pub conflict: Option<(&'a str, &'a str)>,
    /// Backend-specific setup hooks.
    pub hooks: &'a dyn ConformanceHooks,
}

/// Outcome of one conformance check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckStatus {
    Passed,
    /// The backend does not declare the capabilities required by this check.
    Skipped {
        reason: String,
    },
    /// The trait declares this method, but the concrete backend has not implemented it yet.
    Pending {
        reason: String,
    },
    /// The check ran and failed.
    Failed {
        detail: String,
    },
}

/// One check result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckResult {
    pub name: &'static str,
    pub status: CheckStatus,
}

impl CheckResult {
    #[must_use]
    pub fn is_passed(&self) -> bool {
        matches!(self.status, CheckStatus::Passed)
    }

    #[must_use]
    pub fn is_skipped(&self) -> bool {
        matches!(self.status, CheckStatus::Skipped { .. })
    }

    #[must_use]
    pub fn is_pending(&self) -> bool {
        matches!(self.status, CheckStatus::Pending { .. })
    }

    #[must_use]
    pub fn is_failed(&self) -> bool {
        matches!(self.status, CheckStatus::Failed { .. })
    }
}

/// Collection of conformance check results.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConformanceReport {
    pub backend: &'static str,
    pub checks: Vec<CheckResult>,
}

impl ConformanceReport {
    /// Checks that failed (skipped and pending checks do not fail the suite).
    #[must_use]
    pub fn failures(&self) -> Vec<&CheckResult> {
        self.checks.iter().filter(|c| c.is_failed()).collect()
    }

    /// Checks that actually ran and passed.
    #[must_use]
    pub fn passed(&self) -> Vec<&CheckResult> {
        self.checks.iter().filter(|c| c.is_passed()).collect()
    }

    /// Checks skipped because of missing capabilities.
    #[must_use]
    pub fn skipped(&self) -> Vec<&CheckResult> {
        self.checks.iter().filter(|c| c.is_skipped()).collect()
    }

    /// Checks pending unimplemented backend methods.
    #[must_use]
    pub fn pending(&self) -> Vec<&CheckResult> {
        self.checks.iter().filter(|c| c.is_pending()).collect()
    }

    #[must_use]
    pub fn all_passed(&self) -> bool {
        self.failures().is_empty()
    }

    /// Human-readable summary including every skip and pending reason.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut out = format!(
            "conformance[{}]: {} checks, {} passed, {} skipped, {} pending, {} failed",
            self.backend,
            self.checks.len(),
            self.passed().len(),
            self.skipped().len(),
            self.pending().len(),
            self.failures().len()
        );
        for check in &self.checks {
            match &check.status {
                CheckStatus::Passed | CheckStatus::Failed { .. } => {}
                CheckStatus::Skipped { reason } => {
                    let _ = write!(out, "\n  SKIP {}: {}", check.name, reason);
                }
                CheckStatus::Pending { reason } => {
                    let _ = write!(out, "\n  PENDING {}: {}", check.name, reason);
                }
            }
        }
        for failure in self.failures() {
            if let CheckStatus::Failed { detail } = &failure.status {
                let _ = write!(out, "\n  FAIL {}: {}", failure.name, detail);
            }
        }
        out
    }

    /// Print the summary so CI logs show every skip and pending reason.
    pub fn print_summary(&self) {
        println!("{}", self.summary());
    }

    /// Panic with the summary when any check failed.
    pub fn assert_no_failures(&self) {
        assert!(self.all_passed(), "{}", self.summary());
    }

    fn push(&mut self, name: &'static str, status: CheckStatus) {
        self.checks.push(CheckResult { name, status });
    }
}

/// Recognize the explicit "will land with/in #..." stubs in `hallmark-git` so the
/// shared suite can report them as pending rather than failed. Once those methods
/// are implemented, their checks run normally and real failures are surfaced.
#[must_use]
pub fn stub_reason(err: &CoreError) -> Option<&'static str> {
    let text = err.to_string();
    if !text.contains("will land") {
        return None;
    }
    if text.contains("#18") || text.contains("#21") {
        Some("VcsBackend::diff/change is not yet implemented (#18)")
    } else if text.contains("#19") {
        Some("VcsBackend::branches is not yet implemented (#19)")
    } else if text.contains("#23") {
        Some("VcsBackend::conflicts/resolve_conflict is not yet implemented (#23)")
    } else {
        Some("backend method is not yet implemented")
    }
}

fn record<T>(report: &mut ConformanceReport, name: &'static str, result: Result<T>) {
    match result {
        Ok(_) => report.push(name, CheckStatus::Passed),
        Err(err) => match stub_reason(&err) {
            Some(reason) => {
                eprintln!("PENDING [{}] {name}: {reason}", report.backend);
                report.push(
                    name,
                    CheckStatus::Pending {
                        reason: reason.to_owned(),
                    },
                );
            }
            None => {
                eprintln!("FAIL [{}] {name}: {err}", report.backend);
                report.push(
                    name,
                    CheckStatus::Failed {
                        detail: err.to_string(),
                    },
                );
            }
        },
    }
}

fn record_check(
    report: &mut ConformanceReport,
    name: &'static str,
    condition: bool,
    detail: impl Into<String>,
) {
    let result = if condition {
        Ok(())
    } else {
        Err(CoreError::Backend(format!("{name}: {}", detail.into())))
    };
    record(report, name, result);
}

/// Gate a check on all `required` capabilities, printing a reason when skipped.
fn gate(
    report: &mut ConformanceReport,
    caps: CapabilitySet,
    backend_name: &'static str,
    name: &'static str,
    required: &[VcsCapability],
) -> bool {
    let missing = caps.missing_vcs(required);
    if missing.is_empty() {
        return true;
    }
    let flags = missing
        .iter()
        .map(|cap| cap.name())
        .collect::<Vec<_>>()
        .join(", ");
    let reason = format!("backend '{backend_name}' lacks capability '{flags}'");
    eprintln!("SKIP [{backend_name}] {name}: {reason}");
    report.push(name, CheckStatus::Skipped { reason });
    false
}

/// Gate a check that only applies when a backend does *not* have `absent`.
fn gate_absent(
    report: &mut ConformanceReport,
    caps: CapabilitySet,
    backend_name: &'static str,
    name: &'static str,
    absent: &[VcsCapability],
) -> bool {
    let present = absent
        .iter()
        .copied()
        .filter(|cap| caps.supports_vcs(*cap))
        .map(|cap| cap.name())
        .collect::<Vec<_>>();
    if present.is_empty() {
        return true;
    }
    let reason = format!(
        "backend '{backend_name}' has capability '{}'",
        present.join(", ")
    );
    eprintln!("SKIP [{backend_name}] {name}: {reason}");
    report.push(name, CheckStatus::Skipped { reason });
    false
}

fn check(condition: bool, name: &'static str, detail: impl Into<String>) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(CoreError::Backend(format!("{name}: {}", detail.into())))
    }
}

fn path_matches(actual: &str, expected: &Path) -> bool {
    let actual = Path::new(actual);
    actual == expected || std::fs::canonicalize(actual).ok() == std::fs::canonicalize(expected).ok()
}

/// Run the entire shared conformance suite against `backend`.
pub async fn run_all<B: VcsBackend + ?Sized>(
    backend: &B,
    scenario: &ConformanceScenario<'_>,
) -> ConformanceReport {
    let mut report = ConformanceReport {
        backend: backend.name(),
        checks: Vec::new(),
    };
    println!("=== VcsBackend conformance suite: {} ===", backend.name());
    let caps = backend.capabilities();
    let root = scenario.root;
    let wc_id = ChangeId::new(scenario.working_copy_id);

    // Capability declarations must match the backend's reference profile.
    let expected_caps = match scenario.kind {
        VcsKind::Git => VcsCapabilities::git(),
        VcsKind::Jj => VcsCapabilities::jj(),
    };
    let mismatches: Vec<String> = VcsCapability::all()
        .iter()
        .copied()
        .filter(|cap| caps.supports_vcs(*cap) != expected_caps.get(*cap))
        .map(|cap| {
            format!(
                "{cap} expected {}, got {}",
                expected_caps.get(cap),
                caps.supports_vcs(cap)
            )
        })
        .collect();
    record_check(
        &mut report,
        "capabilities",
        mismatches.is_empty(),
        mismatches.join("; "),
    );

    let repo = match backend.detect(root).await {
        Ok(Some(repo)) => repo,
        Ok(None) => {
            record_check(&mut report, "detect", false, "detect returned None");
            return report;
        }
        Err(err) => {
            record_check(&mut report, "detect", false, err.to_string());
            return report;
        }
    };
    record_check(
        &mut report,
        "detect",
        repo.kind == scenario.kind && path_matches(&repo.root, root),
        format!("{repo:?}"),
    );
    record(
        &mut report,
        "open",
        async {
            let opened = backend.open(root).await?;
            check(opened.id == repo.id, "open", "repo id differs from detect")
        }
        .await,
    );
    record(
        &mut report,
        "refresh",
        async {
            let refreshed = backend.refresh(&repo.id).await?;
            check(
                refreshed.id == repo.id,
                "refresh",
                "repo id differs from detect",
            )
        }
        .await,
    );
    record(
        &mut report,
        "worktrees",
        async {
            let worktrees = backend.worktrees(&repo.id).await?;
            check(
                worktrees
                    .iter()
                    .any(|w| w.is_main && path_matches(&w.path, root)),
                "worktrees",
                format!("{worktrees:?}"),
            )
        }
        .await,
    );

    // Working-copy diff: write a file and require the normalized diff to contain it.
    let file = "conformance.txt";
    let content = "alpha\nbeta\ngamma\n";
    let write_result =
        std::fs::write(root.join(file), content).map_err(|err| CoreError::Backend(err.to_string()));
    record(&mut report, "working_copy_write", write_result);

    let wc_diff = match backend.diff(&repo.id, &wc_id).await {
        Ok(diff) => Some(diff),
        Err(err) => {
            record_check(&mut report, "working_copy_diff", false, err.to_string());
            None
        }
    };
    if let Some(diff) = &wc_diff {
        record(
            &mut report,
            "working_copy_diff",
            diff.validate().and_then(|()| {
                check(
                    diff.file(file).is_some_and(|f| {
                        f.hunks
                            .iter()
                            .any(|h| h.lines.iter().any(|l| l.text.contains("beta")))
                    }),
                    "working_copy_diff",
                    format!("missing working-copy diff for {file}: {:?}", diff.files),
                )
            }),
        );
    }

    if gate(
        &mut report,
        caps,
        backend.name(),
        "working_copy_change",
        &[VcsCapability::WorkingCopyChange],
    ) {
        record(
            &mut report,
            "working_copy_change",
            async {
                let wc = backend.change(&repo.id, &wc_id).await?;
                check(
                    wc.is_working_copy
                        && wc.is_mutable()
                        && !wc.diff.is_empty()
                        && wc_diff.is_none_or(|d| wc.diff == d),
                    "working_copy_change",
                    format!("{wc:?}"),
                )
            }
            .await,
        );
    }

    if gate(
        &mut report,
        caps,
        backend.name(),
        "staged_diff",
        &[VcsCapability::StagingIndex],
    ) {
        record(
            &mut report,
            "staged_diff",
            async {
                let diff = backend.diff(&repo.id, &ChangeId::new("STAGED")).await?;
                diff.validate()
            }
            .await,
        );
    }

    // Commit / record the working-copy change using the backend-specific hook.
    record(
        &mut report,
        "before_commit",
        scenario.hooks.before_commit(&repo.id),
    );
    let committed = match backend.commit(&repo.id, "conformance commit").await {
        Ok(change) => change,
        Err(err) => {
            record_check(&mut report, "commit", false, err.to_string());
            return report;
        }
    };
    record_check(
        &mut report,
        "commit",
        committed.title == "conformance commit" && !committed.id.as_str().is_empty(),
        format!("{committed:?}"),
    );
    record(
        &mut report,
        "committed_change",
        async {
            let loaded = backend
                .change(&repo.id, &ChangeId::new(committed.id.as_str()))
                .await?;
            loaded.diff.validate().and_then(|()| {
                check(
                    !loaded.diff.is_empty()
                        && loaded.diff.file(file).is_some_and(|f| {
                            f.hunks
                                .iter()
                                .any(|h| h.lines.iter().any(|l| l.text.contains("beta")))
                        }),
                    "committed_change",
                    "committed diff does not contain the working-copy file",
                )
            })
        }
        .await,
    );

    // Refs created by caller-specific setup.
    if let Some(name) = scenario.ref_name {
        if gate(
            &mut report,
            caps,
            backend.name(),
            "bookmarks",
            &[VcsCapability::Bookmarks],
        ) {
            record(
                &mut report,
                "bookmarks",
                async {
                    let bookmarks = backend.bookmarks(&repo.id).await?;
                    check(
                        bookmarks
                            .iter()
                            .any(|b| b.name == name && b.target.is_some()),
                        "bookmarks",
                        format!("missing bookmark {name}: {bookmarks:?}"),
                    )
                }
                .await,
            );
        }
        if gate(
            &mut report,
            caps,
            backend.name(),
            "branches",
            &[VcsCapability::Branches],
        ) {
            record(
                &mut report,
                "branches",
                async {
                    let branches = backend.branches(&repo.id).await?;
                    check(
                        branches.iter().any(|b| b.name == name),
                        "branches",
                        format!("missing branch {name}: {branches:?}"),
                    )
                }
                .await,
            );
        }
    }

    // Conflicts created by caller-specific setup.
    if let Some((rev, path)) = scenario.conflict {
        if gate(
            &mut report,
            caps,
            backend.name(),
            "conflicts_first_class",
            &[VcsCapability::FirstClassConflicts],
        ) {
            record(
                &mut report,
                "conflicts_first_class",
                async {
                    let conflicts = backend.conflicts(&repo.id, &ChangeId::new(rev)).await?;
                    check(
                        conflicts.iter().any(|c| {
                            c.path == path
                                && c.ours.is_some()
                                && c.theirs.is_some()
                                && c.base.is_some()
                        }),
                        "conflicts_first_class",
                        format!("missing 3-sided conflict at {path}: {conflicts:?}"),
                    )
                }
                .await,
            );
        }
        if gate(
            &mut report,
            caps,
            backend.name(),
            "conflicts_markers",
            &[VcsCapability::ConflictMarkers],
        ) && gate_absent(
            &mut report,
            caps,
            backend.name(),
            "conflicts_markers",
            &[VcsCapability::FirstClassConflicts],
        ) {
            record(
                &mut report,
                "conflicts_markers",
                async {
                    let conflicts = backend.conflicts(&repo.id, &ChangeId::new(rev)).await?;
                    check(
                        conflicts.iter().any(|c| c.path == path),
                        "conflicts_markers",
                        format!("missing conflict at {path}: {conflicts:?}"),
                    )
                }
                .await,
            );
        }
    }

    // Partial staging round-trip: stage an entire new file, then unstage it.
    if gate(
        &mut report,
        caps,
        backend.name(),
        "staging_round_trip",
        &[VcsCapability::PartialStaging, VcsCapability::StagingIndex],
    ) {
        let staging_file = "staging.txt";
        let staging_content = "one\ntwo\nthree\n";
        record(
            &mut report,
            "staging_round_trip",
            std::fs::write(root.join(staging_file), staging_content)
                .map_err(|err| CoreError::Backend(err.to_string())),
        );
        let selection = [HunkSelection {
            path: staging_file.to_owned(),
            hunk_index: 0,
            line_indices: None,
        }];
        record(
            &mut report,
            "staging_round_trip",
            async {
                backend.stage_hunks(&repo.id, &selection).await?;
                backend.unstage_hunks(&repo.id, &selection).await?;
                let content = std::fs::read_to_string(root.join(staging_file))
                    .map_err(|err| CoreError::Backend(err.to_string()))?;
                check(
                    content == staging_content,
                    "staging_round_trip",
                    "working-copy file changed during staging round-trip",
                )
            }
            .await,
        );
    }
    if gate_absent(
        &mut report,
        caps,
        backend.name(),
        "unsupported_staging",
        &[VcsCapability::PartialStaging],
    ) {
        record(
            &mut report,
            "unsupported_staging",
            async {
                let stage = backend.stage_hunks(&repo.id, &[]).await;
                let unstage = backend.unstage_hunks(&repo.id, &[]).await;
                match (stage, unstage) {
                    (
                        Err(CoreError::UnsupportedCapability { .. }),
                        Err(CoreError::UnsupportedCapability { .. }),
                    ) => Ok(()),
                    other => check(
                        false,
                        "unsupported_staging",
                        format!("expected UnsupportedCapability, got {other:?}"),
                    ),
                }
            }
            .await,
        );
    }

    // Operation log / reflog and undo run last so they observe the full scenario.
    record(
        &mut report,
        "prepare_undo",
        scenario.hooks.prepare_undo(&repo.id, root),
    );
    record(
        &mut report,
        "operations",
        async {
            let ops = backend.operations(&repo.id, 10).await?;
            check(
                !ops.is_empty()
                    && ops.iter().all(|o| o.timestamp > 0)
                    && ops.windows(2).all(|w| w[0].timestamp >= w[1].timestamp),
                "operations",
                format!("{ops:?}"),
            )
        }
        .await,
    );

    if gate(
        &mut report,
        caps,
        backend.name(),
        "undo_restores_state",
        &[VcsCapability::Undo],
    ) {
        record(
            &mut report,
            "undo_restores_state",
            async {
                let op = backend.undo(&repo.id, None).await?;
                check(
                    op.timestamp > 0 && !op.description.is_empty(),
                    "undo_restores_state",
                    format!("{op:?}"),
                )?;
                scenario.hooks.verify_undo(root)
            }
            .await,
        );
    }
    if gate(
        &mut report,
        caps,
        backend.name(),
        "undo_reflog",
        &[VcsCapability::Reflog],
    ) {
        record(
            &mut report,
            "undo_reflog",
            async {
                let ops = backend.operations(&repo.id, 10).await?;
                check(
                    ops.iter()
                        .any(|o| o.kind == OperationKind::Restore && o.parents.is_empty()),
                    "undo_reflog",
                    format!("no reflog restore snapshot in {ops:?}"),
                )
            }
            .await,
        );
    }
    if gate(
        &mut report,
        caps,
        backend.name(),
        "undo_op_log",
        &[VcsCapability::OpLog],
    ) {
        record(
            &mut report,
            "undo_op_log",
            async {
                let ops = backend.operations(&repo.id, 10).await?;
                check(
                    ops.iter().any(|o| !o.parents.is_empty()),
                    "undo_op_log",
                    format!("no op-log DAG parents in {ops:?}"),
                )
            }
            .await,
        );
    }

    report.print_summary();
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_summarizes_skips_pending_and_failures() {
        let mut report = ConformanceReport {
            backend: "git",
            checks: Vec::new(),
        };
        report.push("capabilities", CheckStatus::Passed);
        report.push(
            "bookmarks",
            CheckStatus::Skipped {
                reason: "lacks capability 'bookmarks'".to_owned(),
            },
        );
        report.push(
            "diff",
            CheckStatus::Pending {
                reason: "not implemented (#18)".to_owned(),
            },
        );
        report.push(
            "detect",
            CheckStatus::Failed {
                detail: "detect returned None".to_owned(),
            },
        );
        assert!(!report.all_passed());
        assert_eq!(report.passed().len(), 1);
        assert_eq!(report.skipped().len(), 1);
        assert_eq!(report.pending().len(), 1);
        assert_eq!(report.failures().len(), 1);
        let summary = report.summary();
        assert!(summary.contains("4 checks, 1 passed, 1 skipped, 1 pending, 1 failed"));
        assert!(summary.contains("SKIP bookmarks"));
        assert!(summary.contains("PENDING diff"));
        assert!(summary.contains("FAIL detect"));
    }

    #[test]
    fn stub_reason_recognizes_unimplemented_methods() {
        assert_eq!(
            stub_reason(&CoreError::Backend(
                "diff computation will land with the Changes view (#18)".to_owned()
            )),
            Some("VcsBackend::diff/change is not yet implemented (#18)")
        );
        assert_eq!(
            stub_reason(&CoreError::Backend("real backend failure".to_owned())),
            None
        );
    }

    #[test]
    fn check_helper_returns_backend_error() {
        assert!(check(true, "name", "unused").is_ok());
        assert!(matches!(
            check(false, "name", "bad"),
            Err(CoreError::Backend(_))
        ));
    }
}
