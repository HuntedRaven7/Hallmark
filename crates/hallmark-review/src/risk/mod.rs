//! Pluggable, per-repo configurable risk flags computed from a [`Diff`] and [`RepoState`].
//!
//! Flags never contain diff line text or candidate secrets: they carry plain-language
//! messages plus file/line [`Anchor`]s, so callers can navigate to the offending lines
//! without leaking secret material into UI state, fixtures or logs.
//!
//! ```no_run
//! use hallmark_core::Diff;
//! use hallmark_review::risk::{RepoState, RiskConfig, RiskEngine};
//!
//! let diff = Diff::default();
//! let report = RiskEngine::default().analyze(&diff, &RepoState::default(), &RiskConfig::default());
//! assert!(!report.has_active());
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use hallmark_core::{Diff, Repo};
use serde::{Deserialize, Serialize};

mod rules;

pub use rules::BUILTIN_RULE_IDS;

/// Category of a risk flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlagKind {
    /// A test file or test case was deleted.
    DeletedTest,
    /// A test was marked ignored/skipped.
    SkippedTest,
    /// A dependency was added or changed in a package manifest.
    NewDependency,
    /// A dependency lockfile changed.
    LockfileChurn,
    /// A possible credential or high-entropy secret was added.
    PossibleSecret,
    /// CI configuration changed.
    CiConfigChange,
    /// A forced / non-fast-forward update to a published ref.
    PublishedHistoryRewritten,
    /// The diff exceeds configured size thresholds.
    LargeDiff,
    /// File mode, type or executable bit changed.
    PermissionChange,
}

impl FlagKind {
    /// Stable snake_case name, useful for config and display.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeletedTest => "deleted_test",
            Self::SkippedTest => "skipped_test",
            Self::NewDependency => "new_dependency",
            Self::LockfileChurn => "lockfile_churn",
            Self::PossibleSecret => "possible_secret",
            Self::CiConfigChange => "ci_config_change",
            Self::PublishedHistoryRewritten => "published_history_rewritten",
            Self::LargeDiff => "large_diff",
            Self::PermissionChange => "permission_change",
        }
    }
}

/// How much attention a flag deserves.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Informational note.
    #[default]
    Info,
    /// Worth a closer look before pushing or merging.
    Warning,
    /// High-risk; review carefully.
    High,
}

/// A file/line anchor linking a flag to the exact place in the diff.
///
/// `old_line` and `new_line` are 1-based positions on the respective sides of the
/// diff; file-level flags leave both as `None`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Anchor {
    pub path: String,
    pub old_line: Option<u64>,
    pub new_line: Option<u64>,
}

impl Anchor {
    #[must_use]
    pub fn new(path: impl Into<String>, old_line: Option<u64>, new_line: Option<u64>) -> Self {
        Self {
            path: path.into(),
            old_line,
            new_line,
        }
    }

    #[must_use]
    pub fn file(path: impl Into<String>) -> Self {
        Self::new(path, None, None)
    }
}

/// A recorded reason for suppressing a false-positive flag.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suppression {
    /// Why this flag is a false positive. Never empty for an active suppression.
    pub reason: String,
    /// Unix seconds, when known.
    pub recorded_at: Option<i64>,
}

impl Suppression {
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            recorded_at: None,
        }
    }
}

/// Persistent per-repo suppression rule.
///
/// A suppression is only applied when [`Self::reason`] is non-empty, so every
/// suppressed flag carries a recorded explanation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuppressionRule {
    /// Rule id to suppress, or `"*"` for any rule.
    pub rule: String,
    /// Optional path glob (`*`, `?`) or directory prefix within the repo.
    pub path: Option<String>,
    /// Mandatory human-readable reason.
    pub reason: String,
}

impl SuppressionRule {
    #[must_use]
    pub fn matches(&self, rule: &str, path: Option<&str>) -> bool {
        if self.reason.trim().is_empty() {
            return false;
        }
        if self.rule != "*" && self.rule != rule {
            return false;
        }
        match (&self.path, path) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(pattern), Some(candidate)) => wildcard_match(pattern, candidate),
        }
    }
}

/// One computed risk flag, with file/line anchors and optional suppression.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskFlag {
    /// Deterministic identifier (`{rule}:{path}:{old_line}:{new_line}:{index}`).
    pub id: String,
    /// Rule id that produced this flag (configurable and stable).
    pub rule: String,
    pub kind: FlagKind,
    pub severity: Severity,
    /// Plain-language summary; never contains diff content or secret candidates.
    pub message: String,
    /// Additional non-sensitive detail (e.g. category or counts).
    pub detail: Option<String>,
    pub anchors: Vec<Anchor>,
    /// Present when the flag was suppressed as a false positive.
    pub suppression: Option<Suppression>,
}

impl RiskFlag {
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.suppression.is_none()
    }

    /// First path referenced by this flag, if any.
    #[must_use]
    pub fn primary_path(&self) -> Option<&str> {
        self.anchors.first().map(|anchor| anchor.path.as_str())
    }
}

/// Collection of flags produced by an [`RiskEngine`] analysis.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskReport {
    pub flags: Vec<RiskFlag>,
}

impl RiskReport {
    #[must_use]
    pub fn active(&self) -> impl Iterator<Item = &RiskFlag> {
        self.flags.iter().filter(|flag| flag.is_active())
    }

    #[must_use]
    pub fn suppressed(&self) -> impl Iterator<Item = &RiskFlag> {
        self.flags.iter().filter(|flag| !flag.is_active())
    }

    #[must_use]
    pub fn has_active(&self) -> bool {
        self.active().next().is_some()
    }

    #[must_use]
    pub fn by_kind(&self, kind: FlagKind) -> impl Iterator<Item = &RiskFlag> {
        self.flags.iter().filter(move |flag| flag.kind == kind)
    }

    /// Record a one-off suppression matching a rule id (or `"*"`) and optionally a
    /// path glob. Returns the number of flags suppressed. An empty reason is ignored.
    pub fn suppress_matching(
        &mut self,
        rule: &str,
        path: Option<&str>,
        reason: impl Into<String>,
    ) -> usize {
        let reason = reason.into();
        if reason.trim().is_empty() {
            return 0;
        }
        let suppression = Suppression {
            reason,
            recorded_at: None,
        };
        let rule_matcher = SuppressionRule {
            rule: rule.to_owned(),
            path: path.map(str::to_owned),
            reason: suppression.reason.clone(),
        };
        let mut count = 0;
        for flag in &mut self.flags {
            if rule_matcher.matches(&flag.rule, flag.primary_path()) && flag.suppression.is_none() {
                flag.suppression = Some(suppression.clone());
                count += 1;
            }
        }
        count
    }
}

/// Size thresholds for the large-diff rule. A value of `0` disables that check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RiskThresholds {
    pub max_files: usize,
    pub max_lines_changed: u64,
    pub max_single_file_lines: u64,
}

impl Default for RiskThresholds {
    fn default() -> Self {
        Self {
            max_files: 20,
            max_lines_changed: 400,
            max_single_file_lines: 250,
        }
    }
}

/// Tuning for the possible-secret rule.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecretOptions {
    /// Minimum Shannon entropy (bits/character) for an unknown token.
    pub min_entropy: f64,
    /// Minimum length of a high-entropy token candidate.
    pub min_token_len: usize,
    /// Cap on flags emitted per file.
    pub max_flags_per_file: usize,
    /// Extra path globs excluded from secret scanning.
    pub excluded_paths: Vec<String>,
}

impl Default for SecretOptions {
    fn default() -> Self {
        Self {
            min_entropy: 3.8,
            min_token_len: 28,
            max_flags_per_file: 5,
            excluded_paths: Vec::new(),
        }
    }
}

/// Per-repo configuration of the risk engine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RiskConfig {
    /// When set, only these rule ids run (custom rules must be listed too).
    pub enabled_rules: Option<Vec<String>>,
    /// Rule ids to skip even if enabled.
    pub disabled_rules: Vec<String>,
    pub thresholds: RiskThresholds,
    pub suppressions: Vec<SuppressionRule>,
    /// Manifest paths that can introduce dependencies.
    pub dependency_manifests: Vec<String>,
    /// Lockfile paths whose churn should be flagged.
    pub lockfiles: Vec<String>,
    /// CI configuration paths/globs.
    pub ci_paths: Vec<String>,
    /// Path globs treated as tests.
    pub test_path_patterns: Vec<String>,
    /// Patterns (plain substrings, case-insensitive) marking a skipped test.
    pub test_skip_patterns: Vec<String>,
    pub secret: SecretOptions,
}

impl Default for RiskConfig {
    fn default() -> Self {
        Self {
            enabled_rules: None,
            disabled_rules: Vec::new(),
            thresholds: RiskThresholds::default(),
            suppressions: Vec::new(),
            dependency_manifests: rules::DEFAULT_DEPENDENCY_MANIFESTS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            lockfiles: rules::DEFAULT_LOCKFILES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            ci_paths: rules::DEFAULT_CI_PATHS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            test_path_patterns: rules::DEFAULT_TEST_PATHS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            test_skip_patterns: rules::DEFAULT_SKIP_PATTERNS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            secret: SecretOptions::default(),
        }
    }
}

impl RiskConfig {
    /// Validate configuration values; callers loading a config from disk should
    /// check this before passing it to [`RiskEngine::analyze`].
    pub fn validate(&self) -> crate::Result<()> {
        for suppression in &self.suppressions {
            if suppression.reason.trim().is_empty() {
                return Err(crate::ReviewError::InvalidConfig(
                    "suppression rule requires a non-empty reason".to_owned(),
                ));
            }
        }
        if !(0.0..=8.0).contains(&self.secret.min_entropy) || self.secret.min_entropy.is_nan() {
            return Err(crate::ReviewError::InvalidConfig(
                "secret.min_entropy must be within 0.0..=8.0".to_owned(),
            ));
        }
        Ok(())
    }

    fn rule_enabled(&self, rule: &str, kind: FlagKind) -> bool {
        if let Some(enabled) = &self.enabled_rules {
            if !enabled.iter().any(|id| id == rule || id == kind.as_str()) {
                return false;
            }
        }
        !self
            .disabled_rules
            .iter()
            .any(|id| id == rule || id == kind.as_str())
    }
}

/// A single ref update as part of a push or history operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefUpdate {
    /// Fully qualified ref, e.g. `refs/heads/main`.
    pub ref_name: String,
    pub old_oid: Option<String>,
    pub new_oid: Option<String>,
    /// True when the update is not a fast-forward (rewrite of existing commits).
    pub non_fast_forward: bool,
}

impl RefUpdate {
    #[must_use]
    pub fn force_push(
        ref_name: impl Into<String>,
        old_oid: impl Into<String>,
        new_oid: impl Into<String>,
    ) -> Self {
        Self {
            ref_name: ref_name.into(),
            old_oid: Some(old_oid.into()),
            new_oid: Some(new_oid.into()),
            non_fast_forward: true,
        }
    }
}

/// Repo state needed in addition to the diff to detect history rewrites and
/// attribute flags to a repository.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RepoState {
    pub repo: Option<Repo>,
    /// Published remote tips, keyed by ref name (e.g. `refs/heads/main` -> OID).
    pub published_refs: BTreeMap<String, String>,
    /// Pending or completed ref updates (e.g. the refspec of a push).
    pub ref_updates: Vec<RefUpdate>,
    /// Destructive operation labels observed in the reflog/op log (e.g. `rebase`).
    pub rewrite_operations: Vec<String>,
}

impl RepoState {
    #[must_use]
    pub fn with_published_ref(
        mut self,
        ref_name: impl Into<String>,
        oid: impl Into<String>,
    ) -> Self {
        self.published_refs.insert(ref_name.into(), oid.into());
        self
    }

    pub fn record_update(&mut self, update: RefUpdate) {
        self.ref_updates.push(update);
    }
}

/// Inputs passed to each [`RiskRule`].
#[derive(Clone, Debug)]
pub struct RiskContext<'a> {
    pub diff: &'a Diff,
    pub state: &'a RepoState,
    pub config: &'a RiskConfig,
}

/// Pluggable risk rule. Implement this trait and register it on a [`RuleSet`].
///
/// Implementations must be pure and infallible, must never include diff line text
/// or secret candidates in flag messages/details, and should return flags with
/// deterministic ordering and ids.
pub trait RiskRule: Send + Sync + fmt::Debug {
    fn id(&self) -> &'static str;
    fn kind(&self) -> FlagKind;
    fn evaluate(&self, ctx: &RiskContext<'_>) -> Vec<RiskFlag>;
}

/// A collection of pluggable rules (built-in and custom).
#[derive(Clone)]
pub struct RuleSet {
    rules: Vec<Arc<dyn RiskRule>>,
}

impl fmt::Debug for RuleSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.rules.iter().map(|rule| rule.id()))
            .finish()
    }
}

impl Default for RuleSet {
    fn default() -> Self {
        Self::with_builtins()
    }
}

impl RuleSet {
    /// An empty rule set, for callers that want to opt in explicitly.
    #[must_use]
    pub fn empty() -> Self {
        Self { rules: Vec::new() }
    }

    /// All built-in rules in deterministic order.
    #[must_use]
    pub fn with_builtins() -> Self {
        Self {
            rules: rules::builtin_rules(),
        }
    }

    /// Register an additional rule (built-in or custom).
    pub fn register(&mut self, rule: impl RiskRule + 'static) {
        self.rules.push(Arc::new(rule));
    }

    /// Register a shared rule instance.
    pub fn register_shared(&mut self, rule: Arc<dyn RiskRule>) {
        self.rules.push(rule);
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    #[must_use]
    pub fn ids(&self) -> Vec<&'static str> {
        self.rules.iter().map(|rule| rule.id()).collect()
    }
}

/// Computes risk flags from a diff, repository state and per-repo configuration.
#[derive(Clone, Debug, Default)]
pub struct RiskEngine {
    rules: RuleSet,
}

impl RiskEngine {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_rules(rules: RuleSet) -> Self {
        Self { rules }
    }

    /// Access the rule set to register custom rules or replace built-ins.
    pub fn rules_mut(&mut self) -> &mut RuleSet {
        &mut self.rules
    }

    /// Evaluate all enabled rules and apply configured false-positive suppressions.
    ///
    /// Never panics on arbitrary diffs or repo state.
    #[must_use]
    pub fn analyze(&self, diff: &Diff, state: &RepoState, config: &RiskConfig) -> RiskReport {
        let ctx = RiskContext {
            diff,
            state,
            config,
        };
        let mut flags = Vec::new();
        for rule in &self.rules.rules {
            if !config.rule_enabled(rule.id(), rule.kind()) {
                continue;
            }
            let mut produced = rule.evaluate(&ctx);
            flags.append(&mut produced);
        }
        flags.sort_by(|a, b| {
            (
                a.rule.as_str(),
                a.primary_path().unwrap_or(""),
                a.anchors.first().and_then(|anchor| anchor.old_line),
                a.anchors.first().and_then(|anchor| anchor.new_line),
                a.id.as_str(),
            )
                .cmp(&(
                    b.rule.as_str(),
                    b.primary_path().unwrap_or(""),
                    b.anchors.first().and_then(|anchor| anchor.old_line),
                    b.anchors.first().and_then(|anchor| anchor.new_line),
                    b.id.as_str(),
                ))
        });
        for flag in &mut flags {
            for suppression in &config.suppressions {
                if suppression.matches(&flag.rule, flag.primary_path()) {
                    flag.suppression = Some(Suppression {
                        reason: suppression.reason.clone(),
                        recorded_at: None,
                    });
                    break;
                }
            }
        }
        RiskReport { flags }
    }
}

/// Defensive parser for arbitrary bytes used by the fuzz target and proptests.
///
/// Converts line-prefixed input (`+`, `-`, ` `, `# <path>`) into a valid [`Diff`]
/// and runs the default engine with default config. Bounded in size; never panics.
#[must_use]
pub fn fuzz_risk_engine(data: &[u8]) -> RiskReport {
    const MAX_LINES: usize = 256;
    let text = String::from_utf8_lossy(data);
    let mut raw: Vec<(hallmark_core::LineKind, String)> = Vec::new();
    let mut path = "fuzz.txt".to_owned();
    for line in text.lines().take(MAX_LINES) {
        if let Some(rest) = line.strip_prefix("# path=") {
            if !rest.is_empty() && rest.len() <= 256 {
                path = rest.to_owned();
            }
            continue;
        }
        let (kind, content) = match line.as_bytes().first() {
            Some(b'+') => (hallmark_core::LineKind::Added, &line[1..]),
            Some(b'-') => (hallmark_core::LineKind::Removed, &line[1..]),
            Some(b' ') => (hallmark_core::LineKind::Context, &line[1..]),
            _ => (hallmark_core::LineKind::Context, line),
        };
        raw.push((kind, content.chars().take(512).collect()));
    }
    if raw.is_empty() {
        raw.push((hallmark_core::LineKind::Context, String::new()));
    }
    let refs: Vec<(hallmark_core::LineKind, &str)> = raw
        .iter()
        .map(|(kind, text)| (*kind, text.as_str()))
        .collect();
    let hunk = hallmark_core::Hunk::from_parts(1, 1, None, &refs);
    let diff = Diff {
        files: vec![hallmark_core::FileDiff {
            path,
            status: hallmark_core::FileStatus::Modified,
            old_mode: None,
            new_mode: None,
            rename: None,
            binary: None,
            hunks: vec![hunk],
            mode_change_only: false,
        }],
        truncated: false,
    };
    RiskEngine::default().analyze(&diff, &RepoState::default(), &RiskConfig::default())
}

/// Glob matching supporting `*` (any sequence) and `?` (any single character),
/// plus directory-prefix matching when the pattern contains no wildcards.
#[must_use]
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    if pattern.is_empty() {
        return text.is_empty();
    }
    if !pattern.contains(['*', '?']) {
        return text == pattern || text.starts_with(&format!("{pattern}/"));
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut pi = 0;
    let mut ti = 0;
    let mut star: Option<usize> = None;
    let mut match_ti = 0;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            match_ti = ti;
            pi += 1;
        } else if let Some(star_idx) = star {
            pi = star_idx + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}
