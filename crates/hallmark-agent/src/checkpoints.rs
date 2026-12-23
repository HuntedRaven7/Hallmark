//! Isolated agent worktrees, per-step checkpoints, one-click rollback and two-agent
//! comparison for issue #69.
//!
//! Each agent task gets its own branch (`hallmark/agent/<task>/<agent>`) and linked Git
//! worktree. A checkpoint is an immutable Git commit plus a tag under
//! `refs/tags/hallmark/checkpoint/<task>/<agent>/<step>`; metadata lives inside the main
//! repository's `.git/hallmark-agent/` directory so neither working tree is polluted.
//! Rolling back runs `git reset --hard` and `git clean -fd` **in the agent's worktree
//! only** — the main working tree is never modified. Hallmark re-runs the configured
//! verify command itself with [`hallmark_review::verify::VerifyRunner`] and attaches the
//! real exit code and output to the checkpoint; agent summaries are never trusted.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

use hallmark_review::annotations::FindingVerification;
use hallmark_review::verify::{
    Verification, VerifyConfig, VerifyRequest, VerifyRunner, VerifyTarget,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors from worktree, checkpoint and rollback operations.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum CheckpointError {
    #[error("invalid identifier {0:?}: use 1-64 ASCII letters, digits, '.' '_' or '-'")]
    InvalidId(String),
    #[error("path traversal or unsafe worktree path: {0}")]
    UnsafePath(String),
    #[error("worktree or branch for task {0} already exists")]
    AlreadyExists(String),
    #[error("checkpoint {0} not found")]
    UnknownCheckpoint(String),
    #[error("agent worktree session for {0} was not found")]
    UnknownSession(String),
    #[error("git command failed: {args} (exit {status:?}): {stderr}")]
    Git {
        args: String,
        status: Option<i32>,
        stderr: String,
    },
    #[error("I/O error: {0}")]
    Io(String),
    #[error("checkpoint metadata error: {0}")]
    Metadata(String),
}

pub type Result<T> = std::result::Result<T, CheckpointError>;

/// One immutable checkpoint after an agent step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    pub id: String,
    pub task_id: String,
    pub agent: String,
    pub step: usize,
    pub label: String,
    /// Full Git commit OID of the worktree state at this checkpoint.
    pub commit: String,
    /// Immutable tag ref pointing at `commit`.
    pub ref_name: String,
    /// Unix seconds.
    pub created_at: i64,
    /// Real verification executed by Hallmark, if requested.
    #[serde(default)]
    pub verification: Option<FindingVerification>,
}

impl Checkpoint {
    /// Short reference to roll back to (the full commit OID).
    #[must_use]
    pub fn target(&self) -> &str {
        &self.commit
    }
}

/// Persistent metadata for one isolated agent worktree session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointLedger {
    pub task_id: String,
    pub agent: String,
    pub branch: String,
    /// Absolute path of the isolated worktree.
    pub root: PathBuf,
    /// Absolute path of the main repository.
    pub main_root: PathBuf,
    /// Absolute path of the main repository's git dir.
    pub git_dir: PathBuf,
    pub base_commit: String,
    pub checkpoints: Vec<Checkpoint>,
    /// Index into [`Self::checkpoints`] currently checked out in the worktree.
    pub active_checkpoint: usize,
}

impl CheckpointLedger {
    fn metadata_path(&self) -> PathBuf {
        self.git_dir
            .join("hallmark-agent")
            .join(format!("{}-{}.json", self.task_id, self.agent))
    }

    fn save(&self) -> Result<()> {
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| CheckpointError::Metadata(e.to_string()))?;
        let path = self.metadata_path();
        let parent = path
            .parent()
            .ok_or_else(|| CheckpointError::UnsafePath(path.display().to_string()))?;
        std::fs::create_dir_all(parent).map_err(|e| CheckpointError::Io(e.to_string()))?;
        std::fs::write(&path, text).map_err(|e| CheckpointError::Io(e.to_string()))
    }
}

/// An isolated agent worktree with checkpoints and one-click rollback.
#[derive(Clone, Debug)]
pub struct AgentWorktree {
    pub ledger: CheckpointLedger,
}

impl AgentWorktree {
    /// Create a new isolated worktree and branch for `(task_id, agent)` from `base_ref`
    /// (default `HEAD`), and record an initial checkpoint at the base commit.
    pub fn create(
        main_root: &Path,
        task_id: &str,
        agent: &str,
        base_ref: Option<&str>,
    ) -> Result<Self> {
        let task = safe_segment(task_id)?;
        let who = safe_segment(agent)?;
        let main_root = canonicalize(main_root)?;
        let git_dir =
            PathBuf::from(git(&main_root, ["rev-parse", "--absolute-git-dir"])?.stdout_trimmed());
        let base_commit = git(
            &main_root,
            [
                "rev-parse",
                "--verify",
                &format!("{}^{{commit}}", base_ref.unwrap_or("HEAD")),
            ],
        )?
        .stdout_trimmed();

        let branch = format!("hallmark/agent/{task}/{who}");
        let existing = git(&main_root, ["branch", "--list", &branch])?.stdout_trimmed();
        if !existing.is_empty() {
            return Err(CheckpointError::AlreadyExists(format!("{task}/{who}")));
        }
        let base_name = main_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("repo");
        let parent = main_root
            .parent()
            .ok_or_else(|| CheckpointError::UnsafePath(main_root.display().to_string()))?;
        let root = parent.join(format!("{base_name}-agent-{task}-{who}"));
        if root.exists() {
            return Err(CheckpointError::AlreadyExists(format!("{task}/{who}")));
        }
        let root_arg = root.to_string_lossy().into_owned();
        git(
            &main_root,
            ["worktree", "add", "-b", &branch, &root_arg, &base_commit],
        )?;

        let ledger = CheckpointLedger {
            task_id: task,
            agent: who,
            branch,
            root,
            main_root,
            git_dir,
            base_commit,
            checkpoints: Vec::new(),
            active_checkpoint: 0,
        };
        ledger.save()?;
        let mut worktree = Self { ledger };
        worktree.checkpoint("start")?;
        Ok(worktree)
    }

    /// Resume a previously created session from the main repository's git metadata.
    pub fn load(main_root: &Path, task_id: &str, agent: &str) -> Result<Self> {
        let task = safe_segment(task_id)?;
        let who = safe_segment(agent)?;
        let main_root = canonicalize(main_root)?;
        let git_dir =
            PathBuf::from(git(&main_root, ["rev-parse", "--absolute-git-dir"])?.stdout_trimmed());
        let path = git_dir
            .join("hallmark-agent")
            .join(format!("{task}-{who}.json"));
        let text = std::fs::read_to_string(&path)
            .map_err(|_| CheckpointError::UnknownSession(format!("{task}/{who}")))?;
        let ledger: CheckpointLedger =
            serde_json::from_str(&text).map_err(|e| CheckpointError::Metadata(e.to_string()))?;
        if !ledger.root.is_dir() {
            return Err(CheckpointError::UnknownSession(format!("{task}/{who}")));
        }
        Ok(Self { ledger })
    }

    /// Current branch name of the isolated worktree.
    #[must_use]
    pub fn branch(&self) -> &str {
        &self.ledger.branch
    }

    /// Path of the isolated worktree root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.ledger.root
    }

    /// All recorded checkpoints in step order.
    #[must_use]
    pub fn checkpoints(&self) -> &[Checkpoint] {
        &self.ledger.checkpoints
    }

    /// Currently checked-out checkpoint index.
    #[must_use]
    pub fn active_checkpoint(&self) -> usize {
        self.ledger.active_checkpoint
    }

    /// Snapshot the worktree state (staged + unstaged) as a new immutable checkpoint.
    pub fn checkpoint(&mut self, label: impl Into<String>) -> Result<Checkpoint> {
        let label = label.into();
        if label.trim().is_empty() {
            return Err(CheckpointError::InvalidId(label));
        }
        git(&self.ledger.root, ["add", "-A"])?;
        let step = self.ledger.checkpoints.len();
        let message = format!("hallmark checkpoint {}: {}", step, label.replace('\n', " "));
        git(
            &self.ledger.root,
            ["commit", "--allow-empty", "-m", &message],
        )?;
        let commit = git(&self.ledger.root, ["rev-parse", "HEAD"])?.stdout_trimmed();
        let ref_name = format!(
            "refs/tags/hallmark/checkpoint/{}/{}/{}",
            self.ledger.task_id, self.ledger.agent, step
        );
        let short_tag = ref_name.trim_start_matches("refs/tags/");
        git(&self.ledger.root, ["tag", short_tag, &commit])?;
        let checkpoint = Checkpoint {
            id: format!("cp-{step}"),
            task_id: self.ledger.task_id.clone(),
            agent: self.ledger.agent.clone(),
            step,
            label,
            commit,
            ref_name,
            created_at: now_secs(),
            verification: None,
        };
        self.ledger.checkpoints.push(checkpoint.clone());
        self.ledger.active_checkpoint = self.ledger.checkpoints.len() - 1;
        self.ledger.save()?;
        Ok(checkpoint)
    }

    /// One-click rollback to any checkpoint (`"cp-N"`, step index as string, or commit OID).
    ///
    /// Only the isolated agent worktree is reset; the main working tree is untouched.
    pub fn rollback_to(&mut self, checkpoint_ref: &str) -> Result<&Checkpoint> {
        let index = self
            .ledger
            .checkpoints
            .iter()
            .position(|cp| {
                cp.id == checkpoint_ref
                    || cp.step.to_string() == checkpoint_ref
                    || cp.commit == checkpoint_ref
                    || cp.ref_name == checkpoint_ref
            })
            .ok_or_else(|| CheckpointError::UnknownCheckpoint(checkpoint_ref.to_owned()))?;
        let commit = self.ledger.checkpoints[index].commit.clone();
        git(&self.ledger.root, ["reset", "--hard", &commit])?;
        git(&self.ledger.root, ["clean", "-fd"])?;
        self.ledger.active_checkpoint = index;
        self.ledger.save()?;
        Ok(&self.ledger.checkpoints[index])
    }

    /// Independently run the repository's configured verification inside the agent worktree,
    /// attaching the real exit code and output to the current checkpoint.
    pub fn verify(&mut self, config: &VerifyConfig) -> Result<Verification> {
        let head = git(&self.ledger.root, ["rev-parse", "HEAD"])?.stdout_trimmed();
        let request = VerifyRequest::new(
            &self.ledger.root,
            config.clone(),
            VerifyTarget::from_commit(head),
        );
        let verification = VerifyRunner::new()
            .run(request)
            .map_err(|e| CheckpointError::Metadata(e.to_string()))?;
        let summary = FindingVerification::from_verification(&verification);
        if let Some(checkpoint) = self
            .ledger
            .checkpoints
            .get_mut(self.ledger.active_checkpoint)
        {
            checkpoint.verification = Some(summary);
        }
        self.ledger.save()?;
        Ok(verification)
    }

    /// Paths changed from the base commit to the current worktree HEAD.
    pub fn changed_paths(&self) -> Result<Vec<String>> {
        let range = format!("{}..HEAD", self.ledger.base_commit);
        let out = git(&self.ledger.root, ["diff", "--name-only", &range])?;
        Ok(out
            .stdout_trimmed()
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Combined diff from the base commit to the current worktree HEAD.
    pub fn diff_from_base(&self) -> Result<String> {
        let range = format!("{}..HEAD", self.ledger.base_commit);
        Ok(git(&self.ledger.root, ["diff", &range])?.stdout_utf8())
    }

    /// Remove the linked worktree, its branch, checkpoint tags and metadata.
    /// Does not modify the main working tree.
    pub fn remove(&mut self) -> Result<()> {
        let root_arg = self.ledger.root.to_string_lossy().into_owned();
        let result = git(
            &self.ledger.main_root,
            ["worktree", "remove", "--force", &root_arg],
        );
        let branch_result = git(
            &self.ledger.main_root,
            ["branch", "-D", &self.ledger.branch],
        );
        for checkpoint in &self.ledger.checkpoints {
            let tag = checkpoint.ref_name.trim_start_matches("refs/tags/");
            let _ = git(&self.ledger.main_root, ["tag", "-d", tag]);
        }
        let metadata = PathBuf::from(&self.ledger.git_dir)
            .join("hallmark-agent")
            .join(format!(
                "{}-{}.json",
                self.ledger.task_id, self.ledger.agent
            ));
        let _ = std::fs::remove_file(metadata);
        result?;
        branch_result?;
        self.ledger.checkpoints.clear();
        Ok(())
    }
}

/// Side-by-side comparison of two agents working on the same task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentComparison {
    pub task_id: String,
    pub left_agent: String,
    pub right_agent: String,
    pub left_paths: Vec<String>,
    pub right_paths: Vec<String>,
    pub shared_paths: Vec<String>,
    pub only_left: Vec<String>,
    pub only_right: Vec<String>,
    pub left_checkpoints: usize,
    pub right_checkpoints: usize,
    pub left_verification: Option<FindingVerification>,
    pub right_verification: Option<FindingVerification>,
    pub diff_between: String,
}

impl AgentComparison {
    /// Compare two agents' isolated worktrees on the same task.
    pub fn build(left: &AgentWorktree, right: &AgentWorktree) -> Result<Self> {
        let left_paths: BTreeSet<String> = left.changed_paths()?.into_iter().collect();
        let right_paths: BTreeSet<String> = right.changed_paths()?.into_iter().collect();
        let left_head = git(&left.ledger.root, ["rev-parse", "HEAD"])?.stdout_trimmed();
        let right_head = git(&right.ledger.root, ["rev-parse", "HEAD"])?.stdout_trimmed();
        let diff_between =
            git(&left.ledger.main_root, ["diff", &left_head, &right_head])?.stdout_utf8();
        Ok(Self {
            task_id: left.ledger.task_id.clone(),
            left_agent: left.ledger.agent.clone(),
            right_agent: right.ledger.agent.clone(),
            shared_paths: left_paths.intersection(&right_paths).cloned().collect(),
            only_left: left_paths.difference(&right_paths).cloned().collect(),
            only_right: right_paths.difference(&left_paths).cloned().collect(),
            left_paths: left_paths.into_iter().collect(),
            right_paths: right_paths.into_iter().collect(),
            left_checkpoints: left.checkpoints().len(),
            right_checkpoints: right.checkpoints().len(),
            left_verification: left
                .checkpoints()
                .get(left.active_checkpoint())
                .and_then(|cp| cp.verification.clone()),
            right_verification: right
                .checkpoints()
                .get(right.active_checkpoint())
                .and_then(|cp| cp.verification.clone()),
            diff_between,
        })
    }

    /// Compact summary suitable for rendering in the review UI.
    #[must_use]
    pub fn summary(&self) -> String {
        let left_verify = self.left_verification.as_ref().map_or_else(
            || "not verified".to_owned(),
            FindingVerification::status_label,
        );
        let right_verify = self.right_verification.as_ref().map_or_else(
            || "not verified".to_owned(),
            FindingVerification::status_label,
        );
        format!(
            "{} vs {}: {} shared, {} only {}, {} only {} · {} vs {} · {} vs {} checkpoints",
            self.left_agent,
            self.right_agent,
            self.shared_paths.len(),
            self.only_left.len(),
            self.left_agent,
            self.only_right.len(),
            self.right_agent,
            left_verify,
            right_verify,
            self.left_checkpoints,
            self.right_checkpoints
        )
    }
}

/// Validate a task/agent identifier before using it in a branch, tag or path.
#[must_use]
pub fn is_safe_segment(input: &str) -> bool {
    safe_segment(input).is_ok()
}

fn safe_segment(input: &str) -> Result<String> {
    if input.is_empty() || input.len() > 64 {
        return Err(CheckpointError::InvalidId(input.to_owned()));
    }
    let first = input.chars().next().unwrap_or('\0');
    if !first.is_ascii_alphanumeric()
        || !input
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        || input == "."
        || input == ".."
        || input.contains("..")
    {
        return Err(CheckpointError::InvalidId(input.to_owned()));
    }
    Ok(input.to_owned())
}

fn canonicalize(path: &Path) -> Result<PathBuf> {
    let canonical = std::fs::canonicalize(path).map_err(|e| CheckpointError::Io(e.to_string()))?;
    // `git` does not understand Rust's Windows `\\?\` verbatim prefix.
    #[cfg(windows)]
    if let Some(stripped) = canonical.to_string_lossy().strip_prefix(r"\\?\") {
        return Ok(PathBuf::from(stripped));
    }
    Ok(canonical)
}

/// Captured output of one `git` invocation using an explicit argument vector.
#[derive(Clone, Debug, Default)]
struct Output {
    status: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Output {
    fn stdout_trimmed(&self) -> String {
        self.stdout.trim().to_owned()
    }

    fn stdout_utf8(&self) -> String {
        self.stdout.clone()
    }

    fn check(self, args: &[&str]) -> Result<Self> {
        if self.status == Some(0) {
            return Ok(self);
        }
        Err(CheckpointError::Git {
            args: args.join(" "),
            status: self.status,
            stderr: self.stderr.clone(),
        })
    }
}

fn git<I, S>(cwd: &Path, args: I) -> Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "GIT_CONFIG_GLOBAL",
            std::env::temp_dir().join("hallmark-agent-empty-gitconfig"),
        )
        .arg("-c")
        .arg("user.name=Hallmark Agent")
        .arg("-c")
        .arg("user.email=agent@hallmark.invalid")
        .arg("-c")
        .arg("core.autocrlf=false")
        .arg("-c")
        .arg("core.safecrlf=false")
        .arg("-c")
        .arg("commit.gpgsign=false")
        .arg("-c")
        .arg("tag.gpgSign=false")
        .arg("-c")
        .arg("advice.detachedHead=false")
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let output = command
        .output()
        .map_err(|e| CheckpointError::Io(e.to_string()))?;
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    Output {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
    .check(&refs)
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

impl fmt::Display for AgentWorktree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}) · {} checkpoint(s)",
            self.ledger.branch,
            self.ledger.root.display(),
            self.ledger.checkpoints.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_review::verify::VerifyCommand;
    use proptest::prelude::*;

    struct TestRepo {
        dir: tempfile::TempDir,
    }

    impl TestRepo {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            git(root, ["init", "-q", "-b", "main"]).unwrap();
            git(root, ["config", "--local", "user.name", "Hallmark Test"]).unwrap();
            git(
                root,
                ["config", "--local", "user.email", "test@hallmark.invalid"],
            )
            .unwrap();
            std::fs::write(root.join("README.md"), "base\n").unwrap();
            git(root, ["add", "-A"]).unwrap();
            git(root, ["commit", "-q", "-m", "initial"]).unwrap();
            Self { dir }
        }

        fn root(&self) -> &Path {
            self.dir.path()
        }

        fn read(&self, rel: &str) -> String {
            std::fs::read_to_string(self.root().join(rel)).unwrap()
        }

        fn status_porcelain(&self) -> String {
            git(self.root(), ["status", "--porcelain"]).unwrap().stdout
        }
    }

    fn write_in(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn read_in(root: &Path, rel: &str) -> String {
        std::fs::read_to_string(root.join(rel))
            .unwrap()
            .replace("\r\n", "\n")
    }

    fn verify_config(program: &str, args: &[&str]) -> VerifyConfig {
        VerifyConfig::for_command(VerifyCommand::new("check", program, args.to_vec()))
    }

    #[test]
    fn safe_segments_reject_ref_and_path_injection() {
        assert!(is_safe_segment("task-1"));
        assert!(is_safe_segment("agent_a.b"));
        for bad in [
            "",
            "..",
            "../escape",
            "a/b",
            "-flag",
            "a b",
            "a\0b",
            &"x".repeat(65),
        ] {
            assert!(!is_safe_segment(bad), "accepted {bad:?}");
        }
    }

    #[test]
    fn checkpoints_rollback_in_isolated_worktree_without_touching_main_tree() {
        let repo = TestRepo::new();
        let main_before = repo.read("README.md");
        let main_status_before = repo.status_porcelain();
        let mut agent = AgentWorktree::create(repo.root(), "task-1", "codex", None).unwrap();
        assert_eq!(agent.branch(), "hallmark/agent/task-1/codex");
        assert_eq!(agent.checkpoints().len(), 1);
        assert_eq!(agent.active_checkpoint(), 0);

        write_in(agent.root(), "src/lib.rs", "step one\n");
        let cp1 = agent.checkpoint("first step").unwrap();
        assert_eq!(cp1.step, 1);
        write_in(agent.root(), "src/lib.rs", "step two\n");
        let cp2 = agent.checkpoint("second step").unwrap();
        assert_eq!(cp2.step, 2);
        assert_eq!(read_in(agent.root(), "src/lib.rs"), "step two\n");

        agent.rollback_to(&cp1.id).unwrap();
        assert_eq!(agent.active_checkpoint(), 1);
        assert_eq!(read_in(agent.root(), "src/lib.rs"), "step one\n");
        assert!(agent.root().join(".git").is_file() || agent.root().join(".git").is_dir());

        // Rollback to the initial base checkpoint, then forward again to cp2.
        agent.rollback_to("cp-0").unwrap();
        assert!(!agent.root().join("src/lib.rs").exists());
        agent.rollback_to(&cp2.commit).unwrap();
        assert_eq!(read_in(agent.root(), "src/lib.rs"), "step two\n");
        assert!(agent.rollback_to("cp-99").is_err());

        // Main working tree was never touched.
        assert_eq!(repo.read("README.md"), main_before);
        assert_eq!(repo.status_porcelain(), main_status_before);

        let resumed = AgentWorktree::load(repo.root(), "task-1", "codex").unwrap();
        assert_eq!(resumed.checkpoints().len(), 3);
        assert_eq!(resumed.active_checkpoint(), 2);
        assert!(AgentWorktree::create(repo.root(), "task-1", "codex", None).is_err());

        agent.remove().unwrap();
        assert!(!agent.ledger.root.exists());
        let branches = git(repo.root(), ["branch", "--list", agent.branch()])
            .unwrap()
            .stdout_trimmed();
        assert!(branches.is_empty());
        assert_eq!(repo.read("README.md"), main_before);
    }

    #[test]
    fn verify_runs_hallmark_own_command_and_records_real_exit_code() {
        let repo = TestRepo::new();
        let mut agent = AgentWorktree::create(repo.root(), "verify-task", "aider", None).unwrap();
        write_in(agent.root(), "src/lib.rs", "changed\n");
        agent.checkpoint("edit").unwrap();

        let config = verify_config("sh", &["-c", "exit 7"]);
        let failed = agent.verify(&config).unwrap();
        assert_eq!(
            failed.status,
            hallmark_review::verify::VerificationStatus::Failed
        );
        let attached = agent
            .checkpoints()
            .last()
            .unwrap()
            .verification
            .as_ref()
            .unwrap();
        assert_eq!(attached.exit_code, Some(7));
        assert!(attached.status_label().contains("exit 7"));
        assert!(!attached.output.is_empty());

        let config = verify_config("sh", &["-c", "echo hallmark-ok"]);
        let passed = agent.verify(&config).unwrap();
        assert_eq!(
            passed.status,
            hallmark_review::verify::VerificationStatus::Passed
        );
        assert_eq!(
            agent
                .checkpoints()
                .last()
                .unwrap()
                .verification
                .as_ref()
                .unwrap()
                .exit_code,
            Some(0)
        );
        agent.remove().unwrap();
    }

    #[test]
    fn compare_two_agents_on_the_same_task() {
        let repo = TestRepo::new();
        let mut left = AgentWorktree::create(repo.root(), "shared", "agent-a", None).unwrap();
        let mut right = AgentWorktree::create(repo.root(), "shared", "agent-b", None).unwrap();

        write_in(left.root(), "src/common.rs", "fn left() {}\n");
        write_in(left.root(), "src/left.rs", "left\n");
        left.checkpoint("left step").unwrap();
        write_in(right.root(), "src/common.rs", "fn right() {}\n");
        write_in(right.root(), "src/right.rs", "right\n");
        right.checkpoint("right step").unwrap();

        let cmp = AgentComparison::build(&left, &right).unwrap();
        assert_eq!(cmp.task_id, "shared");
        assert_eq!(cmp.shared_paths, vec!["src/common.rs"]);
        assert_eq!(cmp.only_left, vec!["src/left.rs"]);
        assert_eq!(cmp.only_right, vec!["src/right.rs"]);
        assert!(cmp.summary().contains("agent-a vs agent-b"));
        assert!(cmp.diff_between.contains("fn left"));
        assert!(cmp.diff_between.contains("fn right"));

        left.remove().unwrap();
        right.remove().unwrap();
    }

    proptest! {
        #[test]
        fn rollback_restores_exact_checkpoint_state_and_never_touches_main(
            contents in prop::collection::vec("[a-z0-9_]{1,12}", 1..6),
            target in 0usize..6,
        ) {
            let repo = TestRepo::new();
            let main_before = repo.read("README.md");
            let main_status_before = repo.status_porcelain();
            let mut agent = AgentWorktree::create(repo.root(), "pbt", "agent", None).unwrap();
            let mut snapshots = vec!["".to_owned()];
            for (step, content) in contents.iter().enumerate() {
                write_in(agent.root(), "src/file.txt", &format!("{content}\n"));
                agent.checkpoint(format!("step-{step}")).unwrap();
                snapshots.push(format!("{content}\n"));
            }
            let index = target.min(snapshots.len() - 1);
            agent.rollback_to(&format!("cp-{index}")).unwrap();
            let path = agent.ledger.root.join("src/file.txt");
            let actual = std::fs::read_to_string(&path).unwrap_or_default();
            prop_assert_eq!(actual, snapshots[index].clone());
            prop_assert_eq!(agent.active_checkpoint(), index);
            prop_assert_eq!(repo.read("README.md"), main_before);
            prop_assert_eq!(repo.status_porcelain(), main_status_before);
            agent.remove().unwrap();
        }
    }
}
