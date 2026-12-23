//! Hunk and single-line staging tests: property-based and end-to-end against real git repos.

#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashMap};

use hallmark_core::{Hunk, HunkSelection, LineKind, VcsBackend};
use hallmark_git::process::block_on;
use hallmark_git::{GitBackend, PartialStaging, diff_args};
use hallmark_test::git::{GitFixture, GitRepo};
use hallmark_test::strategy::{LineEnding, text_line};
use proptest::prelude::*;

fn sel(path: &str, hunk_index: usize, line_indices: Option<Vec<usize>>) -> HunkSelection {
    HunkSelection {
        path: path.to_owned(),
        hunk_index,
        line_indices,
    }
}

fn index_blob(repo: &GitRepo, path: &str) -> Option<Vec<u8>> {
    let out = repo
        .git_raw(["show", &format!(":{path}")])
        .expect("git show :path");
    out.success().then_some(out.stdout.into_bytes())
}

fn head_blob(repo: &GitRepo, path: &str) -> Option<Vec<u8>> {
    let out = repo
        .git_raw(["show", &format!("HEAD:{path}")])
        .expect("git show HEAD:path");
    out.success().then_some(out.stdout.into_bytes())
}

fn split_eol(data: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut start = 0;
    for i in 0..data.len() {
        if data[i] == b'\n' {
            out.push(data[start..=i].to_vec());
            start = i + 1;
        }
    }
    if start < data.len() {
        out.push(data[start..].to_vec());
    }
    out
}

fn join_lines(lines: &[String], ending: &str, no_eof: bool) -> String {
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push_str(ending);
        }
        out.push_str(line);
    }
    if !no_eof && !lines.is_empty() {
        out.push_str(ending);
    }
    out
}

/// Independent reference for the index contents after staging a hunk selection.
fn expected_stage_index(
    base: &[u8],
    work: &[u8],
    hunk: &Hunk,
    selected: Option<&BTreeSet<usize>>,
) -> Vec<u8> {
    let base_lines = split_eol(base);
    let work_lines = split_eol(work);
    let start = hunk.old_range.start.saturating_sub(1) as usize;
    let old_count = hunk.old_range.count as usize;
    let mut out: Vec<u8> = Vec::new();
    for line in &base_lines[..start] {
        out.extend_from_slice(line);
    }
    for (line_index, line) in hunk.lines.iter().enumerate() {
        let chosen = selected.is_none_or(|indices| indices.contains(&line_index));
        match line.kind {
            LineKind::Context => {
                if let Some(old) = line.old_line {
                    out.extend_from_slice(&base_lines[old as usize - 1]);
                }
            }
            LineKind::Removed => {
                if !chosen && let Some(old) = line.old_line {
                    out.extend_from_slice(&base_lines[old as usize - 1]);
                }
            }
            LineKind::Added => {
                if chosen && let Some(new) = line.new_line {
                    out.extend_from_slice(&work_lines[new as usize - 1]);
                }
            }
        }
    }
    for line in &base_lines[start + old_count..] {
        out.extend_from_slice(line);
    }
    out
}

/// Reference for the index contents after unstaging a hunk selection from a
/// staged diff (`HEAD → index`).
fn expected_unstage_index(
    head: &[u8],
    index: &[u8],
    hunk: &Hunk,
    selected: Option<&BTreeSet<usize>>,
) -> Vec<u8> {
    let head_lines = split_eol(head);
    let index_lines = split_eol(index);
    let start = hunk.new_range.start.saturating_sub(1) as usize;
    let new_count = hunk.new_range.count as usize;
    let mut out: Vec<u8> = Vec::new();
    for line in &index_lines[..start] {
        out.extend_from_slice(line);
    }
    for (line_index, line) in hunk.lines.iter().enumerate() {
        let chosen = selected.is_none_or(|indices| indices.contains(&line_index));
        match line.kind {
            LineKind::Context => {
                if let Some(new) = line.new_line {
                    out.extend_from_slice(&index_lines[new as usize - 1]);
                }
            }
            LineKind::Removed => {
                if chosen && let Some(old) = line.old_line {
                    out.extend_from_slice(&head_lines[old as usize - 1]);
                }
            }
            LineKind::Added => {
                if !chosen && let Some(new) = line.new_line {
                    out.extend_from_slice(&index_lines[new as usize - 1]);
                }
            }
        }
    }
    for line in &index_lines[start + new_count..] {
        out.extend_from_slice(line);
    }
    out
}

/// Map selected change lines from one hunk to another by `(kind, text)` pairs.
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

fn backend_and_repo(
    name: &str,
    initial: &[(&str, &[u8])],
) -> (GitBackend, GitRepo, hallmark_core::RepoId) {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init(name).expect("init");
        for (path, content) in initial {
            repo.write_file(path, content).expect("write initial");
        }
        repo.commit_all("base").expect("commit");
        let id = backend.open(repo.path()).await.expect("open").id;
        (backend, repo, id)
    })
}

#[test]
fn stage_and_unstage_multiple_hunks_and_split_hunks() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("hunks").expect("init");
        let base: String = (1..=30).map(|i| format!("line{i}\n")).collect();
        let mut work_lines: Vec<String> = (1..=30).map(|i| format!("line{i}\n")).collect();
        work_lines[1] = "LINE2\n".to_owned();
        work_lines[2] = "LINE3\n".to_owned();
        work_lines[15] = "LINE16\n".to_owned();
        work_lines[27] = "LINE28\n".to_owned();
        work_lines[28] = "LINE29\n".to_owned();
        let work: String = work_lines.concat();
        repo.write_text("multi.txt", &base).expect("write base");
        repo.commit_all("base").expect("commit");
        repo.write_text("multi.txt", &work).expect("edit");

        let id = backend.open(repo.path()).await.expect("open").id;
        let diff = backend.unstaged_diff(&id).await.expect("unstaged diff");
        diff.validate().expect("valid diff");
        let file = diff.file("multi.txt").expect("file diff");
        assert_eq!(file.hunks.len(), 3, "expected 3 hunks: {diff:?}");

        // Select hunk 0 fully, only the added line of hunk 1, and skip hunk 2.
        let hunk1_added = file.hunks[1]
            .lines
            .iter()
            .position(|line| line.kind == LineKind::Added)
            .expect("added line");
        let selections = vec![
            sel("multi.txt", 0, None),
            sel("multi.txt", 1, Some(vec![hunk1_added])),
        ];
        backend
            .stage_hunks(&id, &selections)
            .await
            .expect("stage_hunks");

        let mut expected = base.clone();
        expected = expected.replace("line2\nline3\n", "LINE2\nLINE3\n");
        expected = expected.replace("line16\n", "line16\nLINE16\n");
        assert_eq!(
            String::from_utf8(index_blob(&repo, "multi.txt").expect("index blob")).expect("utf8"),
            expected
        );
        assert_eq!(fs_read(&repo, "multi.txt"), work, "worktree untouched");
        assert_eq!(
            backend
                .staged_diff(&id)
                .await
                .expect("staged diff")
                .files
                .len(),
            1
        );

        // Split the skipped hunk into two smaller hunks staged in separate calls.
        // Hunk indices are recomputed from the current unstaged diff after each staging.
        for target in ["LINE28", "LINE29"] {
            let current = backend.unstaged_diff(&id).await.expect("unstaged diff");
            let current_file = current.file("multi.txt").expect("file diff");
            let (hunk_index, line_index) = current_file
                .hunks
                .iter()
                .enumerate()
                .find_map(|(h, hunk)| {
                    hunk.lines
                        .iter()
                        .position(|line| line.kind == LineKind::Added && line.text == target)
                        .map(|i| (h, i))
                })
                .expect("added line");
            backend
                .stage_hunks(&id, &[sel("multi.txt", hunk_index, Some(vec![line_index]))])
                .await
                .expect("stage split line");
        }
        assert_eq!(
            String::from_utf8(index_blob(&repo, "multi.txt").expect("index blob")).expect("utf8"),
            expected.replace("line28\nline29\n", "line28\nline29\nLINE28\nLINE29\n")
        );

        // Unstage selected hunks/lines using indices from the staged diff.
        let staged = backend.staged_diff(&id).await.expect("staged diff");
        staged.validate().expect("valid staged diff");
        let staged_file = staged.file("multi.txt").expect("staged file");
        let mut unstage = Vec::new();
        for (hunk_index, hunk) in staged_file.hunks.iter().enumerate() {
            let indices: Vec<usize> = hunk
                .lines
                .iter()
                .enumerate()
                .filter(|(_, line)| line.kind != LineKind::Context)
                .map(|(i, _)| i)
                .collect();
            unstage.push(sel("multi.txt", hunk_index, Some(indices)));
        }
        backend
            .unstage_hunks(&id, &unstage)
            .await
            .expect("unstage_hunks");
        assert_eq!(index_blob(&repo, "multi.txt"), Some(base.into_bytes()));
        assert!(
            backend
                .staged_diff(&id)
                .await
                .expect("staged diff")
                .is_empty()
        );
    });
}

fn fs_read(repo: &GitRepo, path: &str) -> String {
    std::fs::read_to_string(repo.path().join(path)).expect("read worktree")
}

#[test]
fn crlf_and_no_newline_at_eof_round_trip() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("eol").expect("init");
        repo.write_crlf("crlf.txt", &["a", "one", "two", "b"])
            .expect("write crlf");
        repo.write_no_newline_eof("no-eof.txt", "a\none\ntwo\nb")
            .expect("write no-eof");
        repo.commit_all("base").expect("commit");

        repo.write_crlf("crlf.txt", &["a", "ONE", "two", "B"])
            .expect("edit crlf");
        repo.write_no_newline_eof("no-eof.txt", "a\nONE\ntwo\nB")
            .expect("edit no-eof");

        let id = backend.open(repo.path()).await.expect("open").id;
        let diff = backend.unstaged_diff(&id).await.expect("diff");
        diff.validate().expect("valid diff");
        assert_eq!(diff.files.len(), 2);

        for path in ["crlf.txt", "no-eof.txt"] {
            let file = diff.file(path).expect("file");
            let hunk = &file.hunks[0];
            let selected: BTreeSet<usize> = hunk
                .lines
                .iter()
                .enumerate()
                .filter(|(_, line)| line.kind == LineKind::Added)
                .map(|(i, _)| i)
                .collect();
            let base = head_blob(&repo, path).expect("head blob");
            let work = std::fs::read(repo.path().join(path)).expect("work bytes");
            let expected = expected_stage_index(&base, &work, hunk, Some(&selected));
            backend
                .stage_hunks(
                    &id,
                    &[sel(path, 0, Some(selected.iter().copied().collect()))],
                )
                .await
                .expect("stage subset");
            assert_eq!(
                index_blob(&repo, path),
                Some(expected),
                "wrong index for {path}"
            );

            // Unstage using the same selected lines on the staged diff.
            let staged = backend.staged_diff(&id).await.expect("staged diff");
            let staged_hunk = &staged.file(path).expect("staged file").hunks[0];
            let mapped = map_selected_lines(hunk, &selected, staged_hunk);
            let current = index_blob(&repo, path).expect("index blob");
            let expected_unstaged =
                expected_unstage_index(&base, &current, staged_hunk, Some(&mapped));
            backend
                .unstage_hunks(&id, &[sel(path, 0, Some(mapped.into_iter().collect()))])
                .await
                .expect("unstage subset");
            assert_eq!(
                index_blob(&repo, path),
                Some(expected_unstaged),
                "unexpected index after unstaging {path}"
            );
        }
    });
}

#[test]
fn new_deleted_empty_and_mode_changes() {
    block_on(async {
        let backend = GitBackend::new();
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("special").expect("init");
        repo.write_text("existing.txt", "base\n").expect("write");
        repo.write_text("gone.txt", "one\ntwo\nthree\n")
            .expect("write");
        repo.write_text("script.sh", "echo hi\n").expect("write");
        repo.commit_all("base").expect("commit");

        let id = backend.open(repo.path()).await.expect("open").id;

        // New untracked file: intent-to-add + partial line staging.
        repo.write_text("new.txt", "one\ntwo\nthree\n")
            .expect("write new");
        backend
            .stage_hunks(&id, &[sel("new.txt", 0, Some(vec![0, 2]))])
            .await
            .expect("stage new lines");
        assert_eq!(index_blob(&repo, "new.txt"), Some(b"one\nthree\n".to_vec()));
        assert_eq!(
            backend.status(&id).await.expect("status").to_porcelain(),
            "AM new.txt\n"
        );
        let staged = backend.staged_diff(&id).await.expect("staged diff");
        let staged_hunk = &staged.file("new.txt").expect("staged new").hunks[0];
        backend
            .unstage_hunks(&id, &[sel("new.txt", 0, None)])
            .await
            .expect("unstage new");
        assert_eq!(index_blob(&repo, "new.txt"), None);
        assert_eq!(staged_hunk.old_range.count, 0);
        assert_eq!(staged_hunk.new_range.start, 1);

        // Empty new file (header-only patch).
        repo.write_text("empty.txt", "").expect("write empty");
        backend
            .stage_hunks(&id, &[sel("empty.txt", 0, None)])
            .await
            .expect("stage empty new");
        assert_eq!(index_blob(&repo, "empty.txt"), Some(Vec::new()));
        backend
            .unstage_hunks(&id, &[sel("empty.txt", 0, None)])
            .await
            .expect("unstage empty new");
        assert_eq!(index_blob(&repo, "empty.txt"), None);

        // Partial deletion of a tracked file.
        repo.delete_file("gone.txt").expect("delete");
        backend
            .stage_hunks(&id, &[sel("gone.txt", 0, Some(vec![0]))])
            .await
            .expect("stage partial deletion");
        assert_eq!(
            index_blob(&repo, "gone.txt"),
            Some(b"two\nthree\n".to_vec())
        );
        backend
            .unstage_hunks(&id, &[sel("gone.txt", 0, None)])
            .await
            .expect("unstage partial deletion");
        assert_eq!(
            index_blob(&repo, "gone.txt"),
            Some(b"one\ntwo\nthree\n".to_vec())
        );

        // Full deletion and unstaging it restores the index entry.
        backend
            .stage_hunks(&id, &[sel("gone.txt", 0, None)])
            .await
            .expect("stage full deletion");
        assert_eq!(index_blob(&repo, "gone.txt"), None);
        backend
            .unstage_hunks(&id, &[sel("gone.txt", 0, None)])
            .await
            .expect("unstage full deletion");
        assert_eq!(
            index_blob(&repo, "gone.txt"),
            Some(b"one\ntwo\nthree\n".to_vec())
        );

        // Mode-only change staged in the index via update-index (portable), then unstaged.
        repo.git(["update-index", "--chmod=+x", "--", "script.sh"])
            .expect("chmod index");
        let staged = backend.staged_diff(&id).await.expect("staged diff");
        let mode_file = staged.file("script.sh").expect("mode diff");
        assert!(mode_file.mode_change_only);
        backend
            .unstage_hunks(&id, &[sel("script.sh", 0, None)])
            .await
            .expect("unstage mode");
        let mode = repo
            .git(["ls-files", "-s", "--", "script.sh"])
            .expect("ls-files")
            .stdout;
        assert!(mode.starts_with("100644 "), "mode not restored: {mode}");

        // Worktree executable bit change on Unix exercises staging a mode change.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(repo.path().join("script.sh"))
                .expect("metadata")
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(repo.path().join("script.sh"), perms).expect("chmod");
            backend
                .stage_hunks(&id, &[sel("script.sh", 0, None)])
                .await
                .expect("stage mode change");
            let mode = repo
                .git(["ls-files", "-s", "--", "script.sh"])
                .expect("ls-files")
                .stdout;
            assert!(mode.starts_with("100755 "), "mode not staged: {mode}");
            backend
                .unstage_hunks(&id, &[sel("script.sh", 0, None)])
                .await
                .expect("unstage mode change");
            let mode = repo
                .git(["ls-files", "-s", "--", "script.sh"])
                .expect("ls-files")
                .stdout;
            assert!(mode.starts_with("100644 "), "mode not restored: {mode}");
        }
    });
}

#[test]
fn selected_lines_match_git_add_p_edit_semantics() {
    block_on(async {
        let base = b"a\n1\n2\n3\nb\n";
        let work = b"a\nA\n2\nD\nb\n";
        let (backend, repo, id) = backend_and_repo("add-p", &[("f.txt", base)]);
        repo.write_file("f.txt", work).expect("edit");

        // `git add -p` edit mode selects `+A` (line 2) and `-3` (line 4) while
        // converting unselected `-1` to context and dropping unselected `+D`.
        let diff = backend.unstaged_diff(&id).await.expect("diff");
        let hunk = &diff.file("f.txt").expect("file").hunks[0];
        let selected = BTreeSet::from([2, 4]);
        backend
            .stage_hunks(
                &id,
                &[sel("f.txt", 0, Some(selected.iter().copied().collect()))],
            )
            .await
            .expect("stage selected lines");
        let ours = index_blob(&repo, "f.txt").expect("our index");
        let ours_diff = backend.staged_diff(&id).await.expect("staged diff");

        // Equivalent `git add -p` edited hunk applied directly with `git apply --cached`.
        let (_, reference_repo, _) = backend_and_repo("add-p-ref", &[("f.txt", base)]);
        reference_repo.write_file("f.txt", work).expect("edit");
        let mut reference_patch = String::new();
        for (i, line) in hunk.lines.iter().enumerate() {
            let prefix = match line.kind {
                LineKind::Context => ' ',
                LineKind::Added if !selected.contains(&i) => continue,
                LineKind::Added => '+',
                LineKind::Removed if !selected.contains(&i) => ' ',
                LineKind::Removed => '-',
            };
            reference_patch.push(prefix);
            reference_patch.push_str(&line.text);
            reference_patch.push('\n');
        }
        let reference_patch = format!(
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,5 +1,4 @@\n{reference_patch}"
        );
        let patch_path = reference_repo
            .path()
            .parent()
            .expect("parent")
            .join("add-p.patch");
        std::fs::write(&patch_path, &reference_patch).expect("write patch");
        let apply_out = reference_repo
            .git([
                "apply",
                "--cached",
                "--recount",
                "--unidiff-zero",
                patch_path.to_str().expect("utf8 path"),
            ])
            .expect("run apply");
        assert!(apply_out.success(), "apply failed: {}", apply_out.stderr);
        assert_eq!(
            ours,
            index_blob(&reference_repo, "f.txt").expect("reference index"),
            "line staging differs from edited git add -p hunk"
        );
        let reference_diff = PartialStaging::new(std::sync::Arc::clone(backend.pool()))
            .staged_diff(reference_repo.path())
            .await
            .expect("reference staged diff");
        assert_eq!(ours_diff, reference_diff);

        // On Unix, compare directly with a real interactive `git add -p` session.
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::PermissionsExt;
            let (_, addp_repo, _) = backend_and_repo("add-p-real", &[("f.txt", base)]);
            addp_repo.write_file("f.txt", work).expect("edit");
            let parent = addp_repo.path().parent().expect("parent");
            let editor = parent.join("edit-hunk.sh");
            let empty_config = parent.join("empty-gitconfig");
            std::fs::write(&empty_config, b"").expect("write empty config");
            std::fs::write(
                &editor,
                "#!/bin/sh\nsed -e 's/^-1$/ 1/' -e '/^+D$/d' \"$1\" > \"$1.new\"\nmv \"$1.new\" \"$1\"\n",
            )
            .expect("write editor");
            std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755))
                .expect("chmod editor");
            let status = std::process::Command::new("git")
                .args(["-c", "core.quotepath=false", "add", "-p", "f.txt"])
                .current_dir(addp_repo.path())
                .env("GIT_EDITOR", &editor)
                .env("GIT_CONFIG_GLOBAL", &empty_config)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("spawn git add -p");
            let mut child = status;
            child
                .stdin
                .take()
                .expect("stdin")
                .write_all(b"e\n")
                .expect("write stdin");
            let output = child.wait_with_output().expect("wait git add -p");
            assert!(
                output.status.success(),
                "git add -p failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                ours,
                index_blob(&addp_repo, "f.txt").expect("git add -p index"),
                "line staging differs from real git add -p"
            );
        }
    });
}

#[test]
fn trait_dispatch_patch_api_and_error_guards() {
    block_on(async {
        let (backend, repo, id) = backend_and_repo("api", &[("a.txt", b"one\ntwo\nthree\n")]);
        repo.write_text("a.txt", "ONE\ntwo\nTHREE\n").expect("edit");

        // Dynamic dispatch through `&dyn VcsBackend`.
        let dyn_backend: &dyn VcsBackend = &backend;
        let diff = backend.unstaged_diff(&id).await.expect("diff");
        let indices: Vec<usize> = diff.file("a.txt").expect("file").hunks[0]
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.kind == LineKind::Added)
            .map(|(i, _)| i)
            .collect();
        dyn_backend
            .stage_hunks(&id, &[sel("a.txt", 0, Some(indices))])
            .await
            .expect("stage via dyn");
        assert_eq!(
            index_blob(&repo, "a.txt"),
            Some(b"one\nONE\ntwo\nthree\nTHREE\n".to_vec())
        );
        let staged = backend.staged_diff(&id).await.expect("staged diff");
        let staged_indices: Vec<usize> = staged.file("a.txt").expect("staged file").hunks[0]
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.kind == LineKind::Added)
            .map(|(i, _)| i)
            .collect();
        dyn_backend
            .unstage_hunks(&id, &[sel("a.txt", 0, Some(staged_indices))])
            .await
            .expect("unstage via dyn");
        assert_eq!(
            index_blob(&repo, "a.txt"),
            Some(b"one\ntwo\nthree\n".to_vec())
        );

        // `apply_index_patch` applies an arbitrary patch to the index.
        let patch =
            b"diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -2 +2 @@\n-two\n+TWO\n";
        backend
            .apply_index_patch(&id, patch, false)
            .await
            .expect("apply patch");
        assert_eq!(
            index_blob(&repo, "a.txt"),
            Some(b"one\nTWO\nthree\n".to_vec())
        );
        backend
            .apply_index_patch(&id, patch, true)
            .await
            .expect("reverse patch");
        assert_eq!(
            index_blob(&repo, "a.txt"),
            Some(b"one\ntwo\nthree\n".to_vec())
        );

        // Direct `PartialStaging` API sharing the backend's pool.
        let partial = PartialStaging::new(std::sync::Arc::clone(backend.pool()));
        assert_eq!(
            partial
                .unstaged_diff(repo.path())
                .await
                .expect("diff")
                .files
                .len(),
            1
        );
        assert_eq!(
            diff_args(true),
            vec![
                "-c",
                "core.quotepath=false",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--no-renames",
                "--binary",
                "--cached"
            ]
        );

        // Error guards leave the index unchanged.
        let before = index_blob(&repo, "a.txt");
        assert!(
            backend
                .stage_hunks(&id, &[sel("a.txt", 7, None)])
                .await
                .is_err()
        );
        assert!(
            backend
                .stage_hunks(&id, &[sel("a.txt", 0, Some(vec![999]))])
                .await
                .is_err()
        );
        assert!(
            backend
                .stage_hunks(&id, &[sel("missing.txt", 0, None)])
                .await
                .is_err()
        );
        assert!(
            backend
                .stage_hunks(&id, &[sel("a.txt", 0, Some(Vec::new()))])
                .await
                .is_ok()
        );
        assert_eq!(index_blob(&repo, "a.txt"), before);

        // Binary file: hunk 0 falls back to whole-file staging; line selection is rejected.
        repo.write_binary("blob.bin", &[0, 1, 2, 3])
            .expect("binary");
        repo.stage_all().expect("commit binary");
        repo.commit("binary").expect("commit");
        repo.write_binary("blob.bin", &[0, 9, 2, 3, 4])
            .expect("edit binary");
        assert!(
            backend
                .stage_hunks(&id, &[sel("blob.bin", 0, Some(vec![0]))])
                .await
                .is_err()
        );
        backend
            .stage_hunks(&id, &[sel("blob.bin", 0, None)])
            .await
            .expect("stage binary whole file");
        assert_eq!(index_blob(&repo, "blob.bin"), Some(vec![0, 9, 2, 3, 4]));
        backend
            .unstage_hunks(&id, &[sel("blob.bin", 0, None)])
            .await
            .expect("unstage binary whole file");
        assert_eq!(index_blob(&repo, "blob.bin"), Some(vec![0, 1, 2, 3]));
    });
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Generated diffs (LF, CRLF, no-newline-at-EOF, new/deleted files):
    /// the staged patch equals the expected index contents.
    #[test]
    fn pbt_staged_hunks_equal_expected_index(
        base_lines in prop::collection::vec(text_line(), 1..=8),
        work_lines in prop::collection::vec(text_line(), 1..=8),
        ending in prop_oneof![Just(LineEnding::Lf), Just(LineEnding::Crlf)],
        no_eof in any::<bool>(),
        kind in 0_u8..3,
        stage_hunk in any::<bool>(),
    ) {
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("pbt-hunk").expect("init");
        let eol = ending.as_str();
        let base = join_lines(&base_lines, eol, no_eof);
        let work = join_lines(&work_lines, eol, no_eof);
        let path = match kind { 0 => "f.txt", 1 => "new.txt", _ => "gone.txt" };
        match kind {
            0 => {
                repo.write_text("f.txt", &base).expect("write base");
                repo.commit_all("base").expect("commit");
                repo.write_text("f.txt", &work).expect("edit");
            }
            1 => {
                repo.write_text("base.txt", "seed\n").expect("write seed");
                repo.commit_all("base").expect("commit");
                repo.write_text("new.txt", &work).expect("write new");
            }
            _ => {
                repo.write_text("gone.txt", &base).expect("write base");
                repo.commit_all("base").expect("commit");
                repo.delete_file("gone.txt").expect("delete");
            }
        }
        let backend = GitBackend::new();
        let id = block_on(backend.open(repo.path())).expect("open").id;
        let diff = block_on(backend.unstaged_diff(&id)).expect("unstaged diff");
        diff.validate().expect("valid diff");
        if stage_hunk {
            // Selects the full hunk, the header-only patch for an empty new/deleted
            // file, or marks an untracked file intent-to-add and stages selected lines.
            block_on(backend.stage_hunks(&id, &[sel(path, 0, None)])).expect("stage_hunks");
        } else if let Some(hunk) = diff.file(path).and_then(|file| file.hunks.first()) {
            // Context-only (or empty for a deletion) selects no changed lines.
            let context: Vec<usize> = hunk
                .lines
                .iter()
                .enumerate()
                .filter(|(_, line)| line.kind == LineKind::Context)
                .map(|(i, _)| i)
                .collect();
            block_on(backend.stage_hunks(&id, &[sel(path, 0, Some(context))]))
                .expect("stage_hunks");
        }
        let expected_index = match kind {
            0 if stage_hunk => Some(work.into_bytes()),
            0 => Some(base.into_bytes()),
            1 if stage_hunk => Some(work.into_bytes()),
            1 => None,
            _ if stage_hunk => None,
            _ => Some(base.into_bytes()),
        };
        prop_assert_eq!(
            index_blob(&repo, path),
            expected_index,
            "status: {}, diff: {:?}",
            block_on(backend.status(&id)).expect("status").to_porcelain(),
            block_on(backend.staged_diff(&id)).expect("staged diff"),
        );
    }

    /// Any subset of lines in a hunk stages to the expected index content and
    /// stage-then-unstage round-trips back to the original index.
    #[test]
    fn pbt_line_selection_subsets_round_trip(
        base_count in 2_usize..=6,
        work_count in 2_usize..=6,
        ending in prop_oneof![Just(LineEnding::Lf), Just(LineEnding::Crlf)],
        indices in prop::collection::btree_set(0_usize..16, 0..=10),
    ) {
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("pbt-lines").expect("init");
        let eol = ending.as_str();
        let base_lines: Vec<String> = (0..base_count).map(|i| format!("base-{i}")).collect();
        let work_lines: Vec<String> = (0..work_count).map(|i| format!("work-{i}")).collect();
        // Final newline on both sides keeps selected diff lines identifiable after staging.
        let base = join_lines(&base_lines, eol, false);
        let work = join_lines(&work_lines, eol, false);
        repo.write_text("f.txt", &base).expect("write base");
        repo.commit_all("base").expect("commit");
        repo.write_text("f.txt", &work).expect("edit");

        let backend = GitBackend::new();
        let id = block_on(backend.open(repo.path())).expect("open").id;
        let diff = block_on(backend.unstaged_diff(&id)).expect("unstaged diff");
        diff.validate().expect("valid diff");
        let hunk = &diff.file("f.txt").expect("file diff").hunks[0];
        let line_count = hunk.lines.len();
        let selected: BTreeSet<usize> = indices.into_iter().filter(|i| *i < line_count).collect();

        let expected = expected_stage_index(base.as_bytes(), work.as_bytes(), hunk, Some(&selected));
        block_on(backend.stage_hunks(&id, &[sel("f.txt", 0, Some(selected.iter().copied().collect()))]))
            .expect("stage_hunks");
        prop_assert_eq!(index_blob(&repo, "f.txt"), Some(expected));

        // Build the matching unstage selection from the staged diff.
        let staged = block_on(backend.staged_diff(&id)).expect("staged diff");
        staged.validate().expect("valid staged diff");
        if !staged.is_empty() {
            let staged_hunk = &staged.file("f.txt").expect("staged file").hunks[0];
            let mapped = map_selected_lines(hunk, &selected, staged_hunk);
            let current = index_blob(&repo, "f.txt").expect("index blob");
            let expected_unstaged =
                expected_unstage_index(base.as_bytes(), &current, staged_hunk, Some(&mapped));
            block_on(backend.unstage_hunks(&id, &[sel("f.txt", 0, Some(mapped.into_iter().collect()))]))
                .expect("unstage_hunks");
            prop_assert_eq!(index_blob(&repo, "f.txt"), Some(expected_unstaged));
        }
        prop_assert_eq!(index_blob(&repo, "f.txt"), Some(base.into_bytes()));
    }
}

#[test]
fn diff_range_combines_outgoing_commits_without_touching_index() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("outgoing-range").expect("init");
    repo.write_text("a.txt", "base\n").expect("write");
    repo.commit_all("base").expect("commit");
    let base = repo.head().expect("base oid");

    repo.write_text("a.txt", "one\n").expect("write");
    repo.commit_all("first").expect("commit");
    repo.write_text("b.txt", "two\n").expect("write");
    repo.commit_all("second").expect("commit");

    let backend = GitBackend::new();
    let id = block_on(backend.open(repo.path())).expect("open").id;
    let diff = block_on(
        backend
            .partial_staging()
            .diff_range(repo.path(), &base, "HEAD"),
    )
    .expect("combined diff");
    diff.validate().expect("valid diff");
    assert_eq!(diff.files.len(), 2);
    assert!(diff.file("a.txt").is_some());
    assert!(diff.file("b.txt").is_some());
    assert!(block_on(backend.status(&id)).expect("status").is_clean());
}
