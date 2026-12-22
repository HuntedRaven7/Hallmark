//! Built-in risk rules. Each rule is an independent [`RiskRule`] implementation
//! so callers can add their own rules to a [`RuleSet`](super::RuleSet).

use std::collections::HashSet;
use std::sync::Arc;

use hallmark_core::{Diff, FileDiff, FileMode, FileStatus, LineKind};

use super::{
    Anchor, FlagKind, RiskConfig, RiskContext, RiskFlag, RiskRule, Severity, wildcard_match,
};

pub const DEFAULT_DEPENDENCY_MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "requirements.txt",
    "go.mod",
    "Gemfile",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "composer.json",
    "Package.swift",
    "mix.exs",
    "pubspec.yaml",
    "deno.json",
];

pub const DEFAULT_LOCKFILES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "poetry.lock",
    "Pipfile.lock",
    "uv.lock",
    "go.sum",
    "Gemfile.lock",
    "composer.lock",
    "flake.lock",
    "packages.lock.json",
];

pub const DEFAULT_CI_PATHS: &[&str] = &[
    ".github/workflows/*",
    ".github/actions/*",
    ".gitlab-ci.yml",
    ".circleci/*",
    ".travis.yml",
    "Jenkinsfile",
    "azure-pipelines.yml",
    ".buildkite/*",
    "bitbucket-pipelines.yml",
    "appveyor.yml",
];

pub const DEFAULT_TEST_PATHS: &[&str] = &[
    "tests/*",
    "test/*",
    "__tests__/*",
    "spec/*",
    "*_test.rs",
    "*_spec.rs",
    "*.test.ts",
    "*.test.tsx",
    "*.test.js",
    "*.test.jsx",
    "*.spec.ts",
    "*.spec.js",
    "test_*.py",
    "*_test.go",
    "*Test.java",
    "*Tests.cs",
    "*.feature",
];

pub const DEFAULT_SKIP_PATTERNS: &[&str] = &[
    "#[ignore",
    "it.skip",
    "test.skip",
    "describe.skip",
    "xit(",
    "xdescribe(",
    "skipTests",
    "pytest.mark.skip",
    "t.Skip(",
    "@Ignore",
    "skip_test",
];

/// Stable ids of all built-in rules, for use in `RiskConfig::disabled_rules` or
/// `RiskConfig::enabled_rules`.
pub const BUILTIN_RULE_IDS: &[&str] = &[
    "risk.deleted_test",
    "risk.skipped_test",
    "risk.new_dependency",
    "risk.lockfile_churn",
    "risk.possible_secret",
    "risk.ci_config",
    "risk.published_history",
    "risk.large_diff",
    "risk.permission_change",
];

#[must_use]
pub fn builtin_rules() -> Vec<Arc<dyn RiskRule>> {
    vec![
        Arc::new(DeletedTestRule),
        Arc::new(SkippedTestRule),
        Arc::new(NewDependencyRule),
        Arc::new(LockfileChurnRule),
        Arc::new(PossibleSecretRule),
        Arc::new(CiConfigRule),
        Arc::new(PublishedHistoryRule),
        Arc::new(LargeDiffRule),
        Arc::new(PermissionChangeRule),
    ]
}

fn make_flag(
    rule: &'static str,
    kind: FlagKind,
    severity: Severity,
    message: impl Into<String>,
    detail: Option<String>,
    anchors: Vec<Anchor>,
    index: usize,
) -> RiskFlag {
    let (path, old_line, new_line) = match anchors.first() {
        Some(anchor) => (
            anchor.path.as_str(),
            anchor.old_line.unwrap_or(0),
            anchor.new_line.unwrap_or(0),
        ),
        None => ("", 0, 0),
    };
    RiskFlag {
        id: format!("{rule}:{path}:{old_line}:{new_line}:{index}"),
        rule: rule.to_owned(),
        kind,
        severity,
        message: message.into(),
        detail,
        anchors,
        suppression: None,
    }
}

/// First changed line anchor in the diff, falling back to the first file path.
fn first_anchor(diff: &Diff) -> Option<Anchor> {
    let file = diff.files.first()?;
    for hunk in &file.hunks {
        if let Some(line) = hunk.lines.first() {
            return Some(Anchor::new(file.path.clone(), line.old_line, line.new_line));
        }
    }
    Some(Anchor::file(file.path.clone()))
}

/// First line anchor of a specific file, falling back to a file-only anchor.
fn file_anchor(file: &FileDiff) -> Anchor {
    for hunk in &file.hunks {
        if let Some(line) = hunk.lines.first() {
            return Anchor::new(file.path.clone(), line.old_line, line.new_line);
        }
    }
    Anchor::file(file.path.clone())
}

fn file_change_counts(file: &FileDiff) -> (u64, u64) {
    let mut added = 0;
    let mut deleted = 0;
    for hunk in &file.hunks {
        added += hunk.additions();
        deleted += hunk.deletions();
    }
    (added, deleted)
}

fn matches_any(path: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| wildcard_match(pattern, path))
}

fn is_test_path(path: &str, config: &RiskConfig) -> bool {
    matches_any(path, &config.test_path_patterns)
}

fn is_test_declaration(text: &str) -> bool {
    const PATTERNS: &[&str] = &[
        "#[test",
        "#[tokio::test",
        "#[cfg(test)]",
        "fn test_",
        "def test_",
        "it(",
        "test(",
        "describe(",
        "@Test",
        "func Test",
        "TEST(",
        "test '",
        "test \"",
    ];
    let trimmed = text.trim();
    PATTERNS.iter().any(|pattern| trimmed.contains(pattern))
}

fn is_skip_declaration(text: &str, patterns: &[String]) -> bool {
    let lower = text.to_ascii_lowercase();
    patterns
        .iter()
        .any(|pattern| lower.contains(&pattern.to_ascii_lowercase()))
}

/// Deleted test files or removed test declarations.
#[derive(Clone, Copy, Debug)]
pub struct DeletedTestRule;

impl RiskRule for DeletedTestRule {
    fn id(&self) -> &'static str {
        "risk.deleted_test"
    }

    fn kind(&self) -> FlagKind {
        FlagKind::DeletedTest
    }

    fn evaluate(&self, ctx: &RiskContext<'_>) -> Vec<RiskFlag> {
        let mut flags = Vec::new();
        let mut seen = HashSet::new();
        for file in &ctx.diff.files {
            let deleted_test_file = file.status == FileStatus::Deleted
                && (is_test_path(&file.path, ctx.config)
                    || file
                        .rename
                        .as_ref()
                        .is_some_and(|r| is_test_path(&r.from, ctx.config)));
            if deleted_test_file {
                let anchor = file_anchor(file);
                let key = (file.path.clone(), anchor.old_line, anchor.new_line);
                if seen.insert(key) {
                    flags.push(make_flag(
                        self.id(),
                        self.kind(),
                        Severity::High,
                        format!("Test file deleted: {}", file.path),
                        Some("a whole test file was removed".to_owned()),
                        vec![anchor],
                        flags.len(),
                    ));
                }
            }
            for hunk in &file.hunks {
                for line in &hunk.lines {
                    if line.kind != LineKind::Removed || !is_test_declaration(&line.text) {
                        continue;
                    }
                    let anchor = Anchor::new(file.path.clone(), line.old_line, None);
                    let key = (file.path.clone(), anchor.old_line, anchor.new_line);
                    if seen.insert(key) {
                        flags.push(make_flag(
                            self.id(),
                            self.kind(),
                            Severity::High,
                            format!("Test removed in {}", file.path),
                            Some("a test declaration or test case was deleted".to_owned()),
                            vec![anchor],
                            flags.len(),
                        ));
                    }
                }
            }
        }
        flags
    }
}

/// Tests marked ignored or skipped.
#[derive(Clone, Copy, Debug)]
pub struct SkippedTestRule;

impl RiskRule for SkippedTestRule {
    fn id(&self) -> &'static str {
        "risk.skipped_test"
    }

    fn kind(&self) -> FlagKind {
        FlagKind::SkippedTest
    }

    fn evaluate(&self, ctx: &RiskContext<'_>) -> Vec<RiskFlag> {
        let mut flags = Vec::new();
        for file in &ctx.diff.files {
            for hunk in &file.hunks {
                for line in &hunk.lines {
                    if line.kind != LineKind::Added
                        || !is_skip_declaration(&line.text, &ctx.config.test_skip_patterns)
                    {
                        continue;
                    }
                    let anchor = Anchor::new(file.path.clone(), None, line.new_line);
                    flags.push(make_flag(
                        self.id(),
                        self.kind(),
                        Severity::Warning,
                        format!("Test skipped in {}", file.path),
                        Some("a test was marked ignored or skipped".to_owned()),
                        vec![anchor],
                        flags.len(),
                    ));
                }
            }
        }
        flags
    }
}

fn is_dependency_manifest(path: &str, config: &RiskConfig) -> bool {
    matches_any(path, &config.dependency_manifests)
}

fn is_lockfile(path: &str, config: &RiskConfig) -> bool {
    matches_any(path, &config.lockfiles)
}

fn dependency_section(line: &str, path: &str) -> Option<bool> {
    let trimmed = line.trim();
    let lower = trimmed.to_ascii_lowercase();
    if path.ends_with(".toml") {
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            return Some(lower.contains("dependencies"));
        }
        return None;
    }
    if path.ends_with(".json") || path.ends_with(".yaml") || path.ends_with(".yml") {
        if lower.contains("dependencies") || lower.contains("DEPENDENCIES") {
            return Some(true);
        }
        if trimmed == "}" || trimmed == "]," || trimmed == "]" {
            return Some(false);
        }
        return None;
    }
    if path.ends_with(".mod") || path.starts_with("requirements") || path == "Gemfile" {
        return Some(true);
    }
    None
}

fn looks_like_dependency_entry(path: &str, text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
        return false;
    }
    if path.ends_with(".toml") {
        if trimmed.starts_with('[') {
            return false;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            return false;
        };
        let key = key.trim();
        let value = value.trim();
        if key.is_empty() || value.is_empty() {
            return false;
        }
        return !matches!(
            key,
            "version" | "name" | "edition" | "license" | "description"
        );
    }
    if path.ends_with(".json") {
        if !trimmed.starts_with('"') || !trimmed.contains(':') {
            return false;
        }
        let lower = trimmed.to_ascii_lowercase();
        return !lower.contains("\"version\"")
            && !lower.contains("\"name\"")
            && !lower.contains("\"private\"")
            && !lower.contains("\"description\"")
            && !lower.contains("\"license\"");
    }
    if path.starts_with("requirements") {
        return trimmed.contains("==") || trimmed.contains(">=") || trimmed.contains("~=");
    }
    if path.ends_with(".mod") {
        return trimmed.starts_with("require ") || trimmed.starts_with("require(");
    }
    false
}

/// Added dependencies in package manifests.
#[derive(Clone, Copy, Debug)]
pub struct NewDependencyRule;

impl RiskRule for NewDependencyRule {
    fn id(&self) -> &'static str {
        "risk.new_dependency"
    }

    fn kind(&self) -> FlagKind {
        FlagKind::NewDependency
    }

    fn evaluate(&self, ctx: &RiskContext<'_>) -> Vec<RiskFlag> {
        let mut flags = Vec::new();
        for file in &ctx.diff.files {
            if !is_dependency_manifest(&file.path, ctx.config) {
                continue;
            }
            for hunk in &file.hunks {
                let mut in_dep_section: Option<bool> = None;
                let mut saw_section = false;
                for line in &hunk.lines {
                    if let Some(section) = dependency_section(&line.text, &file.path) {
                        in_dep_section = Some(section);
                        saw_section = true;
                    }
                    if line.kind != LineKind::Added {
                        continue;
                    }
                    // When a hunk has no section header (e.g. `-U0` diffs), fall
                    // back to syntax-based dependency detection.
                    let in_dep = in_dep_section.unwrap_or(!saw_section);
                    if in_dep && looks_like_dependency_entry(&file.path, &line.text) {
                        let anchor = Anchor::new(file.path.clone(), None, line.new_line);
                        flags.push(make_flag(
                            self.id(),
                            self.kind(),
                            Severity::Warning,
                            format!("New or changed dependency in {}", file.path),
                            Some("a package manifest gained a dependency entry".to_owned()),
                            vec![anchor],
                            flags.len(),
                        ));
                    }
                }
            }
        }
        flags
    }
}

/// Any change to a dependency lockfile.
#[derive(Clone, Copy, Debug)]
pub struct LockfileChurnRule;

impl RiskRule for LockfileChurnRule {
    fn id(&self) -> &'static str {
        "risk.lockfile_churn"
    }

    fn kind(&self) -> FlagKind {
        FlagKind::LockfileChurn
    }

    fn evaluate(&self, ctx: &RiskContext<'_>) -> Vec<RiskFlag> {
        let mut flags = Vec::new();
        for file in &ctx.diff.files {
            if !is_lockfile(&file.path, ctx.config) {
                continue;
            }
            let (added, deleted) = file_change_counts(file);
            flags.push(make_flag(
                self.id(),
                self.kind(),
                Severity::Info,
                format!("Lockfile changed: {}", file.path),
                Some(format!("{added} additions, {deleted} deletions")),
                vec![file_anchor(file)],
                flags.len(),
            ));
        }
        flags
    }
}

const TOKEN_CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=_-";
const ASSIGNMENT_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "api-key",
    "secret",
    "token",
    "password",
    "passwd",
    "credential",
    "authorization",
    "private_key",
    "access_key",
];
const PLACEHOLDERS: &[&str] = &[
    "example",
    "placeholder",
    "changeme",
    "dummy",
    "fake",
    "xxxx",
    "your_",
    "sample",
    "redacted",
    "000000",
    "111111",
];

fn is_token_byte(byte: u8) -> bool {
    TOKEN_CHARS.contains(&byte)
}

fn is_placeholder(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    PLACEHOLDERS.iter().any(|needle| lower.contains(needle))
}

fn shannon_entropy(token: &str) -> f64 {
    let mut counts = [0_u32; 128];
    let mut total = 0_u32;
    for byte in token.bytes() {
        if byte < 128 {
            counts[byte as usize] += 1;
            total += 1;
        }
    }
    if total == 0 {
        return 0.0;
    }
    -counts
        .iter()
        .filter(|&&count| count > 0)
        .map(|&count| {
            let p = f64::from(count) / f64::from(total);
            p * p.log2()
        })
        .sum::<f64>()
}

fn is_all_same_or_digits(token: &str) -> bool {
    let mut bytes = token.bytes();
    let Some(first) = bytes.next() else {
        return true;
    };
    if token.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    token.bytes().all(|b| b == first)
}

fn long_alnum_after(text: &str, marker: &str, min_len: usize) -> bool {
    text.match_indices(marker).any(|(pos, _)| {
        let rest = &text[pos + marker.len()..];
        let len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric())
            .count();
        len >= min_len
    })
}

fn aws_access_key(text: &str) -> bool {
    ["AKIA", "ASIA"]
        .iter()
        .any(|marker| long_alnum_after(text, marker, 16))
}

fn github_token(text: &str) -> bool {
    if ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"]
        .iter()
        .any(|marker| long_alnum_after(text, marker, 36))
    {
        return true;
    }
    text.match_indices("github_pat_").any(|(pos, _)| {
        let rest = &text[pos + "github_pat_".len()..];
        rest.bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count()
            >= 30
    })
}

fn private_key_header(text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    upper.contains("-----BEGIN") && upper.contains("PRIVATE KEY-----")
}

fn assignment_secret(text: &str, min_len: usize) -> bool {
    let lower = text.to_ascii_lowercase();
    for separator in ['=', ':'] {
        for (pos, _) in lower.match_indices(separator) {
            let key = &lower[..pos];
            if !ASSIGNMENT_KEYS.iter().any(|k| key.contains(k)) {
                continue;
            }
            let rest = text[pos + 1..].trim_start();
            let rest = rest.trim_start_matches(['"', '\'']);
            let len = rest.bytes().take_while(|&b| is_token_byte(b)).count();
            if len >= min_len {
                let token = &rest[..len];
                if !is_placeholder(token) && !is_all_same_or_digits(token) {
                    return true;
                }
            }
        }
    }
    false
}

fn high_entropy_token(text: &str, config: &RiskConfig) -> bool {
    let min_len = config.secret.min_token_len.max(8);
    let bytes = text.as_bytes();
    let mut start = None;
    for (index, byte) in bytes
        .iter()
        .copied()
        .enumerate()
        .chain(std::iter::once((bytes.len(), 0_u8)))
    {
        if index < bytes.len() && is_token_byte(byte) {
            if start.is_none() {
                start = Some(index);
            }
        } else if let Some(begin) = start.take() {
            let token = &text[begin..index];
            if token.len() >= min_len
                && !is_all_same_or_digits(token)
                && !is_placeholder(token)
                && shannon_entropy(token) >= config.secret.min_entropy
            {
                return true;
            }
        }
    }
    false
}

/// Possible credential patterns and high-entropy tokens on added lines.
///
/// Flag messages, details and ids intentionally contain no diff text or token
/// candidates, so secret material is never echoed into UI state or logs.
#[derive(Clone, Copy, Debug)]
pub struct PossibleSecretRule;

impl RiskRule for PossibleSecretRule {
    fn id(&self) -> &'static str {
        "risk.possible_secret"
    }

    fn kind(&self) -> FlagKind {
        FlagKind::PossibleSecret
    }

    fn evaluate(&self, ctx: &RiskContext<'_>) -> Vec<RiskFlag> {
        let mut flags = Vec::new();
        for file in &ctx.diff.files {
            if is_lockfile(&file.path, ctx.config)
                || matches_any(&file.path, &ctx.config.secret.excluded_paths)
            {
                continue;
            }
            let mut count = 0;
            for hunk in &file.hunks {
                for line in &hunk.lines {
                    if count >= ctx.config.secret.max_flags_per_file {
                        break;
                    }
                    if line.kind != LineKind::Added {
                        continue;
                    }
                    let category = SecretCategory::detect(&line.text, ctx.config);
                    if let Some(category) = category {
                        count += 1;
                        let anchor = Anchor::new(file.path.clone(), None, line.new_line);
                        flags.push(make_flag(
                            self.id(),
                            self.kind(),
                            Severity::High,
                            format!("Possible secret added in {}", file.path),
                            Some(format!(
                                "matched {} pattern; content redacted",
                                category.as_str()
                            )),
                            vec![anchor],
                            flags.len(),
                        ));
                    }
                }
                if count >= ctx.config.secret.max_flags_per_file {
                    break;
                }
            }
        }
        flags
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SecretCategory {
    AwsKey,
    GithubToken,
    PrivateKey,
    Assignment,
    HighEntropy,
}

impl SecretCategory {
    fn detect(line: &str, config: &RiskConfig) -> Option<Self> {
        if private_key_header(line) {
            return Some(Self::PrivateKey);
        }
        if aws_access_key(line) {
            return Some(Self::AwsKey);
        }
        if github_token(line) {
            return Some(Self::GithubToken);
        }
        let min_len = config.secret.min_token_len.min(16);
        if assignment_secret(line, min_len) {
            return Some(Self::Assignment);
        }
        if high_entropy_token(line, config) {
            return Some(Self::HighEntropy);
        }
        None
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::AwsKey => "cloud_access_key",
            Self::GithubToken => "forge_token",
            Self::PrivateKey => "private_key",
            Self::Assignment => "credential_assignment",
            Self::HighEntropy => "high_entropy",
        }
    }
}

fn is_ci_path(path: &str, patterns: &[String]) -> bool {
    matches_any(path, patterns)
}

/// Changes to CI configuration files.
#[derive(Clone, Copy, Debug)]
pub struct CiConfigRule;

impl RiskRule for CiConfigRule {
    fn id(&self) -> &'static str {
        "risk.ci_config"
    }

    fn kind(&self) -> FlagKind {
        FlagKind::CiConfigChange
    }

    fn evaluate(&self, ctx: &RiskContext<'_>) -> Vec<RiskFlag> {
        let mut flags = Vec::new();
        for file in &ctx.diff.files {
            let changed = is_ci_path(&file.path, &ctx.config.ci_paths)
                || file
                    .rename
                    .as_ref()
                    .is_some_and(|r| is_ci_path(&r.from, &ctx.config.ci_paths));
            if !changed {
                continue;
            }
            let (added, deleted) = file_change_counts(file);
            flags.push(make_flag(
                self.id(),
                self.kind(),
                Severity::Warning,
                format!("CI configuration changed in {}", file.path),
                Some(format!("{added} additions, {deleted} deletions")),
                vec![file_anchor(file)],
                flags.len(),
            ));
        }
        flags
    }
}

/// Non-fast-forward updates to refs that are already published.
#[derive(Clone, Copy, Debug)]
pub struct PublishedHistoryRule;

impl RiskRule for PublishedHistoryRule {
    fn id(&self) -> &'static str {
        "risk.published_history"
    }

    fn kind(&self) -> FlagKind {
        FlagKind::PublishedHistoryRewritten
    }

    fn evaluate(&self, ctx: &RiskContext<'_>) -> Vec<RiskFlag> {
        let mut flags = Vec::new();
        let fallback_anchor = first_anchor(ctx.diff);
        let published_values: Vec<&str> = ctx
            .state
            .published_refs
            .values()
            .map(String::as_str)
            .collect();

        for update in &ctx.state.ref_updates {
            if !update.non_fast_forward {
                continue;
            }
            let old_is_published = ctx.state.published_refs.contains_key(&update.ref_name)
                || update
                    .old_oid
                    .as_deref()
                    .is_some_and(|oid| published_values.contains(&oid));
            if !old_is_published {
                continue;
            }
            let path = update
                .ref_name
                .strip_prefix("refs/")
                .unwrap_or(&update.ref_name);
            let anchor = fallback_anchor
                .clone()
                .unwrap_or_else(|| Anchor::file(format!(".git/refs/{path}")));
            flags.push(make_flag(
                self.id(),
                self.kind(),
                Severity::High,
                format!(
                    "Published history would be rewritten by a forced update to {}",
                    update.ref_name
                ),
                Some("non-fast-forward ref update; published commits may be replaced".to_owned()),
                vec![anchor],
                flags.len(),
            ));
        }

        for operation in &ctx.state.rewrite_operations {
            for ref_name in ctx.state.published_refs.keys() {
                if operation.contains(ref_name) {
                    let path = ref_name.strip_prefix("refs/").unwrap_or(ref_name);
                    let anchor = fallback_anchor
                        .clone()
                        .unwrap_or_else(|| Anchor::file(format!(".git/refs/{path}")));
                    flags.push(make_flag(
                        self.id(),
                        self.kind(),
                        Severity::Warning,
                        format!("History-rewriting operation targeted published ref {ref_name}"),
                        Some("operation log indicates rewriting of a published ref".to_owned()),
                        vec![anchor],
                        flags.len(),
                    ));
                }
            }
        }
        flags
    }
}

/// Diffs exceeding configured file/line thresholds.
#[derive(Clone, Copy, Debug)]
pub struct LargeDiffRule;

impl RiskRule for LargeDiffRule {
    fn id(&self) -> &'static str {
        "risk.large_diff"
    }

    fn kind(&self) -> FlagKind {
        FlagKind::LargeDiff
    }

    fn evaluate(&self, ctx: &RiskContext<'_>) -> Vec<RiskFlag> {
        let mut flags = Vec::new();
        let thresholds = ctx.config.thresholds;
        let stats = ctx.diff.stats();
        let lines = stats.additions.saturating_add(stats.deletions);
        let fallback = first_anchor(ctx.diff);

        if thresholds.max_files > 0 && stats.files_changed > thresholds.max_files as u64 {
            flags.push(make_flag(
                self.id(),
                self.kind(),
                Severity::Warning,
                format!(
                    "Unusually large diff: {} files changed (limit {})",
                    stats.files_changed, thresholds.max_files
                ),
                None,
                fallback.clone().into_iter().collect(),
                flags.len(),
            ));
        }
        if thresholds.max_lines_changed > 0 && lines > thresholds.max_lines_changed {
            flags.push(make_flag(
                self.id(),
                self.kind(),
                Severity::Warning,
                format!(
                    "Unusually large diff: {} lines changed (limit {})",
                    lines, thresholds.max_lines_changed
                ),
                None,
                fallback.clone().into_iter().collect(),
                flags.len(),
            ));
        }
        if thresholds.max_single_file_lines > 0 {
            for file in &ctx.diff.files {
                let (added, deleted) = file_change_counts(file);
                let total = added.saturating_add(deleted);
                if total > thresholds.max_single_file_lines {
                    flags.push(make_flag(
                        self.id(),
                        self.kind(),
                        Severity::Warning,
                        format!(
                            "Unusually large file diff in {}: {} lines changed (limit {})",
                            file.path, total, thresholds.max_single_file_lines
                        ),
                        None,
                        vec![file_anchor(file)],
                        flags.len(),
                    ));
                }
            }
        }
        flags
    }
}

fn mode_change_severity(file: &FileDiff) -> Severity {
    let old = file.old_mode;
    let new = file.new_mode;
    let sensitive = matches!(
        (old, new),
        (Some(FileMode::Regular), Some(FileMode::Executable))
            | (Some(FileMode::Executable), Some(FileMode::Regular))
            | (_, Some(FileMode::Symlink))
            | (Some(FileMode::Symlink), _)
    ) || file.status == FileStatus::TypeChange;
    if sensitive {
        Severity::High
    } else {
        Severity::Warning
    }
}

/// File mode, executable bit or file type changes.
#[derive(Clone, Copy, Debug)]
pub struct PermissionChangeRule;

impl RiskRule for PermissionChangeRule {
    fn id(&self) -> &'static str {
        "risk.permission_change"
    }

    fn kind(&self) -> FlagKind {
        FlagKind::PermissionChange
    }

    fn evaluate(&self, ctx: &RiskContext<'_>) -> Vec<RiskFlag> {
        let mut flags = Vec::new();
        for file in &ctx.diff.files {
            let mode_changed = file.old_mode != file.new_mode
                || file.status == FileStatus::TypeChange
                || (file.mode_change_only && file.old_mode.is_none() && file.new_mode.is_none());
            if !mode_changed {
                continue;
            }
            let detail = match (file.old_mode, file.new_mode) {
                (Some(old), Some(new)) => Some(format!("mode: {old:?} -> {new:?}")),
                (None, Some(new)) => Some(format!("mode set to {new:?}")),
                (Some(old), None) => Some(format!("mode {old:?} removed")),
                (None, None) => Some("file type or permission metadata changed".to_owned()),
            };
            flags.push(make_flag(
                self.id(),
                self.kind(),
                mode_change_severity(file),
                format!("Permission or file type change in {}", file.path),
                detail,
                vec![file_anchor(file)],
                flags.len(),
            ));
        }
        flags
    }
}
