//! Property-based tests for serialization round-trips and diff invariants.
//!
//! All generated domain values are *valid* (i.e. pass `Diff::validate`), so
//! serialization tests exercise realistic fixtures and diff invariants hold by
//! construction.

use proptest::{collection::vec, prelude::*};
use serde::{Deserialize, Serialize};

use super::super::*;

macro_rules! enum_strategy {
    ($fn_name:ident, $ty:ty, $($variant:ident),+ $(,)?) => {
        fn $fn_name() -> impl Strategy<Value = $ty> {
            prop_oneof![$(Just(<$ty>::$variant)),+]
        }
    };
}

enum_strategy!(arb_line_kind, LineKind, Context, Added, Removed);
enum_strategy!(
    arb_file_status,
    FileStatus,
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChange,
    Untracked,
    Conflicted
);
enum_strategy!(
    arb_file_mode,
    FileMode,
    Regular,
    Executable,
    Symlink,
    Submodule,
    Directory
);
enum_strategy!(arb_vcs_kind, VcsKind, Git, Jj);
enum_strategy!(arb_forge_kind, ForgeKind, GitHub, GitLab, Forgejo, Gitea);
enum_strategy!(
    arb_change_kind,
    ChangeKind,
    Commit,
    Unstaged,
    Staged,
    WorkingCopy,
    Aggregate
);
enum_strategy!(
    arb_change_status,
    ChangeStatus,
    Clean,
    Untracked,
    Modified,
    Staged,
    Conflicted,
    Empty
);
enum_strategy!(
    arb_worktree_status,
    WorktreeStatus,
    Active,
    Prunable,
    Locked,
    Missing
);
enum_strategy!(
    arb_operation_kind,
    OperationKind,
    Commit,
    Amend,
    Rebase,
    Squash,
    Split,
    Absorb,
    Restore,
    Undo,
    Redo,
    Push,
    Pull,
    Fetch,
    Merge,
    BranchCreate,
    BranchDelete,
    BookmarkMove,
    Stash,
    WorktreeAdd,
    WorktreeRemove,
    ConflictResolve,
    Checkout
);
enum_strategy!(arb_conflict_side, ConflictSide, Ours, Theirs, Base, Both);
enum_strategy!(
    arb_conflict_status,
    ConflictStatus,
    Unresolved,
    Resolved,
    Skipped
);
enum_strategy!(arb_diff_side, DiffSide, Old, New);
enum_strategy!(
    arb_review_state,
    ReviewState,
    None,
    Draft,
    Open,
    Approved,
    ChangesRequested,
    Merged,
    Closed
);
enum_strategy!(
    arb_check_status,
    CheckStatus,
    Pending,
    Running,
    Success,
    Failure,
    Cancelled,
    Skipped,
    TimedOut
);

fn arb_string() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9._/@: -]{0,20}"
}

fn arb_line_text() -> impl Strategy<Value = String> {
    // Control characters and LF are excluded; CR is allowed to exercise CRLF.
    "[a-zA-Z0-9 -]{0,12}\r?"
}

fn arb_id<T: From<String> + std::fmt::Debug>() -> impl Strategy<Value = T> {
    arb_string().prop_map(T::from)
}

fn arb_author() -> impl Strategy<Value = Author> {
    (arb_string(), arb_string()).prop_map(|(name, email)| Author { name, email })
}

fn arb_remote() -> impl Strategy<Value = Remote> {
    (
        arb_string(),
        "https://[a-z0-9.-]+/[a-z0-9_/-]+",
        proptest::option::of(arb_forge_kind()),
    )
        .prop_map(|(name, url, forge)| Remote { name, url, forge })
}

fn arb_repo() -> impl Strategy<Value = Repo> {
    (
        arb_id::<RepoId>(),
        arb_string(),
        arb_string(),
        arb_vcs_kind(),
        vec(arb_remote(), 0..3),
        proptest::option::of(arb_id::<RefName>()),
        any::<bool>(),
        proptest::option::of(arb_id::<WorktreeId>()),
    )
        .prop_map(
            |(id, name, root, kind, remotes, head, colocated, worktree)| Repo {
                id,
                name,
                root,
                kind,
                remotes,
                head,
                colocated,
                worktree,
            },
        )
}

fn arb_line_range() -> impl Strategy<Value = LineRange> {
    (1u64..1000, 0u64..50).prop_map(|(start, count)| LineRange::new(start, count))
}

fn arb_diff_line() -> impl Strategy<Value = DiffLine> {
    (
        arb_line_kind(),
        arb_line_text(),
        proptest::option::of(1u64..200),
        proptest::option::of(1u64..200),
    )
        .prop_map(|(kind, text, old_line, new_line)| DiffLine {
            kind,
            text,
            old_line,
            new_line,
        })
}

fn arb_hunk() -> impl Strategy<Value = Hunk> {
    (
        1u64..40,
        1u64..40,
        proptest::option::of(arb_string()),
        vec((arb_line_kind(), arb_line_text()), 1..8),
    )
        .prop_map(|(old_start, new_start, header, raw)| {
            let parts: Vec<(LineKind, &str)> = raw
                .iter()
                .map(|(kind, text)| (*kind, text.as_str()))
                .collect();
            Hunk::from_parts(old_start, new_start, header, &parts)
        })
}

fn arb_binary_diff() -> impl Strategy<Value = BinaryDiff> {
    (
        proptest::option::of(0u64..1_000_000),
        proptest::option::of(0u64..1_000_000),
        any::<bool>(),
    )
        .prop_map(|(old_size, new_size, content_differs)| BinaryDiff {
            old_size,
            new_size,
            content_differs,
        })
}

fn arb_file_diff() -> BoxedStrategy<FileDiff> {
    (
        arb_string(),
        arb_file_status(),
        proptest::option::of(arb_file_mode()),
        proptest::option::of(arb_file_mode()),
        proptest::option::of(arb_string()),
        proptest::option::of(0u8..=100),
        vec(arb_hunk(), 0..3),
        any::<bool>(),
    )
        .prop_flat_map(
            |(path, status, old_mode, new_mode, from, similarity, hunks, force_metadata)| {
                let text = Just(FileDiff {
                    path: path.clone(),
                    status,
                    old_mode,
                    new_mode,
                    rename: None,
                    binary: None,
                    hunks: hunks.clone(),
                    mode_change_only: false,
                })
                .boxed();

                let renamed_path = path.clone();
                let renamed_from = from.clone();
                let renamed_hunks = hunks.clone();
                let renamed = (
                    prop::sample::select(vec![FileStatus::Renamed, FileStatus::Copied]),
                    any::<bool>(),
                )
                    .prop_map(move |(status, mode_only)| FileDiff {
                        path: renamed_path.clone(),
                        status,
                        old_mode,
                        new_mode,
                        rename: renamed_from.as_ref().map(|from| Rename {
                            from: from.clone(),
                            to: renamed_path.clone(),
                            similarity,
                        }),
                        binary: None,
                        hunks: if mode_only {
                            vec![]
                        } else {
                            renamed_hunks.clone()
                        },
                        mode_change_only: mode_only,
                    })
                    .boxed();

                let binary_path = path.clone();
                let binary = arb_binary_diff()
                    .prop_map(move |binary| FileDiff {
                        path: binary_path.clone(),
                        status,
                        old_mode,
                        new_mode,
                        rename: None,
                        binary: Some(binary),
                        hunks: vec![],
                        mode_change_only: false,
                    })
                    .boxed();

                let mode_only = Just(FileDiff {
                    path,
                    status,
                    old_mode,
                    new_mode,
                    rename: None,
                    binary: None,
                    hunks: vec![],
                    mode_change_only: true,
                })
                .boxed();

                prop_oneof![text, renamed, binary, mode_only].prop_map(move |mut file| {
                    if force_metadata && file.binary.is_none() && file.hunks.is_empty() {
                        file.mode_change_only = true;
                    }
                    file
                })
            },
        )
        .boxed()
}

fn arb_diff() -> impl Strategy<Value = Diff> {
    (vec(arb_file_diff(), 0..5), any::<bool>()).prop_map(|(mut files, truncated)| {
        // Prefix each path with its index to guarantee unique paths, preserving
        // the `rename.to == path` invariant.
        for (index, file) in files.iter_mut().enumerate() {
            file.path = format!("{index}/{}", file.path);
            if let Some(rename) = &mut file.rename {
                rename.to = file.path.clone();
                rename.from = format!("{index}/{}", rename.from);
            }
        }
        Diff { files, truncated }
    })
}

fn arb_branch() -> impl Strategy<Value = Branch> {
    (
        arb_string(),
        arb_id::<RefName>(),
        proptest::option::of(arb_id::<CommitId>()),
        proptest::option::of(arb_id::<RefName>()),
        0u64..100,
        0u64..100,
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(name, ref_name, target, upstream, ahead, behind, is_head, protected)| Branch {
                name,
                ref_name,
                target,
                upstream,
                ahead,
                behind,
                is_head,
                protected,
            },
        )
}

fn arb_bookmark() -> impl Strategy<Value = Bookmark> {
    (
        arb_string(),
        proptest::option::of(arb_id::<CommitId>()),
        proptest::option::of(arb_string()),
        any::<bool>(),
    )
        .prop_map(|(name, target, remote, is_tracked)| Bookmark {
            name,
            target,
            remote,
            is_tracked,
        })
}

fn arb_worktree() -> impl Strategy<Value = Worktree> {
    (
        arb_id::<WorktreeId>(),
        arb_string(),
        proptest::option::of(arb_id::<RefName>()),
        proptest::option::of(arb_id::<ChangeId>()),
        arb_worktree_status(),
        any::<bool>(),
    )
        .prop_map(|(id, path, head, working_copy, status, is_main)| Worktree {
            id,
            path,
            head,
            working_copy,
            status,
            is_main,
        })
}

fn arb_operation() -> impl Strategy<Value = Operation> {
    (
        arb_id::<OperationId>(),
        arb_operation_kind(),
        arb_string(),
        -1_800_000_000_000i64..2_000_000_000_000,
        proptest::option::of(arb_author()),
        vec(arb_id::<ChangeId>(), 0..4),
        vec(arb_id::<OperationId>(), 0..3),
    )
        .prop_map(
            |(id, kind, description, timestamp, author, affected, parents)| Operation {
                id,
                kind,
                description,
                timestamp,
                author,
                affected,
                parents,
            },
        )
}

fn arb_conflict() -> impl Strategy<Value = Conflict> {
    (
        arb_string(),
        arb_string(),
        arb_id::<ChangeId>(),
        arb_conflict_status(),
        proptest::option::of(1u64..500),
        proptest::option::of(1u64..500),
        proptest::option::of(arb_line_text()),
        proptest::option::of(arb_line_text()),
        proptest::option::of(arb_line_text()),
        proptest::option::of(arb_line_text()),
        proptest::option::of(arb_conflict_side()),
    )
        .prop_map(
            |(
                id,
                path,
                change_id,
                status,
                marker_start,
                marker_end,
                ours,
                theirs,
                base,
                resolved_text,
                preferred_side,
            )| Conflict {
                id,
                path,
                change_id,
                status,
                marker_start,
                marker_end,
                ours,
                theirs,
                base,
                resolved_text,
                preferred_side,
            },
        )
}

fn arb_change() -> impl Strategy<Value = Change> {
    (
        (
            arb_id::<ChangeId>(),
            proptest::option::of(arb_id::<CommitId>()),
            vec(arb_id::<CommitId>(), 0..3),
            arb_change_kind(),
            arb_change_status(),
            arb_string(),
            arb_string(),
        ),
        (
            proptest::option::of(arb_author()),
            proptest::option::of(-1_800_000_000_000i64..2_000_000_000_000),
            vec(arb_bookmark(), 0..2),
            vec(arb_branch(), 0..2),
            arb_diff(),
            any::<bool>(),
            any::<bool>(),
        ),
    )
        .prop_map(
            |(
                (id, commit_id, parents, kind, status, title, description),
                (author, timestamp, bookmarks, branches, diff, is_working_copy, has_conflicts),
            )| Change {
                id,
                commit_id,
                parents,
                kind,
                status,
                title,
                description,
                author,
                timestamp,
                bookmarks,
                branches,
                diff,
                is_working_copy,
                has_conflicts,
            },
        )
}

fn arb_diff_stats() -> impl Strategy<Value = DiffStats> {
    (0u64..100, 0u64..100, 0u64..100, 0u64..100).prop_map(
        |(additions, deletions, files_changed, binary_files)| DiffStats {
            additions,
            deletions,
            files_changed,
            binary_files,
        },
    )
}

fn arb_capability_set() -> impl Strategy<Value = CapabilitySet> {
    (
        vec(
            any::<bool>(),
            VcsCapability::all().len()..=VcsCapability::all().len(),
        ),
        vec(
            any::<bool>(),
            ForgeCapability::all().len()..=ForgeCapability::all().len(),
        ),
    )
        .prop_map(|(vcs_bits, forge_bits)| {
            let mut vcs = VcsCapabilities::none();
            for (cap, &enabled) in VcsCapability::all().iter().zip(&vcs_bits) {
                vcs.set(*cap, enabled);
            }
            let mut forge = ForgeCapabilities::none();
            for (cap, &enabled) in ForgeCapability::all().iter().zip(&forge_bits) {
                forge.set(*cap, enabled);
            }
            CapabilitySet { vcs, forge }
        })
}

fn arb_comment() -> impl Strategy<Value = Comment> {
    (
        arb_id::<String>(),
        arb_author(),
        arb_string(),
        -1_800_000_000_000i64..2_000_000_000_000,
        proptest::option::of(arb_string()),
        proptest::option::of(arb_string()),
        proptest::option::of(1u64..10_000),
        proptest::option::of(arb_diff_side()),
        proptest::option::of(arb_string()),
        proptest::option::of(any::<bool>()),
    )
        .prop_map(
            |(id, author, body, created_at, thread_id, path, line, side, suggestion, resolved)| {
                Comment {
                    id,
                    author,
                    body,
                    created_at,
                    thread_id,
                    path,
                    line,
                    side,
                    suggestion,
                    resolved,
                }
            },
        )
}

fn arb_check_run() -> impl Strategy<Value = CheckRun> {
    (
        arb_string(),
        arb_string(),
        arb_check_status(),
        proptest::option::of(arb_string()),
        proptest::option::of(arb_string()),
        proptest::option::of(-1_800_000_000_000i64..2_000_000_000_000),
        proptest::option::of(-1_800_000_000_000i64..2_000_000_000_000),
    )
        .prop_map(
            |(id, name, status, conclusion, url, started_at, completed_at)| CheckRun {
                id,
                name,
                status,
                conclusion,
                url,
                started_at,
                completed_at,
            },
        )
}

fn arb_reviewer() -> impl Strategy<Value = Reviewer> {
    (
        arb_string(),
        proptest::option::of(arb_string()),
        arb_review_state(),
    )
        .prop_map(|(login, display_name, state)| Reviewer {
            login,
            display_name,
            state,
        })
}

fn arb_pull_request() -> impl Strategy<Value = PullRequest> {
    (
        (
            arb_id::<String>(),
            1u64..10_000,
            arb_string(),
            arb_string(),
            arb_review_state(),
            arb_author(),
            arb_string(),
            arb_string(),
            proptest::option::of(arb_string()),
            arb_id::<CommitId>(),
        ),
        (
            arb_id::<CommitId>(),
            "https://[a-z0-9.-]+/[a-z0-9_/-]+",
            any::<bool>(),
            proptest::option::of(any::<bool>()),
            vec(arb_reviewer(), 0..3),
            vec(arb_comment(), 0..3),
            vec(arb_check_run(), 0..3),
            proptest::option::of(-1_800_000_000_000i64..2_000_000_000_000),
            arb_diff(),
        ),
    )
        .prop_map(
            |(
                (
                    id,
                    number,
                    title,
                    body,
                    state,
                    author,
                    source_branch,
                    target_branch,
                    source_repo,
                    base_commit,
                ),
                (head_commit, url, draft, mergeable, reviewers, comments, checks, updated_at, diff),
            )| PullRequest {
                id,
                number,
                title,
                body,
                state,
                author,
                source_branch,
                target_branch,
                source_repo,
                base_commit,
                head_commit,
                url,
                draft,
                mergeable,
                reviewers,
                comments,
                checks,
                updated_at,
                diff,
            },
        )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DomainFixture {
    repo: Repo,
    change: Change,
    diff: Diff,
    diff_line: DiffLine,
    line_range: LineRange,
    diff_stats: DiffStats,
    branch: Branch,
    bookmark: Bookmark,
    worktree: Worktree,
    operation: Operation,
    conflict: Conflict,
    capability_set: CapabilitySet,
    pull_request: PullRequest,
    comment: Comment,
    check_run: CheckRun,
    hunk_selection: HunkSelection,
    conflict_resolution: ConflictResolution,
    new_comment: NewComment,
    pull_request_filter: PullRequestFilter,
}

fn arb_domain_fixture() -> impl Strategy<Value = DomainFixture> {
    (
        (
            arb_repo(),
            arb_change(),
            arb_diff(),
            arb_diff_line(),
            arb_line_range(),
            arb_diff_stats(),
            arb_branch(),
            arb_bookmark(),
            arb_worktree(),
            arb_operation(),
        ),
        (
            arb_conflict(),
            arb_capability_set(),
            arb_pull_request(),
            arb_comment(),
            arb_check_run(),
            (
                arb_string(),
                0usize..10,
                proptest::option::of(vec(0usize..20, 0..5)),
            ),
            prop_oneof![
                Just(ConflictResolution::Ours),
                Just(ConflictResolution::Theirs),
                Just(ConflictResolution::Base),
                Just(ConflictResolution::Both),
                arb_string().prop_map(ConflictResolution::Custom),
            ],
            (
                arb_string(),
                proptest::option::of(arb_string()),
                proptest::option::of(1u64..10_000),
                proptest::option::of(arb_diff_side()),
                proptest::option::of(arb_string()),
                proptest::option::of(arb_string()),
            ),
            (
                proptest::option::of(arb_review_state()),
                proptest::option::of(arb_string()),
                proptest::option::of(arb_string()),
                proptest::option::of(0usize..100),
            ),
        ),
    )
        .prop_map(
            |(
                (
                    repo,
                    change,
                    diff,
                    diff_line,
                    line_range,
                    diff_stats,
                    branch,
                    bookmark,
                    worktree,
                    operation,
                ),
                (
                    conflict,
                    capability_set,
                    pull_request,
                    comment,
                    check_run,
                    (path, hunk_index, line_indices),
                    conflict_resolution,
                    (body, new_path, line, side, thread_id, suggestion),
                    (state, author, assigned_to, limit),
                ),
            )| DomainFixture {
                repo,
                change,
                diff,
                diff_line,
                line_range,
                diff_stats,
                branch,
                bookmark,
                worktree,
                operation,
                conflict,
                capability_set,
                pull_request,
                comment,
                check_run,
                hunk_selection: HunkSelection {
                    path,
                    hunk_index,
                    line_indices,
                },
                conflict_resolution,
                new_comment: NewComment {
                    body,
                    path: new_path,
                    line,
                    side,
                    thread_id,
                    suggestion,
                },
                pull_request_filter: PullRequestFilter {
                    state,
                    author,
                    assigned_to,
                    limit,
                },
            },
        )
}

/// Generate text plus a valid hunk that applies cleanly to it.
fn arb_applicable_case() -> impl Strategy<Value = (String, Hunk)> {
    // Non-empty lines ensure the LF-joined text is never the empty string,
    // which `apply_to_text` interprets as zero lines.
    vec("[a-zA-Z0-9 -]{1,8}\r?", 1..10).prop_flat_map(|lines| {
        let count = lines.len();
        (
            1usize..=count,
            1usize..=count,
            vec((0u8..10, any::<bool>()), 1..=count * 2 + 2),
        )
            .prop_map(move |(start, take, decisions)| {
                let start = start.min(count);
                let end = (start + take - 1).min(count);
                let chosen = &lines[start - 1..end];
                let mut raw: Vec<(LineKind, String)> = Vec::new();
                for (index, line) in chosen.iter().enumerate() {
                    let (roll, insert) = decisions.get(index).copied().unwrap_or((0, false));
                    if insert {
                        raw.push((LineKind::Added, format!("ins_{index}\r")));
                    }
                    match roll % 4 {
                        1 => raw.push((LineKind::Removed, line.clone())),
                        2 => {
                            raw.push((LineKind::Removed, line.clone()));
                            raw.push((LineKind::Added, format!("new_{index}")));
                        }
                        _ => raw.push((LineKind::Context, line.clone())),
                    }
                }
                let parts: Vec<(LineKind, &str)> = raw
                    .iter()
                    .map(|(kind, text)| (*kind, text.as_str()))
                    .collect();
                let hunk = Hunk::from_parts(start as u64, start as u64, None, &parts);
                (lines.join("\n"), hunk)
            })
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn domain_fixture_json_round_trip(fixture in arb_domain_fixture()) {
        let json = serde_json::to_string(&fixture).expect("serialize fixture");
        let decoded: DomainFixture = serde_json::from_str(&json).expect("deserialize fixture");
        prop_assert_eq!(decoded, fixture);
    }

    #[test]
    fn capability_profiles_json_round_trip(caps in arb_capability_set()) {
        let json = serde_json::to_string(&caps).expect("serialize capabilities");
        let decoded: CapabilitySet = serde_json::from_str(&json).expect("deserialize capabilities");
        prop_assert_eq!(decoded, caps);
    }

    #[test]
    fn diff_json_round_trip_preserves_validation_and_stats(diff in arb_diff()) {
        let json = serde_json::to_string(&diff).expect("serialize diff");
        let decoded: Diff = serde_json::from_str(&json).expect("deserialize diff");
        prop_assert_eq!(&decoded, &diff);
        prop_assert_eq!(decoded.validate(), diff.validate());
        prop_assert_eq!(decoded.stats(), diff.stats());
    }

    #[test]
    fn generated_diffs_satisfy_structural_invariants(diff in arb_diff()) {
        prop_assert!(diff.validate().is_ok(), "invalid generated diff: {:?}", diff.validate());
        let manual_additions: u64 = diff.files.iter()
            .flat_map(|file| &file.hunks)
            .map(|hunk| hunk.additions())
            .sum();
        let manual_deletions: u64 = diff.files.iter()
            .flat_map(|file| &file.hunks)
            .map(|hunk| hunk.deletions())
            .sum();
        prop_assert_eq!(diff.stats().additions, manual_additions);
        prop_assert_eq!(diff.stats().deletions, manual_deletions);
    }

    #[test]
    fn hunk_reversal_is_an_involution(hunk in arb_hunk()) {
        let reversed = hunk.reversed();
        prop_assert!(reversed.validate().is_ok());
        let mut without_header = hunk.clone();
        without_header.header = None;
        prop_assert_eq!(reversed.reversed(), without_header);
        prop_assert_eq!(reversed.additions(), hunk.deletions());
        prop_assert_eq!(reversed.deletions(), hunk.additions());
        prop_assert_eq!(reversed.old_lines(), hunk.new_lines());
        prop_assert_eq!(reversed.new_lines(), hunk.old_lines());
    }

    #[test]
    fn apply_then_reverse_restores_original_text(case in arb_applicable_case()) {
        let (original, hunk) = case;
        prop_assert!(hunk.validate().is_ok());
        let modified = hunk.apply_to_text(&original).expect("hunk must apply cleanly");
        let restored = hunk.reversed().apply_to_text(&modified).expect("inverse hunk must apply cleanly");
        prop_assert_eq!(restored, original);
    }
}
