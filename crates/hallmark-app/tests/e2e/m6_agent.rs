//! M6 Agent review integration — MCP/annotations.
//!
//! The MCP server, authenticated loopback socket, agent permissions, checkpoints and findings UI
//! are still planned (`hallmark-agent` is a stub). This scenario verifies the annotation model
//! that agent findings will use (`LineAnchor`, `Annotation`, gutter markers) against the real
//! inline risk-flag annotations rendered by the headless Rune app, then prints a skip reason for
//! the planned MCP/agent UI.

use hallmark_app::diff_view::{Annotation, AnnotationKind, DiffSide, DiffViewerState, LineAnchor};
use hallmark_test::git::GitFixture;

use crate::common::{assert_snapshot, capture, has_command, repo_app, skip_planned, tree_text};

#[test]
fn m6_agent_mcp_annotations() {
    // Stable LineAnchor keys are what MCP findings and forge comments attach to.
    let anchor = LineAnchor {
        path: "src/lib.rs".to_owned(),
        side: DiffSide::New,
        old_line: None,
        new_line: Some(7),
        hunk_index: 0,
        line_index: 3,
    };
    assert_eq!(anchor.key(), "src/lib.rs:new:0:7");
    let mut viewer = DiffViewerState::default();
    viewer.annotate(Annotation {
        anchor: anchor.clone(),
        kind: AnnotationKind::Comment,
        label: "agent finding: check null path".to_owned(),
    });
    viewer.annotate(Annotation {
        anchor: anchor.clone(),
        kind: AnnotationKind::Flag,
        label: "risk flag: deleted test".to_owned(),
    });
    assert_eq!(viewer.annotations_at(&anchor).len(), 2);
    assert_eq!(viewer.annotation_marker(&anchor), Some("[C/F]"));

    // Real outgoing diff with a deleted test produces inline risk-flag annotations in the UI.
    let fixture = GitFixture::new().expect("fixture");
    let remote = fixture
        .bare_remote("agent-origin.git")
        .expect("bare remote");
    let repo = fixture
        .clone_remote(&remote, "agent-review")
        .expect("clone");
    repo.write_text("src/lib.rs", "pub fn review() {}\n")
        .expect("write source");
    repo.write_text("tests/regression.rs", "#[test] fn covers() {}\n")
        .expect("write test");
    let config = r#"{"commands":[{"name":"check","program":"git","args":["--version"]}]}"#;
    repo.write_text(".hallmark/verify.json", config)
        .expect("write verify config");
    repo.commit_all("base").expect("commit base");
    repo.push("origin", "main").expect("push base");
    repo.fetch("origin").expect("fetch");
    repo.set_upstream("main", "origin").expect("upstream");

    repo.write_text("src/lib.rs", "pub fn review() -> bool { true }\n")
        .expect("edit source");
    repo.delete_file("tests/regression.rs")
        .expect("delete test");
    repo.commit_all("remove regression test").expect("commit");

    let run = capture(
        &repo_app(repo.path(), Some("review")),
        "m6-agent",
        "risk-annotations",
    );
    assert_snapshot(&run, "m6-agent", "risk-annotations");
    let tree = run.tree().expect("review tree");
    tree.assert_key("pre-push-view").expect("pre-push view");
    tree.assert_key("diff-annotation-count")
        .expect("annotation count");
    assert!(
        tree_text(&run).contains("[F]"),
        "risk flag annotation marker missing from diff gutter"
    );

    let mcp_commands: Vec<&str> = ["agent.checkpoint", "agent.apply_finding", "mcp.start"]
        .into_iter()
        .filter(|id| has_command(id))
        .collect();
    if mcp_commands.is_empty() {
        skip_planned(
            "M6 MCP server, loopback socket, agent findings/checkpoints UI (#65-#70)",
            "hallmark-agent is a stub and hallmark-app registers no agent/MCP commands; inline annotation plumbing and risk flags were verified",
        );
    } else {
        skip_planned(
            "M6 agent approval gates UI (#70)",
            "agent commands are present; per-repo approval UI is not part of this scenario",
        );
    }
}
