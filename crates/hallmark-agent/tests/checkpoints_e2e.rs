//! E2E tests for isolated agent worktrees, per-step checkpoints, one-click rollback,
//! Hallmark-run verification and two-agent comparison against real Git repositories (#69).

#![forbid(unsafe_code)]

use std::path::Path;

use hallmark_agent::checkpoints::{AgentComparison, AgentWorktree};
use hallmark_review::verify::{VerificationStatus, VerifyCommand, VerifyConfig};
use hallmark_test::git::GitFixture;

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
fn isolated_worktree_checkpoints_rollback_and_cleanup_e2e() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("checkpoint-e2e").expect("repo");
    repo.write_text("README.md", "main tree\n").expect("write");
    repo.commit_all("initial").expect("commit");
    let main_status = repo.status().expect("status");
    let mut agent = AgentWorktree::create(repo.path(), "task-9", "agent-one", None)
        .expect("create isolated worktree");
    assert_eq!(agent.branch(), "hallmark/agent/task-9/agent-one");
    assert_ne!(agent.root(), repo.path());

    write_in(agent.root(), "src/lib.rs", "step 1\n");
    let cp1 = agent.checkpoint("step 1").expect("checkpoint 1");
    write_in(agent.root(), "src/lib.rs", "step 2\n");
    let cp2 = agent.checkpoint("step 2").expect("checkpoint 2");
    assert_eq!(read_in(agent.root(), "src/lib.rs"), "step 2\n");
    assert_eq!(agent.changed_paths().unwrap(), vec!["src/lib.rs"]);

    // Hallmark runs the verify command itself; the real failing exit code is recorded.
    let failed = agent
        .verify(&verify_config("git", &["not-a-git-command"]))
        .expect("verify");
    assert_eq!(failed.status, VerificationStatus::Failed);
    assert_eq!(failed.results[0].exit_code, Some(1));
    assert_eq!(
        agent
            .checkpoints()
            .last()
            .unwrap()
            .verification
            .as_ref()
            .unwrap()
            .exit_code,
        Some(1)
    );

    // One-click rollback restores cp1 in the isolated worktree only.
    agent.rollback_to(&cp1.id).expect("rollback to cp1");
    assert_eq!(read_in(agent.root(), "src/lib.rs"), "step 1\n");
    assert_eq!(agent.active_checkpoint(), 1);
    assert!(!read_in(agent.root(), "src/lib.rs").contains("step 2"));

    // Rolling back to the base checkpoint removes the agent's file.
    agent.rollback_to("cp-0").expect("rollback to base");
    assert!(!agent.root().join("src/lib.rs").exists());

    // Roll forward again to cp2, then clean up on request.
    agent.rollback_to(&cp2.commit).expect("roll forward");
    assert_eq!(read_in(agent.root(), "src/lib.rs"), "step 2\n");
    assert_eq!(read_in(repo.path(), "README.md"), "main tree\n");
    assert_eq!(repo.status().expect("main status"), main_status);

    agent.remove().expect("cleanup worktree");
    assert!(!agent.root().exists());
    assert!(
        repo.git(["branch", "--list", agent.branch()])
            .expect("branch list")
            .stdout_trimmed()
            .is_empty()
    );
    assert_eq!(
        repo.status().expect("main status after cleanup"),
        main_status
    );
}

#[test]
fn compare_two_agents_on_the_same_task_e2e() {
    let fixture = GitFixture::new().expect("fixture");
    let repo = fixture.init("compare-e2e").expect("repo");
    repo.write_text("README.md", "main tree\n").expect("write");
    repo.commit_all("initial").expect("commit");

    let mut left =
        AgentWorktree::create(repo.path(), "shared-task", "alpha", None).expect("alpha worktree");
    let mut right =
        AgentWorktree::create(repo.path(), "shared-task", "beta", None).expect("beta worktree");
    write_in(left.root(), "src/shared.rs", "alpha\n");
    write_in(left.root(), "src/alpha.rs", "only alpha\n");
    left.checkpoint("alpha step").expect("alpha checkpoint");
    write_in(right.root(), "src/shared.rs", "beta\n");
    write_in(right.root(), "src/beta.rs", "only beta\n");
    right.checkpoint("beta step").expect("beta checkpoint");

    left.verify(&verify_config("git", &["--version"]))
        .expect("alpha verify passed");
    right
        .verify(&verify_config("git", &["not-a-git-command"]))
        .expect("beta verify failed");

    let comparison = AgentComparison::build(&left, &right).expect("comparison");
    assert_eq!(comparison.shared_paths, vec!["src/shared.rs"]);
    assert_eq!(comparison.only_left, vec!["src/alpha.rs"]);
    assert_eq!(comparison.only_right, vec!["src/beta.rs"]);
    assert!(comparison.diff_between.contains("only alpha"));
    assert!(comparison.diff_between.contains("only beta"));
    assert!(comparison.summary().contains("verify passed"));
    assert!(comparison.summary().contains("exit 1"));
    assert_eq!(comparison.left_checkpoints, 2);
    assert_eq!(comparison.right_checkpoints, 2);

    left.remove().expect("alpha cleanup");
    right.remove().expect("beta cleanup");
}
