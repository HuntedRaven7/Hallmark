//! Property-based invariants for diff, staging and undo (#71).
//!
//! All properties use [`hallmark_conformance::pbt::config`] with a fixed seed, so
//! shrinking produces deterministic, readable repros on Linux, macOS and Windows.
//! Coverage:
//! - hunk patches apply cleanly and invert (LF, CRLF, no-newline-at-EOF);
//! - rendered unified diffs parse into valid `Diff` values and round-trip;
//! - file, hunk and line stage/unstage inverses against a real Git index;
//! - undo restores the prior state (Git discard/reflog and jj op log);
//! - merge and conflict-resolution invariants on generated 3-way edits.

#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashMap};
use std::fs;

use hallmark_conformance::pbt;
use hallmark_core::{
    ChangeId, ConflictResolution, Hunk, HunkSelection, LineKind, OperationId, VcsBackend,
    VcsCapabilities, VcsCapability,
};
use hallmark_git::{DiscardApproval, GitBackend, process::block_on};
use hallmark_jj::JjBackend;
use hallmark_jj::diff::{DiffEntry, parse_git_diff};
use hallmark_test::git::{GitFixture, GitRepo};
use hallmark_test::jj::{JjFixture, is_available};
use hallmark_test::strategy::{DiffLineKind, DiffSpec, diff_spec, text_content, text_line};
use proptest::prelude::*;

fn sel(path: &str, hunk_index: usize, line_indices: Option<Vec<usize>>) -> HunkSelection {
    HunkSelection {
        path: path.to_owned(),
        hunk_index,
        line_indices,
    }
}

/// Split raw bytes into lines, keeping each line's trailing `\n` (if present).
fn split_eol(data: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut start = 0;
    for index in 0..data.len() {
        if data[index] == b'\n' {
            out.push(data[start..=index].to_vec());
            start = index + 1;
        }
    }
    if start < data.len() {
        out.push(data[start..].to_vec());
    }
    out
}

/// Independent oracle for the index contents after staging a hunk or line subset.
fn expected_staged_index(
    base: &[u8],
    work: &[u8],
    hunk: &Hunk,
    selected: Option<&BTreeSet<usize>>,
) -> Vec<u8> {
    let base_lines = split_eol(base);
    let work_lines = split_eol(work);
    let start = usize::try_from(hunk.old_range.start.saturating_sub(1)).unwrap_or(0);
    let old_count = usize::try_from(hunk.old_range.count).unwrap_or(0);
    let mut out: Vec<u8> = Vec::new();
    for line in base_lines.iter().take(start) {
        out.extend_from_slice(line);
    }
    for (index, line) in hunk.lines.iter().enumerate() {
        let chosen = selected.is_none_or(|indices| indices.contains(&index));
        match line.kind {
            LineKind::Context => {
                if let Some(old) = line.old_line
                    && let Some(raw) = base_lines.get(old as usize - 1)
                {
                    out.extend_from_slice(raw);
                }
            }
            LineKind::Removed => {
                if !chosen
                    && let Some(old) = line.old_line
                    && let Some(raw) = base_lines.get(old as usize - 1)
                {
                    out.extend_from_slice(raw);
                }
            }
            LineKind::Added => {
                if chosen
                    && let Some(new) = line.new_line
                    && let Some(raw) = work_lines.get(new as usize - 1)
                {
                    out.extend_from_slice(raw);
                }
            }
        }
    }
    for line in base_lines.iter().skip(start + old_count) {
        out.extend_from_slice(line);
    }
    out
}

/// Map selected change lines from the unstaged hunk onto the staged hunk by
/// `(kind, text)` pairs so an unstage selection addresses the same edits.
fn map_selected_lines(from: &Hunk, selected: &BTreeSet<usize>, to: &Hunk) -> BTreeSet<usize> {
    let mut counts: HashMap<(LineKind, &str), usize> = HashMap::new();
    for &index in selected {
        if let Some(line) = from.lines.get(index)
            && line.kind != LineKind::Context
        {
            *counts.entry((line.kind, line.text.as_str())).or_default() += 1;
        }
    }
    let mut mapped = BTreeSet::new();
    for (index, line) in to.lines.iter().enumerate() {
        if line.kind == LineKind::Context {
            continue;
        }
        let entry = counts.entry((line.kind, line.text.as_str())).or_default();
        if *entry > 0 {
            *entry -= 1;
            mapped.insert(index);
        }
    }
    mapped
}

fn index_blob(repo: &GitRepo, path: &str) -> Option<Vec<u8>> {
    let out = repo
        .git_raw(["show", &format!(":{path}")])
        .expect("git show");
    out.success().then_some(out.stdout.into_bytes())
}

fn setup_jj_identity(fixture: &JjFixture) {
    fixture
        .jj(["config", "set", "--repo", "user.name", "Hallmark Test"])
        .unwrap();
    fixture
        .jj([
            "config",
            "set",
            "--repo",
            "user.email",
            "test@hallmark.invalid",
        ])
        .unwrap();
}

fn skip_without_jj(label: &str) -> bool {
    if is_available() {
        false
    } else {
        eprintln!("SKIP {label}: jj not on PATH");
        true
    }
}

fn single_file_diff() -> impl Strategy<Value = DiffSpec> {
    diff_spec().prop_map(|mut spec| {
        spec.new_path = spec.old_path.clone();
        spec.binary = false;
        spec
    })
}

/// Render a generated single-file diff with LF-terminated headers (as Git and jj
/// emit even for CRLF file contents) and preserved body line endings.
fn render_generated_diff(spec: &DiffSpec) -> String {
    let path = &spec.old_path;
    let eol = spec.line_ending.as_str();
    let old_count = spec
        .lines
        .iter()
        .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Removed))
        .count();
    let new_count = spec
        .lines
        .iter()
        .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Added))
        .count();
    let mut out = format!(
        "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,{old_count} +1,{new_count} @@\n"
    );
    for (index, line) in spec.lines.iter().enumerate() {
        out.push(line.kind.prefix());
        out.push_str(&line.text);
        if !(spec.no_newline_at_eof && index + 1 == spec.lines.len()) {
            out.push_str(eol);
        }
    }
    out
}

/// Construct the jj 2-sided conflict `base -> ours`, `base -> theirs`, merge.
fn jj_conflict(fixture: &JjFixture, base: &str, ours: &str, theirs: &str) {
    fixture.write_text("shared.txt", base).unwrap();
    fixture.describe("base").unwrap();
    fixture.new_change().unwrap();
    fixture.write_text("shared.txt", ours).unwrap();
    fixture.describe("ours").unwrap();
    let ours_id = fixture
        .jj(["log", "--no-graph", "-r", "@", "-T", "change_id ++ \"\\n\""])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    fixture.jj(["new", "@-"]).unwrap();
    fixture.write_text("shared.txt", theirs).unwrap();
    fixture.describe("theirs").unwrap();
    let theirs_id = fixture
        .jj(["log", "--no-graph", "-r", "@", "-T", "change_id ++ \"\\n\""])
        .unwrap()
        .stdout
        .trim()
        .to_owned();
    fixture
        .jj(["new", &ours_id, &theirs_id, "-m", "merge"])
        .unwrap();
}

proptest! {
    #![proptest_config(pbt::config(64))]

    /// Hunk patches apply cleanly to generated old text and invert exactly,
    /// including CRLF line endings and files without a trailing newline.
    #[test]
    fn hunk_patch_and_inverse_round_trip(edit in pbt::text_edit()) {
        prop_assert!(edit.hunk.validate().is_ok());
        prop_assume!(!edit.old.is_empty() && !edit.new.is_empty());
        prop_assert_eq!(
            &edit.hunk.apply_to_lines(&edit.old_lines).expect("apply hunk lines"),
            &edit.new_lines
        );
        prop_assert_eq!(
            &edit.hunk.apply_to_text(&edit.old).expect("apply hunk"),
            &edit.new
        );
        prop_assert_eq!(
            &edit.hunk
                .reversed()
                .apply_to_text(&edit.new)
                .expect("apply inverse"),
            &edit.old
        );
        prop_assert_eq!(&edit.hunk.reversed().reversed().lines, &edit.hunk.lines);
        prop_assert_eq!(edit.hunk.old_lines(), edit.old_lines.iter().map(String::as_str).collect::<Vec<_>>());
        prop_assert_eq!(edit.hunk.new_lines(), edit.new_lines.iter().map(String::as_str).collect::<Vec<_>>());
        prop_assert_eq!(edit.hunk.additions() + edit.hunk.deletions() > 0, edit.old != edit.new);
    }

    /// Generated unified diff text parses into a valid `Diff` whose hunks are
    /// patch inverses, preserving CRLF and no-newline-at-EOF endings.
    #[test]
    fn rendered_unified_diff_parses_and_inverts(spec in single_file_diff()) {
        let path = spec.old_path.clone();
        let raw = render_generated_diff(&spec);
        let entry = DiffEntry {
            path: path.clone(),
            status: "modified".to_owned(),
            source_type: "file".to_owned(),
            target_type: "file".to_owned(),
            source_executable: false,
            target_executable: false,
            source_conflict: false,
            target_conflict: false,
        };
        let diff = parse_git_diff(&raw, &[entry]).expect("parse generated unified diff");
        prop_assert!(diff.validate().is_ok());
        let Some(file) = diff.file(&path) else {
            prop_assert!(spec.lines.is_empty());
            return Ok(());
        };
        if file.hunks.is_empty() {
            prop_assert!(spec.lines.is_empty());
            return Ok(());
        }
        prop_assert_eq!(file.hunks.len(), 1);
        let hunk = &file.hunks[0];
        prop_assert!(hunk.validate().is_ok());
        let old_lines: Vec<String> = hunk.old_lines().into_iter().map(str::to_owned).collect();
        let new_lines: Vec<String> = hunk.new_lines().into_iter().map(str::to_owned).collect();
        let old = pbt::render_content(&old_lines, spec.no_newline_at_eof);
        let new = pbt::render_content(&new_lines, spec.no_newline_at_eof);
        prop_assume!(
            !old.is_empty()
                && !new.is_empty()
                && !(old_lines.len() == 1 && old_lines[0].is_empty())
                && !(new_lines.len() == 1 && new_lines[0].is_empty()),
            "empty side is ambiguous for apply_to_text"
        );
        if !old_lines.is_empty() || !new_lines.is_empty() {
            prop_assert_eq!(&hunk.apply_to_text(&old).expect("apply parsed hunk"), &new);
            prop_assert_eq!(
                &hunk.reversed().apply_to_text(&new).expect("reverse parsed hunk"),
                &old
            );
        }
        let stats = diff.stats();
        prop_assert_eq!(stats.files_changed, 1);
        prop_assert_eq!(stats.additions, hunk.additions());
        prop_assert_eq!(stats.deletions, hunk.deletions());
    }
}

proptest! {
    #![proptest_config(pbt::config(16))]

    /// File, hunk and line selections round-trip through the Git index via
    /// `VcsBackend::stage_hunks` / `unstage_hunks` on generated text edits.
    #[test]
    fn stage_unstage_round_trip_file_hunk_and_line(
        edit in pbt::text_edit(),
        selection_kind in 0_u8..3,
        take_second_line in any::<bool>(),
    ) {
        prop_assume!(edit.old != edit.new, "no edit to stage");
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("pbt-stage").expect("init");
        repo.write_text("f.txt", &edit.old).expect("write base");
        repo.commit_all("base").expect("commit base");
        repo.write_text("f.txt", &edit.new).expect("write edit");

        let backend = GitBackend::new();
        let id = block_on(backend.open(repo.path())).expect("open").id;
        let diff = block_on(backend.unstaged_diff(&id)).expect("unstaged diff");
        prop_assert!(diff.validate().is_ok());
        let file = diff.file("f.txt").expect("file diff");
        prop_assert_eq!(file.hunks.len(), 1, "expected single hunk for {:?}", edit);
        let hunk = &file.hunks[0];

        let (selection, expected_index) = match selection_kind {
            0 => (sel("f.txt", 0, None), edit.new.clone().into_bytes()),
            1 => (sel("f.txt", 0, None), edit.new.clone().into_bytes()),
            _ => {
                let added: BTreeSet<usize> = hunk
                    .lines
                    .iter()
                    .enumerate()
                    .filter(|(_, line)| line.kind == LineKind::Added)
                    .map(|(index, _)| index)
                    .collect();
                let chosen: BTreeSet<usize> = if take_second_line {
                    added.into_iter().skip(1).collect()
                } else {
                    added
                };
                let expected = expected_staged_index(
                    edit.old.as_bytes(),
                    edit.new.as_bytes(),
                    hunk,
                    Some(&chosen),
                );
                let indices: Vec<usize> = chosen.into_iter().collect();
                (sel("f.txt", 0, Some(indices)), expected)
            }
        };

        block_on(backend.stage_hunks(&id, std::slice::from_ref(&selection))).expect("stage_hunks");
        prop_assert_eq!(index_blob(&repo, "f.txt"), Some(expected_index));
        prop_assert_eq!(
            fs::read(repo.path().join("f.txt")).expect("worktree"),
            edit.new.as_bytes(),
            "staging must not modify the working tree"
        );

        // Unstage the same edits using indices from the staged diff.
        let staged = block_on(backend.staged_diff(&id)).expect("staged diff");
        prop_assert!(staged.validate().is_ok());
        if !staged.is_empty() {
            let staged_hunk = &staged.file("f.txt").expect("staged file").hunks[0];
            let unstage_selection = match &selection.line_indices {
                None => sel("f.txt", 0, None),
                Some(indices) => {
                    let chosen: BTreeSet<usize> = indices.iter().copied().collect();
                    let mapped = map_selected_lines(hunk, &chosen, staged_hunk);
                    sel("f.txt", 0, Some(mapped.into_iter().collect()))
                }
            };
            block_on(backend.unstage_hunks(&id, &[unstage_selection])).expect("unstage_hunks");
        }
        prop_assert_eq!(index_blob(&repo, "f.txt"), Some(edit.old.clone().into_bytes()));
        prop_assert_eq!(
            fs::read(repo.path().join("f.txt")).expect("worktree"),
            edit.new.as_bytes()
        );
    }

    /// Git recoverable discard + reflog-style undo restores the exact prior
    /// working-tree bytes, including CRLF and no-newline-at-EOF content.
    #[test]
    fn git_undo_restores_prior_state(spec in pbt::text_edit()) {
        prop_assume!(!spec.old.is_empty() && spec.old != spec.new);
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("pbt-undo").expect("init");
        repo.write_text("f.txt", &spec.old).expect("write base");
        repo.commit_all("base").expect("commit base");
        repo.write_text("f.txt", &spec.new).expect("write modified");

        let backend = GitBackend::new();
        let id = block_on(backend.open(repo.path())).expect("open").id;
        let snapshot = block_on(backend.discard_file(&id, "f.txt", DiscardApproval::Confirmed))
            .expect("discard creates snapshot");
        prop_assert_eq!(
            fs::read(repo.path().join("f.txt")).expect("discarded worktree"),
            spec.old.as_bytes()
        );
        let ops = block_on(VcsBackend::operations(&backend, &id, 10)).expect("operations");
        prop_assert!(ops.iter().any(|op| op.id == snapshot.operation_id()));

        let undone = block_on(backend.undo_discard(&id, Some(&OperationId::new(snapshot.id.clone()))))
            .expect("undo discard restores snapshot");
        prop_assert!(undone.consumed);
        prop_assert_eq!(
            fs::read(repo.path().join("f.txt")).expect("restored worktree"),
            spec.new.as_bytes()
        );
    }

    /// jj op-log undo (`jj op restore`) restores the prior working-copy state.
    #[test]
    fn jj_op_log_undo_restores_prior_state(base in text_content(), modified in text_content()) {
        if skip_without_jj("jj op-log undo PBT") {
            return Ok(());
        }
        let Ok(base_text) = String::from_utf8(base) else {
            return Ok(());
        };
        let Ok(modified_text) = String::from_utf8(modified) else {
            return Ok(());
        };
        prop_assume!(base_text != modified_text);
        let Some(fixture) = JjFixture::new().expect("jj fixture") else {
            return Ok(());
        };
        setup_jj_identity(&fixture);
        let backend = JjBackend::new().expect("jj backend");
        let id = block_on(backend.open(fixture.repo())).expect("open jj").id;
        assert!(VcsCapabilities::jj().get(VcsCapability::OpLog));

        fixture.write_text("f.txt", &base_text).unwrap();
        fixture.describe("base").unwrap();
        let ops = block_on(backend.operations(&id, 1)).expect("op log");
        let op_before = ops.first().expect("base operation").id.clone();
        prop_assert!(!op_before.as_str().is_empty());

        fixture.write_text("f.txt", &modified_text).unwrap();
        fixture.describe("modified").unwrap();
        prop_assert_eq!(
            fs::read_to_string(fixture.repo().join("f.txt")).expect("modified file"),
            modified_text
        );

        let restored = block_on(backend.undo(&id, Some(&op_before)))
            .expect("restore to base operation");
        prop_assert!(!restored.description.is_empty());
        prop_assert_eq!(
            fs::read_to_string(fixture.repo().join("f.txt")).expect("restored file"),
            base_text
        );
    }
}

proptest! {
    #![proptest_config(pbt::config(12))]

    /// Merging independent generated single-line edits produces the exact
    /// composition of both hunks (verified via `Hunk::apply_to_lines`).
    #[test]
    fn git_disjoint_merge_applies_both_edits(
        base_lines in prop::collection::vec(text_line(), 6..=10),
        left_index in 0_usize..2,
        right_index in 4_usize..6,
        left_text in text_line(),
        right_text in text_line(),
    ) {
        let base: Vec<String> = base_lines.into_iter().map(|line| format!("{line}\n")).collect();
        let mut left = base.clone();
        let mut right = base.clone();
        left[left_index] = format!("{left_text}\n");
        right[right_index] = format!("{right_text}\n");
        prop_assume!(left != right && left[left_index] != base[left_index] && right[right_index] != base[right_index]);

        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("pbt-merge").expect("init");
        repo.write_text("f.txt", &base.concat()).expect("write base");
        repo.commit_all("base").expect("commit base");
        repo.create_branch("other").expect("branch other");
        repo.checkout("other").expect("checkout other");
        repo.write_text("f.txt", &left.concat()).expect("write left");
        repo.commit_all("left").expect("commit left");
        repo.checkout("main").expect("checkout main");
        repo.write_text("f.txt", &right.concat()).expect("write right");
        repo.commit_all("right").expect("commit right");

        let outcome = repo.merge("other").expect("merge");
        prop_assert_eq!(
            outcome,
            hallmark_test::git::MergeOutcome::Clean(repo.head().expect("head"))
        );
        let merged = fs::read_to_string(repo.path().join("f.txt")).expect("merged file");

        // Cross-check with core hunk application on the base lines.
        let base_text: Vec<String> = base
            .iter()
            .map(|line| line.trim_end_matches('\n').to_owned())
            .collect();
        let left_hunk = Hunk::from_parts(
            left_index as u64 + 1,
            left_index as u64 + 1,
            None,
            &[(LineKind::Removed, &base_text[left_index]),
              (LineKind::Added, left[left_index].trim_end_matches('\n'))],
        );
        let after_left = left_hunk.apply_to_lines(&base_text).expect("apply left hunk");
        let right_hunk = Hunk::from_parts(
            right_index as u64 + 1,
            right_index as u64 + 1,
            None,
            &[(LineKind::Removed, &base_text[right_index]),
              (LineKind::Added, right[right_index].trim_end_matches('\n'))],
        );
        let expected = right_hunk.apply_to_lines(&after_left).expect("apply right hunk");
        prop_assert_eq!(
            merged,
            expected
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>()
        );

        let backend = GitBackend::new();
        let id = block_on(backend.open(repo.path())).expect("open").id;
        let status = block_on(backend.status(&id)).expect("status");
        prop_assert!(status.is_clean(), "dirty status after clean merge: {}", status.to_porcelain());
    }
}

proptest! {
    #![proptest_config(pbt::config(8))]

    /// First-class jj conflicts resolve to the selected side/base/both/custom
    /// content and leave no unresolved conflicts behind.
    #[test]
    fn jj_conflict_resolution_invariants(
        base in text_line(),
        ours in text_line(),
        theirs in text_line(),
        resolution in 0_u8..5,
    ) {
        if skip_without_jj("jj conflict resolution PBT") {
            return Ok(());
        }
        prop_assume!(!base.is_empty() && !ours.is_empty() && !theirs.is_empty());
        prop_assume!(base != ours && base != theirs && ours != theirs);
        let Some(fixture) = JjFixture::new().expect("jj fixture") else {
            return Ok(());
        };
        setup_jj_identity(&fixture);
        jj_conflict(&fixture, &format!("{base}\n"), &format!("{ours}\n"), &format!("{theirs}\n"));

        let backend = JjBackend::new().expect("jj backend");
        let id = block_on(backend.open(fixture.repo())).expect("open jj").id;
        let conflicts = block_on(backend.conflicts(&id, &ChangeId::new("@"))).expect("conflicts");
        prop_assert_eq!(conflicts.len(), 1, "expected one conflict: {:?}", conflicts);
        let conflict = &conflicts[0];
        prop_assert_eq!(&conflict.path, "shared.txt");
        let choice = match resolution {
            0 => ConflictResolution::Ours,
            1 => ConflictResolution::Theirs,
            2 => ConflictResolution::Base,
            3 => ConflictResolution::Both,
            _ => ConflictResolution::Custom("resolved\n".to_owned()),
        };
        block_on(backend.resolve_conflict(&id, conflict, choice)).expect("resolve_conflict");
        let resolved = fs::read_to_string(fixture.repo().join("shared.txt")).expect("resolved file");
        prop_assert!(!resolved.contains("<<<<<<<") && !resolved.contains(">>>>>>>"));
        match resolution {
            0 => prop_assert_eq!(&resolved, &format!("{ours}\n")),
            1 => prop_assert_eq!(&resolved, &format!("{theirs}\n")),
            2 => prop_assert!(resolved.contains(&base)),
            3 => prop_assert!(resolved.contains(&ours) && resolved.contains(&theirs)),
            _ => prop_assert_eq!(&resolved, "resolved\n"),
        }
        prop_assert!(
            block_on(backend.conflicts(&id, &ChangeId::new("@")))
                .expect("conflicts")
                .is_empty()
        );
    }
}
