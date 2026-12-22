//! jj JSON templates used for all read paths.
//!
//! jj 0.48.0 does not provide a `--json` flag on `jj log` / `jj diff`, but its
//! template language has a `json(...)` function that produces one JSON object per
//! line when combined with `--no-graph` / `-T`. Templates are kept here so they
//! can be updated in one place when jj adds stricter JSON output.

/// `jj log --no-graph -T <LOG>` fields.
pub const LOG: &str = concat!(
    r#"json({"change_id" => change_id, "commit_id" => commit_id, "description" => description, "#,
    r#""author_name" => author.name(), "author_email" => author.email(), "#,
    r#""author_timestamp" => author.timestamp().format("%s"), "#,
    r#""committer_timestamp" => committer.timestamp().format("%s"), "#,
    r#""parents" => parents.map(|c| c.commit_id()), "#,
    r#""parent_change_ids" => parents.map(|c| c.change_id()), "#,
    r#""bookmarks" => local_bookmarks.map(|b| b.name()), "#,
    r#""remote_bookmarks" => remote_bookmarks.map(|b| b.name()), "#,
    r#""conflict" => conflict, "empty" => empty, "root" => root, "#,
    r#""working_copy" => current_working_copy, "immutable" => immutable}) ++ "\n""#
);

/// `jj op log --no-graph -T <OP_LOG>` fields.
pub const OP_LOG: &str = concat!(
    r#"json({"id" => self.id(), "description" => description, "attributes" => attributes, "#,
    r#""user" => user, "timestamp" => self.time().end().format("%s"), "#,
    r#""parents" => parents.map(|p| p.id()), "snapshot" => snapshot, "#,
    r#""workspace" => workspace_name}) ++ "\n""#
);

/// `jj bookmark list -T <BOOKMARK>` fields (with `-a` to include remote bookmarks).
pub const BOOKMARK: &str = concat!(
    r#"json({"name" => name, "remote" => remote, "tracked" => tracked, "#,
    r#""present" => present, "conflict" => conflict, "#,
    r#""target" => if(normal_target, normal_target.commit_id(), "")}) ++ "\n""#
);

/// `jj file list -r <rev> -T <FILE_LIST>` fields.
pub const FILE_LIST: &str = concat!(
    r#"json({"path" => path, "conflict" => conflict, "#,
    r#""file_type" => file_type, "sides" => conflict_side_count}) ++ "\n""#
);

/// `jj workspace list -T <WORKSPACE>` fields.
pub const WORKSPACE: &str = concat!(
    r#"json({"name" => name, "current" => current_workspace, "#,
    r#""change_id" => target.change_id(), "commit_id" => target.commit_id(), "#,
    r#""root" => if(root, stringify(root), "")}) ++ "\n""#
);

/// `jj diff -T <DIFF_ENTRY>` fields, used to enrich `--git` unified diffs with
/// jj-specific status, mode and conflict metadata.
pub const DIFF_ENTRY: &str = concat!(
    r#"json({"path" => path, "status" => status, "#,
    r#""source_type" => source.file_type(), "target_type" => target.file_type(), "#,
    r#""source_executable" => source.executable(), "target_executable" => target.executable(), "#,
    r#""source_conflict" => source.conflict(), "target_conflict" => target.conflict()}) ++ "\n""#
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_emit_json_objects() {
        for template in [LOG, OP_LOG, BOOKMARK, FILE_LIST, WORKSPACE, DIFF_ENTRY] {
            assert!(template.starts_with("json({"), "{template}");
            assert!(template.ends_with(r#") ++ "\n""#), "{template}");
        }
    }
}
