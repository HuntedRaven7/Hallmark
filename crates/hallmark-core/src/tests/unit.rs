use super::super::*;

#[test]
fn crate_name_is_stable() {
    assert_eq!(NAME, "hallmark-core");
}

#[test]
fn git_capabilities_have_index_and_no_jj_features() {
    let caps = CapabilitySet::vcs(VcsCapabilities::git());
    assert!(caps.supports(VcsCapability::StagingIndex));
    assert!(caps.supports(VcsCapability::PartialStaging));
    assert!(caps.supports(VcsCapability::Branches));
    assert!(caps.supports(VcsCapability::Reflog));
    assert!(caps.supports(VcsCapability::Stash));
    assert!(!caps.supports(VcsCapability::WorkingCopyChange));
    assert!(!caps.supports(VcsCapability::Bookmarks));
    assert!(!caps.supports(VcsCapability::OpLog));
    assert!(!caps.supports(VcsCapability::Absorb));
    assert_eq!(
        caps.missing_vcs(&[
            VcsCapability::StagingIndex,
            VcsCapability::StagingIndex,
            VcsCapability::OpLog,
        ]),
        vec![VcsCapability::OpLog]
    );
}

#[test]
fn jj_capabilities_have_working_copy_bookmarks_and_op_log_but_no_index() {
    let caps = CapabilitySet::vcs(VcsCapabilities::jj());
    assert!(!caps.supports(VcsCapability::StagingIndex));
    assert!(!caps.supports(VcsCapability::PartialStaging));
    assert!(caps.supports(VcsCapability::WorkingCopyChange));
    assert!(caps.supports(VcsCapability::Bookmarks));
    assert!(caps.supports(VcsCapability::OpLog));
    assert!(caps.supports(VcsCapability::Absorb));
    assert!(caps.supports(VcsCapability::Split));
    assert!(caps.supports(VcsCapability::Colocated));
    assert!(caps.supports(VcsCapability::FirstClassConflicts));
    assert!(!caps.supports(VcsCapability::Stash));
    assert!(!caps.supports(VcsCapability::Reflog));
}

#[test]
fn capability_sets_are_bidirectional_and_fallible_guards_report_the_flag() {
    let all_vcs = VcsCapabilities::all();
    assert_eq!(all_vcs.enabled(), VcsCapability::all());
    assert!(all_vcs.missing(VcsCapability::all()).is_empty());

    let mut caps = VcsCapabilities::none();
    for cap in VcsCapability::all() {
        caps.set(*cap, true);
        assert!(caps.get(*cap));
    }
    assert_eq!(caps, all_vcs);
    assert_eq!(VcsCapability::StagingIndex.name(), "staging_index");
    assert_eq!(Capability::Forge(ForgeCapability::CiLogs).name(), "ci_logs");

    let err = require_vcs(
        "jj",
        CapabilitySet::vcs(VcsCapabilities::jj()),
        &[VcsCapability::StagingIndex],
    )
    .unwrap_err();
    assert_eq!(
        err,
        CoreError::unsupported("jj", Capability::Vcs(VcsCapability::StagingIndex))
    );
    assert_eq!(err.to_string(), "jj does not support staging_index");

    let err = require_forge(
        "gitea",
        CapabilitySet::forge(ForgeCapabilities::gitea()),
        &[ForgeCapability::CiLogs],
    )
    .unwrap_err();
    assert_eq!(
        err,
        CoreError::unsupported("gitea", Capability::Forge(ForgeCapability::CiLogs))
    );
}

#[test]
fn forge_reference_profiles_differ_where_apis_differ() {
    let github = CapabilitySet::forge(ForgeCapabilities::github());
    let gitlab = CapabilitySet::forge(ForgeCapabilities::gitlab());
    let forgejo = CapabilitySet::forge(ForgeCapabilities::forgejo());
    let gitea = CapabilitySet::forge(ForgeCapabilities::gitea());

    assert!(github.supports_forge(ForgeCapability::Graphql));
    assert!(github.supports_forge(ForgeCapability::ReviewThreads));
    assert!(!github.supports_forge(ForgeCapability::MergeRequests));

    assert!(gitlab.supports_forge(ForgeCapability::MergeRequests));
    assert!(gitlab.supports_forge(ForgeCapability::CiLogs));
    assert!(!gitlab.supports_forge(ForgeCapability::Graphql));
    assert!(!gitlab.supports_forge(ForgeCapability::CrossRepoPrs));
    assert!(!gitlab.supports_forge(ForgeCapability::RequestChanges));

    assert_eq!(forgejo, gitea);
    assert!(gitea.supports_forge(ForgeCapability::PullRequests));
    assert!(!gitea.supports_forge(ForgeCapability::ReviewThreads));
    assert!(!gitea.supports_forge(ForgeCapability::CiLogs));
    assert_eq!(ForgeCapabilities::all().enabled(), ForgeCapability::all());
}

#[test]
fn capability_serde_defaults_missing_flags_and_rejects_unknown_flags() {
    let caps: VcsCapabilities = serde_json::from_str("{}").unwrap();
    assert_eq!(caps, VcsCapabilities::none());

    let err = serde_json::from_str::<CapabilitySet>(r#"{"vcs":{"no_such_flag":true}}"#);
    assert!(err.is_err());
}

#[test]
fn diff_stats_and_validation_cover_binary_renames_modes_and_hunks() {
    let text_hunk = Hunk::from_parts(
        1,
        1,
        Some("@@ -1,2 +1,3 @@".to_owned()),
        &[
            (LineKind::Context, "fn main() {"),
            (LineKind::Removed, "    old();"),
            (LineKind::Added, "    new_one();"),
            (LineKind::Added, "    new_two();"),
            (LineKind::Context, "}"),
        ],
    );
    let diff = Diff {
        files: vec![
            FileDiff {
                path: "src/main.rs".to_owned(),
                status: FileStatus::Modified,
                old_mode: Some(FileMode::Regular),
                new_mode: Some(FileMode::Executable),
                rename: None,
                binary: None,
                hunks: vec![text_hunk.clone()],
                mode_change_only: false,
            },
            FileDiff {
                path: "assets/logo.png".to_owned(),
                status: FileStatus::Added,
                old_mode: None,
                new_mode: Some(FileMode::Regular),
                rename: None,
                binary: Some(BinaryDiff {
                    old_size: None,
                    new_size: Some(4096),
                    content_differs: true,
                }),
                hunks: vec![],
                mode_change_only: false,
            },
            FileDiff {
                path: "src/new_name.rs".to_owned(),
                status: FileStatus::Renamed,
                old_mode: Some(FileMode::Regular),
                new_mode: Some(FileMode::Regular),
                rename: Some(Rename {
                    from: "src/old_name.rs".to_owned(),
                    to: "src/new_name.rs".to_owned(),
                    similarity: Some(92),
                }),
                binary: None,
                hunks: vec![],
                mode_change_only: true,
            },
        ],
        truncated: false,
    };

    assert_eq!(diff.validate(), Ok(()));
    assert_eq!(
        diff.stats(),
        DiffStats {
            additions: 2,
            deletions: 1,
            files_changed: 3,
            binary_files: 1,
        }
    );
    assert!(diff.file("assets/logo.png").unwrap().binary.is_some());

    let reversed = text_hunk.reversed();
    assert_eq!(reversed.validate(), Ok(()));
    assert_eq!(reversed.additions(), 1);
    assert_eq!(reversed.deletions(), 2);
    let mut without_header = text_hunk.clone();
    without_header.header = None;
    assert_eq!(reversed.reversed(), without_header);
}

#[test]
fn diff_validation_rejects_inconsistent_hunks_files_and_duplicate_paths() {
    let mut hunk = Hunk::from_parts(1, 1, None, &[(LineKind::Context, "a")]);
    assert_eq!(hunk.validate(), Ok(()));
    hunk.old_range.count = 2;
    assert!(matches!(hunk.validate(), Err(CoreError::InvalidDiff(_))));

    let mut file = FileDiff {
        path: "blob.bin".to_owned(),
        status: FileStatus::Modified,
        old_mode: None,
        new_mode: None,
        rename: None,
        binary: Some(BinaryDiff::default()),
        hunks: vec![],
        mode_change_only: false,
    };
    assert_eq!(file.validate(), Ok(()));
    file.hunks
        .push(Hunk::from_parts(1, 1, None, &[(LineKind::Context, "a")]));
    assert!(matches!(file.validate(), Err(CoreError::InvalidDiff(_))));

    let diff = Diff {
        files: vec![file.clone(), file],
        truncated: false,
    };
    assert!(matches!(diff.validate(), Err(CoreError::InvalidDiff(_))));
}

#[test]
fn hunk_apply_and_reverse_preserve_crlf_line_endings() {
    let original = "one\r\ntwo\r\nthree\r\nfour".to_owned();
    let hunk = Hunk::from_parts(
        2,
        2,
        None,
        &[
            (LineKind::Context, "two\r"),
            (LineKind::Removed, "three\r"),
            (LineKind::Added, "THREE\r"),
        ],
    );
    let modified = hunk.apply_to_text(&original).unwrap();
    assert_eq!(modified, "one\r\ntwo\r\nTHREE\r\nfour");
    assert_eq!(hunk.reversed().apply_to_text(&modified).unwrap(), original);
}

#[test]
fn pure_insertion_hunk_applies_to_empty_lines_and_reverses() {
    let hunk = Hunk::from_parts(1, 1, None, &[(LineKind::Added, "first line")]);
    assert_eq!(hunk.old_range, LineRange::new(1, 0));
    assert_eq!(hunk.new_range, LineRange::new(1, 1));
    assert_eq!(hunk.validate(), Ok(()));

    let applied = hunk.apply_to_lines(&[]).unwrap();
    assert_eq!(applied, vec!["first line".to_owned()]);
    assert_eq!(
        hunk.reversed().apply_to_lines(&applied).unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn ref_name_strips_known_prefixes() {
    assert_eq!(RefName::new("refs/heads/main").short_name(), "main");
    assert_eq!(
        RefName::new("refs/remotes/origin/main").short_name(),
        "origin/main"
    );
    assert_eq!(RefName::new("refs/tags/v1").short_name(), "v1");
    assert_eq!(
        RefName::new("refs/bookmarks/feature").short_name(),
        "feature"
    );
    assert_eq!(RefName::new("feature").short_name(), "feature");
}

#[test]
fn change_mutability_distinguishes_commits_from_working_copy() {
    let mut change = Change {
        id: ChangeId::new("@"),
        commit_id: None,
        parents: vec![],
        kind: ChangeKind::WorkingCopy,
        status: ChangeStatus::Modified,
        title: "wip".to_owned(),
        description: "wip".to_owned(),
        author: None,
        timestamp: None,
        bookmarks: vec![],
        branches: vec![],
        diff: Diff::default(),
        is_working_copy: true,
        has_conflicts: false,
    };
    assert!(change.is_mutable());
    change.kind = ChangeKind::Commit;
    change.is_working_copy = false;
    assert!(!change.is_mutable());
}

#[test]
fn both_traits_are_object_safe() {
    fn read_vcs_caps(backend: &dyn VcsBackend) -> CapabilitySet {
        assert!(!backend.name().is_empty());
        backend.capabilities()
    }
    fn read_forge_caps(provider: &dyn ForgeProvider) -> CapabilitySet {
        assert!(!provider.name().is_empty());
        provider.capabilities()
    }
    let _ = (read_vcs_caps, read_forge_caps);
}
