//! End-to-end suite for Hallmark milestones M0–M6 (issue #72).
//!
//! One scenario per milestone feature, driving the headless Rune `hallmark-app` binary against
//! real git and jj repositories and recorded forge fixtures. See `docs/e2e-snapshots.md` for
//! the PNG baseline review process and `.github/workflows/e2e.yml` for the three-OS CI matrix.

#![forbid(unsafe_code)]

mod common;
mod m0_shell;
mod m1_git;
mod m2_jj;
mod m3_github;
mod m4_forges;
mod m5_ux;
mod m6_agent;
mod m7_absorb;
mod m7_agent_task;
mod m7_apply_unapply;
mod m7_assignment;
mod m7_commit_card_actions;
mod m7_desktop_chrome;
mod m7_edit_mode;
mod m7_focus_pane;
mod m7_jj_capabilities;
mod m7_keyboard_a11y;
mod m7_lane_cards;
mod m7_operations_timeline;
mod m7_performance;
mod m7_persist;
mod m7_pr_review;
mod m7_prepush;
mod m7_split_groups;
mod m7_stacked_lanes;
mod m7_tabs;
mod m7_theme;
mod m7_unassigned;
mod m7_workspace_bar;
