//! First-class jj conflicts mapped onto the shared [`Conflict`] type.

use std::path::Path;

use hallmark_core::{ChangeId, Conflict, ConflictStatus, CoreError, Result};
use serde::Deserialize;

use crate::cli::JjCli;
use crate::template;

/// One row of [`template::FILE_LIST`].
#[derive(Clone, Debug, Deserialize)]
pub struct FileListEntry {
    pub path: String,
    #[serde(default)]
    pub conflict: bool,
    #[serde(default)]
    pub file_type: String,
    #[serde(default)]
    pub sides: u64,
}

/// Parse jj's materialized conflict markers into shared [`Conflict`] values.
///
/// Handles both the plain multi-side form (`%%%%%%% base`, `+++++++ side1`, ...)
/// and the diff form (`%%%%%%% diff from:`, `\\\\\\\ to:`, `-`/`+` lines).
pub fn parse_materialized(text: &str, path: &str, change_id: &ChangeId) -> Vec<Conflict> {
    let mut out = Vec::new();
    let mut ours: Vec<String> = Vec::new();
    let mut theirs: Vec<String> = Vec::new();
    let mut base: Vec<String> = Vec::new();
    let mut start: Option<u64> = None;
    let mut state = State::Outside;
    let mut seen_base = false;
    let mut seen_ours = false;
    let mut index = 0_usize;

    for (i, line) in split_lines(text).iter().enumerate() {
        let line_no = (i + 1) as u64;
        if line.starts_with("<<<<<<< conflict ") {
            ours.clear();
            theirs.clear();
            base.clear();
            start = Some(line_no);
            seen_base = false;
            seen_ours = false;
            state = State::Outside;
            continue;
        }
        if line.starts_with(">>>>>>> conflict ") {
            if let Some(marker_start) = start.take() {
                index += 1;
                out.push(Conflict {
                    id: format!("{change_id}:{path}:{index}"),
                    path: path.to_owned(),
                    change_id: change_id.clone(),
                    status: ConflictStatus::Unresolved,
                    marker_start: Some(marker_start),
                    marker_end: Some(line_no),
                    ours: non_empty_join(&ours),
                    theirs: non_empty_join(&theirs),
                    base: non_empty_join(&base),
                    resolved_text: None,
                    preferred_side: None,
                });
            }
            state = State::Outside;
            continue;
        }
        if start.is_none() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("%%%%%%% ") {
            if rest.starts_with("diff from:") {
                state = State::BaseDiff;
            } else {
                base.push(rest.to_owned());
                seen_base = true;
                state = State::Base;
            }
            continue;
        }
        if line.starts_with("\\\\\\\\\\\\\\") {
            state = State::OursDiff;
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++++++ ") {
            if !seen_ours && ours.is_empty() && state != State::BaseDiff && state != State::OursDiff
            {
                ours.push(rest.to_owned());
                seen_ours = true;
                state = State::Ours;
            } else {
                theirs.push(rest.to_owned());
                state = State::Theirs;
            }
            continue;
        }
        match state {
            State::BaseDiff | State::OursDiff => {
                if let Some(rest) = line.strip_prefix('-') {
                    base.push(rest.to_owned());
                    seen_base = true;
                } else if let Some(rest) = line.strip_prefix('+') {
                    ours.push(rest.to_owned());
                    seen_ours = true;
                }
            }
            State::Base => base.push((*line).to_owned()),
            State::Ours => ours.push((*line).to_owned()),
            State::Theirs => theirs.push((*line).to_owned()),
            State::Outside => {}
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Outside,
    Base,
    BaseDiff,
    Ours,
    OursDiff,
    Theirs,
}

fn non_empty_join(lines: &[String]) -> Option<String> {
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

/// List conflicts in `rev` by combining `jj file list` and materialized conflict markers.
pub fn conflicts_in_rev(
    cli: &JjCli,
    root: &Path,
    rev: &str,
    change_id: &ChangeId,
) -> Result<Vec<Conflict>> {
    let entries: Vec<FileListEntry> = cli.json_lines(
        root,
        &["file", "list", "-r", rev, "-T", template::FILE_LIST],
    )?;
    let mut out = Vec::new();
    for entry in entries
        .into_iter()
        .filter(|e| e.conflict || e.file_type == "conflict")
    {
        let materialized = cli.output(root, &["file", "show", "-r", rev, "--", &entry.path])?;
        out.extend(parse_materialized(&materialized, &entry.path, change_id));
        if out.last().is_none_or(|c| c.path != entry.path) {
            // Conflict markers could not be parsed; still surface the conflict path.
            out.push(Conflict {
                id: format!("{change_id}:{}:1", entry.path),
                path: entry.path,
                change_id: change_id.clone(),
                status: ConflictStatus::Unresolved,
                marker_start: None,
                marker_end: None,
                ours: None,
                theirs: None,
                base: None,
                resolved_text: None,
                preferred_side: None,
            });
        }
    }
    Ok(out)
}

/// Validate that a repo-relative conflict path cannot escape the working tree.
pub(crate) fn safe_relative_path(path: &str) -> Result<&str> {
    if path.is_empty()
        || std::path::Path::new(path).is_absolute()
        || path.split('/').any(|part| part == "..")
    {
        return Err(CoreError::Backend(format!(
            "unsafe repository-relative path: {path}"
        )));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_diff_form_conflict_with_base_ours_and_theirs() {
        let text = concat!(
            "<<<<<<< conflict 1 of 1\n",
            "%%%%%%% diff from: ustyvrrm 923a5af1 \"base\"\n",
            "\\\\\\\\\\\\\\        to: vqmztrst 344e87d0 \"left\"\n",
            "-base\n",
            "+left\n",
            "+++++++ lplspxmu a17a221b \"right\"\n",
            "right\n",
            ">>>>>>> conflict 1 of 1 ends\n",
        );
        let conflicts = parse_materialized(text, "shared.txt", &ChangeId::new("abc123"));
        assert_eq!(conflicts.len(), 1);
        let c = &conflicts[0];
        assert_eq!(c.id, "abc123:shared.txt:1");
        assert_eq!(c.path, "shared.txt");
        assert_eq!(c.status, ConflictStatus::Unresolved);
        assert_eq!(c.marker_start, Some(1));
        assert_eq!(c.marker_end, Some(8));
        assert_eq!(c.base.as_deref(), Some("base"));
        assert_eq!(c.ours.as_deref(), Some("left"));
        assert_eq!(c.theirs.as_deref(), Some("right"));
    }

    #[test]
    fn parses_plain_multiside_conflict() {
        let text = concat!(
            "<<<<<<< conflict 1 of 1\n",
            "%%%%%%% base\n",
            "base\n",
            "+++++++ side 1\n",
            "left\n",
            "+++++++ side 2\n",
            "right\n",
            ">>>>>>> conflict 1 of 1 ends\n",
        );
        let conflicts = parse_materialized(text, "f.txt", &ChangeId::new("@"));
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].base.as_deref(), Some("base"));
        assert_eq!(conflicts[0].ours.as_deref(), Some("left"));
        assert_eq!(conflicts[0].theirs.as_deref(), Some("right"));
    }

    #[test]
    fn rejects_unsafe_paths() {
        assert!(safe_relative_path("a/b.txt").is_ok());
        assert!(safe_relative_path("../secret").is_err());
        assert!(safe_relative_path("/etc/passwd").is_err());
    }
}
