//! Explicit capability flags for VCS backends and forge providers.
//!
//! The UI reads [`CapabilitySet`] to hide or adapt unsupported actions instead of
//! guessing from a backend's name. Each flag exists both as a named boolean field
//! (ergonomic for UI code and JSON fixtures) and as an enum variant (for dynamic
//! lists, logging and required-capability checks). Omitted fields in serialized
//! fixtures default to `false`; unknown fields are rejected.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Backends supported by Hallmark.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VcsKind {
    #[default]
    Git,
    Jj,
}

/// Forges supported by Hallmark.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForgeKind {
    #[default]
    GitHub,
    GitLab,
    Forgejo,
    Gitea,
}

macro_rules! capability_group {
    (
        $(#[$enum_meta:meta])* $enum_name:ident,
        $(#[$struct_meta:meta])* $struct_name:ident,
        { $( $(#[$field_meta:meta])* $variant:ident => $field:ident ),+ $(,)? }
    ) => {
        $(#[$enum_meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $enum_name {
            $( $(#[$field_meta])* $variant ),+
        }

        impl $enum_name {
            /// Stable snake_case flag name used in errors, logs and diagnostics.
            pub const fn name(self) -> &'static str {
                match self {
                    $( Self::$variant => stringify!($field) ),+
                }
            }

            /// All flags in this group, in declaration order.
            pub const fn all() -> &'static [Self] {
                &[ $( Self::$variant ),+ ]
            }
        }

        impl fmt::Display for $enum_name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.name())
            }
        }

        $(#[$struct_meta])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        pub struct $struct_name {
            $( $(#[$field_meta])* pub $field: bool ),+
        }

        impl $struct_name {
            /// No capabilities enabled (safe default for unknown backends).
            pub const fn none() -> Self {
                Self { $( $field: false ),+ }
            }

            /// Every capability in this group enabled.
            pub const fn all() -> Self {
                Self { $( $field: true ),+ }
            }

            /// Read a single capability flag.
            pub const fn get(self, cap: $enum_name) -> bool {
                match cap {
                    $( $enum_name::$variant => self.$field ),+
                }
            }

            /// Set a single capability flag.
            pub fn set(&mut self, cap: $enum_name, value: bool) {
                match cap {
                    $( $enum_name::$variant => self.$field = value ),+
                }
            }

            /// List every enabled flag, in declaration order.
            pub fn enabled(&self) -> Vec<$enum_name> {
                <$enum_name>::all()
                    .iter()
                    .copied()
                    .filter(|cap| self.get(*cap))
                    .collect()
            }

            /// Flags from `required` that this set does not provide.
            pub fn missing(&self, required: &[$enum_name]) -> Vec<$enum_name> {
                required
                    .iter()
                    .copied()
                    .filter(|cap| !self.get(*cap))
                    .collect()
            }
        }
    };
}

capability_group!(
    /// Named VCS capability flags.
    VcsCapability,
    /// Explicit VCS capability flags exposed by a [`crate::VcsBackend`].
    VcsCapabilities,
    {
        /// Has a staging index (Git index). `false` for jj.
        StagingIndex => staging_index,
        /// Can stage individual hunks or lines into the index (`git apply --cached`).
        PartialStaging => partial_staging,
        /// The working copy is itself a first-class mutable change (jj `@`).
        WorkingCopyChange => working_copy_change,
        /// Git-style branches/refs.
        Branches => branches,
        /// jj-style movable bookmarks.
        Bookmarks => bookmarks,
        /// Persistent operation log with parent links (jj op log).
        OpLog => op_log,
        /// Ref reflog (Git).
        Reflog => reflog,
        /// Plain-language undo of the last operation.
        Undo => undo,
        /// Rebase changes onto a new base.
        Rebase => rebase,
        /// Squash changes together.
        Squash => squash,
        /// Split a change into multiple changes.
        Split => split,
        /// Absorb changes into ancestors (jj).
        Absorb => absorb,
        /// Stash working-tree changes (Git).
        Stash => stash,
        /// Multiple working trees / workspaces.
        Worktrees => worktrees,
        /// Can colocate with another VCS in one directory (jj + Git).
        Colocated => colocated,
        /// Conflicts are visible as file-level conflict markers.
        ConflictMarkers => conflict_markers,
        /// Conflicts are stored as first-class commit state (jj).
        FirstClassConflicts => first_class_conflicts,
        /// Cherry-pick or duplicate a change.
        CherryPick => cherry_pick,
        /// Reuse recorded conflict resolutions (Git rerere).
        Rerere => rerere,
        /// Push to a remote.
        Push => push,
        /// Fetch from a remote.
        Fetch => fetch,
        /// Pull (fetch + integrate) from a remote.
        Pull => pull,
        /// Submodule support.
        Submodules => submodules,
    }
);

capability_group!(
    /// Named forge capability flags.
    ForgeCapability,
    /// Explicit forge capability flags exposed by a [`crate::ForgeProvider`].
    ForgeCapabilities,
    {
        /// Pull requests (GitHub, Forgejo, Gitea).
        PullRequests => pull_requests,
        /// Merge requests (GitLab).
        MergeRequests => merge_requests,
        /// Fork-based contributions.
        Forks => forks,
        /// Draft / WIP pull or merge requests.
        DraftPrs => draft_prs,
        /// Inline file/line comments.
        InlineComments => inline_comments,
        /// Grouped review threads with replies.
        ReviewThreads => review_threads,
        /// Resolving and reopening review threads.
        ResolveThreads => resolve_threads,
        /// Suggested changes embedded in comments.
        SuggestedChanges => suggested_changes,
        /// Approve reviews.
        Approvals => approvals,
        /// Request-changes review decisions.
        RequestChanges => request_changes,
        /// CI status / check runs on the head commit.
        CiStatus => ci_status,
        /// Retrieving logs for a CI check run.
        CiLogs => ci_logs,
        /// Labels on PRs/MRs.
        Labels => labels,
        /// Milestones on PRs/MRs.
        Milestones => milestones,
        /// Reviewer assignment.
        Reviewers => reviewers,
        /// One-click checkout of the PR/MR head as a local worktree.
        WorktreeCheckout => worktree_checkout,
        /// GraphQL API available in addition to REST.
        Graphql => graphql,
        /// PRs/MRs from a different repository/namespace.
        CrossRepoPrs => cross_repo_prs,
        /// Deleting the source branch after merge.
        DeleteSourceBranch => delete_source_branch,
    }
);

impl VcsCapabilities {
    /// Reference profile for the Git backend (`gix` reads + `git` CLI writes).
    pub const fn git() -> Self {
        Self {
            staging_index: true,
            partial_staging: true,
            working_copy_change: false,
            branches: true,
            bookmarks: false,
            op_log: false,
            reflog: true,
            undo: true,
            rebase: true,
            squash: true,
            split: false,
            absorb: false,
            stash: true,
            worktrees: true,
            colocated: false,
            conflict_markers: true,
            first_class_conflicts: false,
            cherry_pick: true,
            rerere: true,
            push: true,
            fetch: true,
            pull: true,
            submodules: true,
        }
    }

    /// Reference profile for the opt-in jj backend. Notably has no staging
    /// index or partial staging, and exposes the working-copy change, bookmarks
    /// and the operation log instead.
    pub const fn jj() -> Self {
        Self {
            staging_index: false,
            partial_staging: false,
            working_copy_change: true,
            branches: false,
            bookmarks: true,
            op_log: true,
            reflog: false,
            undo: true,
            rebase: true,
            squash: true,
            split: true,
            absorb: true,
            stash: false,
            worktrees: true,
            colocated: true,
            conflict_markers: true,
            first_class_conflicts: true,
            cherry_pick: true,
            rerere: false,
            push: true,
            fetch: true,
            pull: false,
            submodules: false,
        }
    }
}

impl ForgeCapabilities {
    /// Reference profile for GitHub (REST + GraphQL).
    pub const fn github() -> Self {
        Self {
            pull_requests: true,
            merge_requests: false,
            forks: true,
            draft_prs: true,
            inline_comments: true,
            review_threads: true,
            resolve_threads: true,
            suggested_changes: true,
            approvals: true,
            request_changes: true,
            ci_status: true,
            ci_logs: true,
            labels: true,
            milestones: true,
            reviewers: true,
            worktree_checkout: true,
            graphql: true,
            cross_repo_prs: true,
            delete_source_branch: true,
        }
    }

    /// Reference profile for GitLab (merge requests, discussions, pipelines).
    pub const fn gitlab() -> Self {
        Self {
            pull_requests: false,
            merge_requests: true,
            forks: true,
            draft_prs: true,
            inline_comments: true,
            review_threads: true,
            resolve_threads: true,
            suggested_changes: true,
            approvals: true,
            request_changes: false,
            ci_status: true,
            ci_logs: true,
            labels: true,
            milestones: true,
            reviewers: true,
            worktree_checkout: true,
            graphql: false,
            cross_repo_prs: false,
            delete_source_branch: true,
        }
    }

    /// Conservative shared baseline for Forgejo (including Codeberg).
    pub const fn forgejo() -> Self {
        Self::gitea_family()
    }

    /// Conservative shared baseline for Gitea.
    pub const fn gitea() -> Self {
        Self::gitea_family()
    }

    const fn gitea_family() -> Self {
        Self {
            pull_requests: true,
            merge_requests: false,
            forks: true,
            draft_prs: true,
            inline_comments: true,
            review_threads: false,
            resolve_threads: false,
            suggested_changes: false,
            approvals: true,
            request_changes: true,
            ci_status: true,
            ci_logs: false,
            labels: true,
            milestones: true,
            reviewers: true,
            worktree_checkout: true,
            graphql: false,
            cross_repo_prs: true,
            delete_source_branch: true,
        }
    }
}

/// A capability from either group, for uniform checks and diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Vcs(VcsCapability),
    Forge(ForgeCapability),
}

impl Capability {
    /// Stable snake_case flag name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Vcs(cap) => cap.name(),
            Self::Forge(cap) => cap.name(),
        }
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl From<Capability> for String {
    fn from(cap: Capability) -> Self {
        cap.name().to_owned()
    }
}

impl From<VcsCapability> for String {
    fn from(cap: VcsCapability) -> Self {
        cap.name().to_owned()
    }
}

impl From<ForgeCapability> for String {
    fn from(cap: ForgeCapability) -> Self {
        cap.name().to_owned()
    }
}

impl From<VcsCapability> for Capability {
    fn from(cap: VcsCapability) -> Self {
        Self::Vcs(cap)
    }
}

impl From<ForgeCapability> for Capability {
    fn from(cap: ForgeCapability) -> Self {
        Self::Forge(cap)
    }
}

/// Combined capability set returned by [`crate::VcsBackend::capabilities`] and
/// [`crate::ForgeProvider::capabilities`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CapabilitySet {
    pub vcs: VcsCapabilities,
    pub forge: ForgeCapabilities,
}

impl CapabilitySet {
    /// A set with only VCS flags populated.
    pub const fn vcs(vcs: VcsCapabilities) -> Self {
        Self {
            vcs,
            forge: ForgeCapabilities::none(),
        }
    }

    /// A set with only forge flags populated.
    pub const fn forge(forge: ForgeCapabilities) -> Self {
        Self {
            vcs: VcsCapabilities::none(),
            forge,
        }
    }

    /// Check a capability from either group.
    pub fn supports(self, cap: impl Into<Capability>) -> bool {
        match cap.into() {
            Capability::Vcs(c) => self.vcs.get(c),
            Capability::Forge(c) => self.forge.get(c),
        }
    }

    /// Check a VCS capability flag.
    pub const fn supports_vcs(self, cap: VcsCapability) -> bool {
        self.vcs.get(cap)
    }

    /// Check a forge capability flag.
    pub const fn supports_forge(self, cap: ForgeCapability) -> bool {
        self.forge.get(cap)
    }

    /// Required VCS flags that are missing from this set.
    pub fn missing_vcs(&self, required: &[VcsCapability]) -> Vec<VcsCapability> {
        self.vcs.missing(required)
    }

    /// Required forge flags that are missing from this set.
    pub fn missing_forge(&self, required: &[ForgeCapability]) -> Vec<ForgeCapability> {
        self.forge.missing(required)
    }

    /// All enabled flags from both groups.
    pub fn enabled(&self) -> Vec<Capability> {
        self.vcs
            .enabled()
            .into_iter()
            .map(Capability::Vcs)
            .chain(self.forge.enabled().into_iter().map(Capability::Forge))
            .collect()
    }
}
