//! Safe assignment of Unassigned files, hunks and lines to lanes (#119).
//!
//! Assignment is capability-driven: a backend with a Git index uses whole-file or partial
//! staging (never touching working-tree bytes), while a working-copy-change backend without an
//! index maps assignment to `jj split` and unassignment to `jj restore` / operation-log undo.
//! Every record carries the exact staged selection needed to reverse the assignment without
//! guessing hunk indices in a changed diff, and conflict/divergence failures are surfaced to the
//! conflict resolver instead of silently dropping work.

use std::path::Path;

use hallmark_core::{CapabilitySet, HunkSelection, VcsCapability};
use serde::{Deserialize, Serialize};

use crate::lane_board::AssignmentGranularity;

/// Backend that applied an assignment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssignmentBackend {
    /// Git index (`git add` / `git apply --cached` through the bounded `ProcessPool`).
    #[default]
    GitIndex,
    /// jj working-copy split (`jj split` / `jj restore`).
    JjSplit,
}

impl AssignmentBackend {
    /// Plain-language label for status and accessibility text.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::GitIndex => "Git index",
            Self::JjSplit => "jj working copy",
        }
    }
}

/// How assignment writes must be performed for the active backend capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssignmentMode {
    /// Stage file/hunk/line selections in a Git index.
    GitIndex,
    /// Split the jj working-copy change by file/hunk/line.
    JjSplit,
    /// Active backend advertises neither staging nor a working-copy split.
    Denied,
}

/// Choose an assignment mode from explicit capability flags, never from a backend name (#33/#35).
#[must_use]
pub fn assignment_mode(caps: Option<&CapabilitySet>, jj_loaded: bool) -> AssignmentMode {
    let Some(caps) = caps else {
        return AssignmentMode::GitIndex;
    };
    let staging = caps.supports_vcs(VcsCapability::StagingIndex);
    let partial = caps.supports_vcs(VcsCapability::PartialStaging);
    let working_copy = caps.supports_vcs(VcsCapability::WorkingCopyChange);
    let split = caps.supports_vcs(VcsCapability::Split);
    if staging && partial {
        AssignmentMode::GitIndex
    } else if jj_loaded && !staging && !partial && working_copy && split {
        AssignmentMode::JjSplit
    } else {
        AssignmentMode::Denied
    }
}

/// Stable key identifying one assignment to one lane at one granularity.
#[must_use]
pub fn assignment_key(
    lane_id: &str,
    path: &str,
    granularity: AssignmentGranularity,
    hunk_index: Option<usize>,
    line_index: Option<usize>,
) -> String {
    format!(
        "{lane_id}\0{path}\0{}\0{}\0{}",
        granularity.label(),
        hunk_index.map_or_else(String::new, |i| i.to_string()),
        line_index.map_or_else(String::new, |i| i.to_string())
    )
}

/// Plain-language description of the assigned unit.
#[must_use]
pub fn assignment_label(
    path: &str,
    granularity: AssignmentGranularity,
    hunk_index: Option<usize>,
    line_index: Option<usize>,
) -> String {
    match (granularity, hunk_index, line_index) {
        (AssignmentGranularity::Line, _, Some(line)) => {
            format!("line {} of {path}", line + 1)
        }
        (AssignmentGranularity::Hunk, Some(hunk), _) => {
            format!("hunk {} of {path}", hunk + 1)
        }
        _ => path.to_owned(),
    }
}

/// `HunkSelection` for hunk/line granularity; `None` means whole-file staging.
#[must_use]
pub fn selection_for(
    granularity: AssignmentGranularity,
    hunk_index: Option<usize>,
    line_index: Option<usize>,
) -> Option<HunkSelection> {
    match granularity {
        AssignmentGranularity::File => None,
        AssignmentGranularity::Hunk | AssignmentGranularity::Line => Some(HunkSelection {
            path: String::new(),
            hunk_index: hunk_index?,
            line_indices: match granularity {
                AssignmentGranularity::Line => line_index.map(|index| vec![index]),
                AssignmentGranularity::File | AssignmentGranularity::Hunk => None,
            },
        }),
    }
}

/// One assignment from Unassigned to a lane, including the exact index selection to reverse it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssignmentRecord {
    pub key: String,
    pub lane_id: String,
    pub lane_title: String,
    pub path: String,
    pub granularity: AssignmentGranularity,
    pub hunk_index: Option<usize>,
    pub line_index: Option<usize>,
    /// Hunk index in the staged diff after assignment, for exact unassignment.
    pub staged_hunk_index: Option<usize>,
    /// Line indices in the staged hunk after assignment, for exact unassignment.
    pub staged_line_indices: Option<Vec<usize>>,
    /// Isolated lane worktree root, when the assignment targeted a linked worktree.
    pub worktree_path: Option<String>,
    pub backend: AssignmentBackend,
}

impl AssignmentRecord {
    /// Create a record with a derived stable key.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        lane_id: impl Into<String>,
        lane_title: impl Into<String>,
        path: impl Into<String>,
        granularity: AssignmentGranularity,
        hunk_index: Option<usize>,
        line_index: Option<usize>,
        worktree_path: Option<String>,
        backend: AssignmentBackend,
    ) -> Self {
        let (lane_id, lane_title, path) = (lane_id.into(), lane_title.into(), path.into());
        let key = assignment_key(&lane_id, &path, granularity, hunk_index, line_index);
        Self {
            key,
            lane_id,
            lane_title,
            path,
            granularity,
            hunk_index,
            line_index,
            staged_hunk_index: None,
            staged_line_indices: None,
            worktree_path,
            backend,
        }
    }

    /// Plain-language description of this assignment.
    #[must_use]
    pub fn label(&self) -> String {
        assignment_label(
            &self.path,
            self.granularity,
            self.hunk_index,
            self.line_index,
        )
    }
}

/// Serde-safe assignment ledger and surfaced conflict explanations.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssignmentState {
    pub records: Vec<AssignmentRecord>,
    /// Plain-language conflict explanations returned by the conflict resolver.
    pub conflicts: Vec<String>,
    pub last_error: Option<String>,
}

impl AssignmentState {
    /// Insert or replace an assignment by its stable key.
    pub fn record(&mut self, record: AssignmentRecord) {
        self.records.retain(|existing| existing.key != record.key);
        self.records.push(record);
        self.last_error = None;
    }

    /// Remove and return one assignment by key.
    pub fn remove(&mut self, key: &str) -> Option<AssignmentRecord> {
        let position = self.records.iter().position(|record| record.key == key)?;
        Some(self.records.remove(position))
    }

    /// All assignments targeting `lane_id`.
    #[must_use]
    pub fn records_for_lane(&self, lane_id: &str) -> Vec<&AssignmentRecord> {
        self.records
            .iter()
            .filter(|record| record.lane_id == lane_id)
            .collect()
    }

    /// First assignment for `path`, if any.
    #[must_use]
    pub fn find_for_path(&self, path: &str) -> Option<&AssignmentRecord> {
        self.records.iter().find(|record| record.path == path)
    }

    /// Record conflict explanations surfaced by the resolver.
    pub fn set_conflicts(&mut self, conflicts: Vec<String>) {
        self.conflicts = conflicts;
    }

    pub fn clear_conflicts(&mut self) {
        self.conflicts.clear();
    }
}

/// Exact bytes of `path` in `root`, or `None` when the file does not exist.
///
/// Rejects path traversal so assignment safety checks never read outside the repository.
pub fn working_tree_bytes(root: &Path, path: &str) -> Result<Option<Vec<u8>>, String> {
    let safe = hallmark_git::paths::validate_rel_path(path).map_err(|e| e.to_string())?;
    let full = root.join(safe);
    if !full.exists() {
        return Ok(None);
    }
    std::fs::read(&full)
        .map(Some)
        .map_err(|e| format!("cannot read working-tree bytes for {path}: {e}"))
}

/// FNV-1a digest used to verify exact working-tree bytes before and after an assignment.
#[must_use]
pub fn bytes_digest(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_core::CapabilitySet;

    #[test]
    fn assignment_mode_reads_capability_flags_not_backend_names() {
        assert_eq!(assignment_mode(None, false), AssignmentMode::GitIndex);
        assert_eq!(
            assignment_mode(
                Some(&CapabilitySet::vcs(hallmark_core::VcsCapabilities::git())),
                false
            ),
            AssignmentMode::GitIndex
        );
        assert_eq!(
            assignment_mode(
                Some(&CapabilitySet::vcs(hallmark_core::VcsCapabilities::jj())),
                true
            ),
            AssignmentMode::JjSplit
        );
        assert_eq!(
            assignment_mode(
                Some(&CapabilitySet::vcs(hallmark_core::VcsCapabilities::jj())),
                false
            ),
            AssignmentMode::Denied
        );
        assert_eq!(
            assignment_mode(
                Some(&CapabilitySet::vcs(hallmark_core::VcsCapabilities::none())),
                true
            ),
            AssignmentMode::Denied
        );
    }

    #[test]
    fn record_roundtrip_preserves_exact_reverse_selection() {
        let mut ledger = AssignmentState::default();
        let mut record = AssignmentRecord::new(
            "lane-1",
            "feature",
            "src/lib.rs",
            AssignmentGranularity::Line,
            Some(2),
            Some(3),
            Some("/tmp/worktree".to_owned()),
            AssignmentBackend::GitIndex,
        );
        record.staged_hunk_index = Some(1);
        record.staged_line_indices = Some(vec![4]);
        ledger.record(record.clone());
        assert_eq!(ledger.records_for_lane("lane-1").len(), 1);
        assert_eq!(ledger.remove(&record.key), Some(record));
        assert!(ledger.records.is_empty());
    }

    #[test]
    fn selection_for_matches_granularity() {
        assert_eq!(
            selection_for(AssignmentGranularity::File, Some(0), Some(0)),
            None
        );
        assert_eq!(
            selection_for(AssignmentGranularity::Hunk, Some(1), Some(2)),
            Some(HunkSelection {
                path: String::new(),
                hunk_index: 1,
                line_indices: None,
            })
        );
        assert_eq!(
            selection_for(AssignmentGranularity::Line, Some(1), Some(2)),
            Some(HunkSelection {
                path: String::new(),
                hunk_index: 1,
                line_indices: Some(vec![2]),
            })
        );
    }

    #[test]
    fn bytes_digest_detects_any_byte_change() {
        assert_eq!(bytes_digest(b"a\r\nb"), bytes_digest(b"a\r\nb"));
        assert_ne!(bytes_digest(b"a\r\nb"), bytes_digest(b"a\nb"));
        assert_ne!(bytes_digest(&[0, 1, 2]), bytes_digest(&[0, 1, 3]));
    }

    #[test]
    fn working_tree_bytes_rejects_traversal() {
        assert!(working_tree_bytes(Path::new("/tmp"), "../secret").is_err());
        assert!(working_tree_bytes(Path::new("/tmp"), "nested/../../secret").is_err());
    }
}
