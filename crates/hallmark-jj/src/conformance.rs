//! Shareable backend conformance suite for `VcsBackend` implementations.
//!
//! The suite is intentionally backend-agnostic: it talks only to [`VcsBackend`]
//! and uses plain filesystem writes plus caller-supplied setup hooks for
//! backend-specific situations (conflicts, bookmarks/branches). Both `JjBackend`
//! (issue #32) and `GitBackend` (issue #37) can run the exact same checks by
//! calling [`run_all`] with their respective [`ConformanceScenario`].
//!
//! ```ignore
//! use hallmark_core::VcsKind;
//! use hallmark_jj::conformance::{ConformanceScenario, run_all};
//!
//! let report = run_all(
//!     &git_backend,
//!     &ConformanceScenario {
//!         root: fixture.path(),
//!         kind: VcsKind::Git,
//!         working_copy_id: "WORKTREE",
//!         ref_name: Some("main"),
//!         conflict: Some(("HEAD", "shared.txt")),
//!     },
//! )
//! .await;
//! report.assert_all_passed();
//! ```

use std::fmt::Write as _;
use std::path::Path;

use hallmark_core::{ChangeId, CoreError, Result, VcsBackend, VcsCapability, VcsKind};

/// Inputs from the caller that cannot be expressed through the shared trait alone.
#[derive(Clone, Debug)]
pub struct ConformanceScenario<'a> {
    /// Root of a freshly initialized repository for `backend`.
    pub root: &'a Path,
    /// Expected backend kind, used to check capability declarations.
    pub kind: VcsKind,
    /// Change id of the working-copy change (`"@"` for jj, `"WORKTREE"` for Git).
    pub working_copy_id: &'a str,
    /// Name of a bookmark or branch created by the caller before running the suite.
    pub ref_name: Option<&'a str>,
    /// `(revision id, path)` of a conflict created by the caller.
    pub conflict: Option<(&'a str, &'a str)>,
}

/// One check result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckResult {
    pub name: &'static str,
    pub passed: bool,
    pub detail: Option<String>,
}

/// Collection of conformance check results.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConformanceReport {
    pub checks: Vec<CheckResult>,
}

impl ConformanceReport {
    /// All failed checks.
    #[must_use]
    pub fn failures(&self) -> Vec<&CheckResult> {
        self.checks.iter().filter(|c| !c.passed).collect()
    }

    /// Whether every check passed.
    #[must_use]
    pub fn all_passed(&self) -> bool {
        self.failures().is_empty()
    }

    /// Format a human-readable summary of failures.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut out = format!(
            "{} checks, {} passed, {} failed",
            self.checks.len(),
            self.checks.iter().filter(|c| c.passed).count(),
            self.failures().len()
        );
        for failure in self.failures() {
            let _ = write!(
                out,
                "\n  - {}: {}",
                failure.name,
                failure.detail.as_deref().unwrap_or("failed")
            );
        }
        out
    }

    /// Panic with the failure summary, suitable for integration tests.
    pub fn assert_all_passed(&self) {
        assert!(self.all_passed(), "{}", self.summary());
    }

    fn push(&mut self, name: &'static str, result: Result<()>) {
        self.checks.push(CheckResult {
            name,
            passed: result.is_ok(),
            detail: result.err().map(|e| e.to_string()),
        });
    }
}

fn check(condition: bool, name: &'static str, detail: impl Into<String>) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(CoreError::Backend(format!("{name}: {}", detail.into())))
    }
}

/// Run all conformance checks applicable to `scenario`.
pub async fn run_all<B: VcsBackend + ?Sized>(
    backend: &B,
    scenario: &ConformanceScenario<'_>,
) -> ConformanceReport {
    let mut report = ConformanceReport::default();
    let root = scenario.root;
    let wc_id = ChangeId::new(scenario.working_copy_id);

    // Capability declarations must match the backend's model.
    let caps = backend.capabilities();
    let is_jj = scenario.kind == VcsKind::Jj;
    let cap_checks = [
        (VcsCapability::StagingIndex, !is_jj),
        (VcsCapability::PartialStaging, !is_jj),
        (VcsCapability::Stash, !is_jj),
        (VcsCapability::WorkingCopyChange, is_jj),
        (VcsCapability::Bookmarks, is_jj),
        (VcsCapability::Branches, !is_jj),
        (VcsCapability::OpLog, is_jj),
        (VcsCapability::Colocated, is_jj),
        (VcsCapability::FirstClassConflicts, is_jj),
        (VcsCapability::Split, is_jj),
        (VcsCapability::Absorb, is_jj),
        (VcsCapability::Undo, true),
        (VcsCapability::Push, true),
        (VcsCapability::Fetch, true),
        (VcsCapability::Worktrees, true),
    ];
    let cap_mismatches: Vec<String> = cap_checks
        .into_iter()
        .filter(|(cap, expected)| caps.supports_vcs(*cap) != *expected)
        .map(|(cap, expected)| format!("{cap} expected {expected}, got {}", caps.supports_vcs(cap)))
        .collect();
    report.push(
        "capabilities",
        check(
            cap_mismatches.is_empty(),
            "capabilities",
            cap_mismatches.join("; "),
        ),
    );

    let repo = match backend.detect(root).await {
        Ok(Some(repo)) => repo,
        Ok(None) => {
            report.push(
                "detect",
                Err(CoreError::Backend("detect returned None".to_owned())),
            );
            return report;
        }
        Err(e) => {
            report.push("detect", Err(e));
            return report;
        }
    };
    report.push(
        "detect",
        check(
            repo.kind == scenario.kind && path_matches(&repo.root, root),
            "detect",
            format!("{repo:?}"),
        ),
    );
    report.push(
        "open",
        async {
            let opened = backend.open(root).await?;
            check(opened.id == repo.id, "open", "repo id differs from detect")
        }
        .await,
    );
    report.push(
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
    report.push(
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

    // Working-copy diff: copy the expected content into the working tree.
    let file = "conformance.txt";
    let content = "alpha\nbeta\ngamma\n";
    let full_path = root.join(file);
    report.push(
        "working_copy_write",
        std::fs::write(&full_path, content).map_err(|e| CoreError::Backend(e.to_string())),
    );
    let wc_diff = match backend.diff(&repo.id, &wc_id).await {
        Ok(diff) => diff,
        Err(e) => {
            report.push("diff", Err(e));
            return report;
        }
    };
    report.push(
        "diff_validate",
        wc_diff.validate().and_then(|()| {
            check(
                wc_diff.file(file).is_some_and(|f| {
                    f.hunks
                        .iter()
                        .any(|h| h.lines.iter().any(|l| l.text.contains("beta")))
                }),
                "diff_validate",
                format!("missing working-copy diff for {file}: {:?}", wc_diff.files),
            )
        }),
    );
    report.push(
        "change_working_copy",
        async {
            let wc = backend.change(&repo.id, &wc_id).await?;
            check(
                wc.is_working_copy && wc.is_mutable() && !wc.diff.is_empty(),
                "change_working_copy",
                format!("{wc:?}"),
            )
        }
        .await,
    );

    // Commit / record the working-copy change.
    let committed = match backend.commit(&repo.id, "conformance commit").await {
        Ok(change) => change,
        Err(e) => {
            report.push("commit", Err(e));
            return report;
        }
    };
    report.push(
        "commit",
        check(
            committed.title == "conformance commit" && !committed.diff.is_empty(),
            "commit",
            format!("{committed:?}"),
        ),
    );
    report.push(
        "committed_diff",
        async {
            let loaded = backend
                .change(&repo.id, &ChangeId::new(committed.id.as_str()))
                .await?;
            loaded.diff.validate().and_then(|()| {
                check(
                    loaded.diff == wc_diff,
                    "committed_diff",
                    "committed diff does not match the working-copy diff",
                )
            })
        }
        .await,
    );

    // Refs created by caller-specific setup.
    if let Some(name) = scenario.ref_name {
        if caps.supports_vcs(VcsCapability::Bookmarks) {
            report.push(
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
        if caps.supports_vcs(VcsCapability::Branches) {
            report.push(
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
        report.push(
            "conflicts",
            async {
                let conflicts = backend.conflicts(&repo.id, &ChangeId::new(rev)).await?;
                check(
                    conflicts.iter().any(|c| c.path == path),
                    "conflicts",
                    format!("missing conflict at {path}: {conflicts:?}"),
                )
            }
            .await,
        );
    }

    // Staging is unsupported for backends without PartialStaging.
    report.push(
        "unsupported_staging",
        async {
            let result = backend.stage_hunks(&repo.id, &[]).await;
            if caps.supports_vcs(VcsCapability::PartialStaging) {
                result
            } else {
                match result {
                    Err(CoreError::UnsupportedCapability { .. }) => Ok(()),
                    other => check(
                        false,
                        "unsupported_staging",
                        format!("expected UnsupportedCapability, got {other:?}"),
                    ),
                }
            }
        }
        .await,
    );

    // Operation log and undo run last so they observe the full scenario.
    report.push(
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
    report.push(
        "undo",
        async {
            let op = backend.undo(&repo.id, None).await?;
            check(
                op.timestamp > 0 && !op.description.is_empty(),
                "undo",
                format!("{op:?}"),
            )
        }
        .await,
    );

    report
}

fn path_matches(actual: &str, expected: &Path) -> bool {
    let actual = std::path::Path::new(actual);
    actual == expected || std::fs::canonicalize(actual).ok() == std::fs::canonicalize(expected).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_formats_failures_for_assertions() {
        let mut report = ConformanceReport::default();
        report.checks.push(CheckResult {
            name: "detect",
            passed: true,
            detail: None,
        });
        report.checks.push(CheckResult {
            name: "operations",
            passed: false,
            detail: Some("empty op log".to_owned()),
        });
        assert!(!report.all_passed());
        assert_eq!(report.failures().len(), 1);
        let summary = report.summary();
        assert!(
            summary.contains("2 checks, 1 passed, 1 failed"),
            "{summary}"
        );
        assert!(summary.contains("operations: empty op log"), "{summary}");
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
