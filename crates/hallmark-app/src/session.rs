//! Serde-safe session model, registry and lifecycle (#115).
//!
//! This module backs the M7 tab strip by unifying branch lanes, stacked lanes,
//! PR reviews, jj change stacks and worktree/agent tasks. It has no UI or I/O
//! dependencies: sessions are plain JSON-safe data, and capability gating is
//! driven explicitly by [`CapabilitySet`].
