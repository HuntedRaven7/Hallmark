//! Versioned, capability-scoped MCP tool catalog shared by stdio, loopback sockets
//! and the CLI. All tool schemas are generated from this module so `tools/list`,
//! `hallmark.schema` and `docs/agent-protocol.md` stay in sync.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Version of the `hallmark.*` tool schema and structured result payloads.
pub const SCHEMA_VERSION: &str = "1.0.0";
/// Declared MCP protocol version.
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
/// MCP server name reported in `initialize`.
pub const SERVER_NAME: &str = "hallmark-agent";
/// Maximum size of one NDJSON protocol line (bytes).
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Whether a tool only reads review context or submits a review mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    Read,
    Mutate,
}

impl Access {
    /// MCP `annotations.readOnlyHint` value.
    #[must_use]
    pub fn read_only(self) -> bool {
        matches!(self, Self::Read)
    }
}

/// Per-repo permission required by a mutating tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Comment,
    SuggestChange,
    WorktreeCheckout,
}

impl std::str::FromStr for Permission {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "comment" => Ok(Self::Comment),
            "suggest_change" => Ok(Self::SuggestChange),
            "worktree_checkout" => Ok(Self::WorktreeCheckout),
            other => Err(format!("unknown permission: {other}")),
        }
    }
}

impl Permission {
    /// Stable snake_case permission identifier.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::SuggestChange => "suggest_change",
            Self::WorktreeCheckout => "worktree_checkout",
        }
    }
}

/// One tool in the versioned Hallmark catalog.
#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub access: Access,
    pub permission: Option<Permission>,
    /// Capability names required in the host's capability set (empty = always available).
    pub required_capabilities: &'static [&'static str],
    pub input_schema: Value,
}

fn prop(description: &'static str, schema: Value) -> Value {
    let mut map = schema.as_object().cloned().unwrap_or_default();
    map.insert("description".to_owned(), json!(description));
    Value::Object(map)
}

fn obj(properties: Value, required: &[&str]) -> Value {
    let mut map = properties.as_object().cloned().unwrap_or_default();
    for key in required {
        map.entry((*key).to_owned()).or_insert_with(|| json!({}));
    }
    json!({
        "type": "object",
        "properties": Value::Object(map),
        "required": required,
        "additionalProperties": false
    })
}

fn fields(props: &[(&str, Value)]) -> Value {
    Value::Object(
        props
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect(),
    )
}

fn str_prop() -> Value {
    json!({ "type": "string" })
}

fn u64_prop() -> Value {
    json!({ "type": "integer", "minimum": 0 })
}

fn bool_prop() -> Value {
    json!({ "type": "boolean" })
}

fn side_prop() -> Value {
    json!({ "type": "string", "enum": ["old", "new"] })
}

fn repo_field() -> (&'static str, Value) {
    ("repo", prop("Repository id", str_prop()))
}

fn change_field() -> (&'static str, Value) {
    (
        "change",
        prop(
            "Change id; defaults to the current working-copy change",
            str_prop(),
        ),
    )
}

fn pr_field() -> (&'static str, Value) {
    (
        "pr",
        prop("Pull request / merge request number", u64_prop()),
    )
}

fn approval_field() -> (&'static str, Value) {
    (
        "approval_id",
        prop(
            "Single-use human approval id from a prior approval_required result",
            str_prop(),
        ),
    )
}

fn empty_schema() -> Value {
    obj(fields(&[]), &[])
}

fn diff_args(with_suppressed: bool) -> Value {
    let mut props = vec![repo_field(), change_field(), pr_field()];
    if with_suppressed {
        props.push((
            "include_suppressed",
            prop("Include flags suppressed as false positives", bool_prop()),
        ));
    }
    obj(fields(&props), &["repo"])
}

fn comment_args(with_suggestion: bool) -> Value {
    let mut props = vec![
        repo_field(),
        ("body", prop("Review finding text", str_prop())),
        change_field(),
        pr_field(),
        (
            "path",
            prop("Repo-relative path for an inline finding", str_prop()),
        ),
        (
            "line",
            prop("1-based line number for an inline finding", u64_prop()),
        ),
        ("side", prop("Diff side for an inline finding", side_prop())),
        (
            "thread_id",
            prop("Existing review thread to reply to", str_prop()),
        ),
    ];
    if with_suggestion {
        props.push((
            "suggestion",
            prop(
                "Suggested replacement block for the commented lines",
                str_prop(),
            ),
        ));
    }
    props.push(approval_field());
    let mut required = vec!["repo", "body"];
    if with_suggestion {
        required.extend(["path", "line", "suggestion"]);
    }
    obj(fields(&props), &required)
}

fn worktree_args() -> Value {
    obj(
        fields(&[
            repo_field(),
            pr_field(),
            change_field(),
            (
                "branch",
                prop("Branch or ref to check out for review", str_prop()),
            ),
            approval_field(),
        ]),
        &["repo"],
    )
}

fn build_catalog() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "hallmark.schema",
            description: "Return the versioned Hallmark tool schema and capability catalog.",
            access: Access::Read,
            permission: None,
            required_capabilities: &[],
            input_schema: empty_schema(),
        },
        ToolSpec {
            name: "hallmark.list_repos",
            description: "List repositories available in Hallmark's review context.",
            access: Access::Read,
            permission: None,
            required_capabilities: &[],
            input_schema: empty_schema(),
        },
        ToolSpec {
            name: "hallmark.list_changes",
            description: "List changes (working copy, staged, unstaged, commits) for a repository.",
            access: Access::Read,
            permission: None,
            required_capabilities: &[],
            input_schema: obj(fields(&[repo_field()]), &["repo"]),
        },
        ToolSpec {
            name: "hallmark.diff",
            description: "Read a structured file/hunk/line diff for a change or pull request.",
            access: Access::Read,
            permission: None,
            required_capabilities: &[],
            input_schema: diff_args(false),
        },
        ToolSpec {
            name: "hallmark.risk_flags",
            description: "Compute risk flags (deleted/skipped tests, new dependencies, secrets, CI config changes, large diffs) for a diff.",
            access: Access::Read,
            permission: None,
            required_capabilities: &[],
            input_schema: diff_args(true),
        },
        ToolSpec {
            name: "hallmark.review_flags",
            description: "Alias of hallmark.risk_flags using issue #65 terminology.",
            access: Access::Read,
            permission: None,
            required_capabilities: &[],
            input_schema: diff_args(true),
        },
        ToolSpec {
            name: "hallmark.verify_status",
            description: "Read the latest verification run and whether it is stale for this diff.",
            access: Access::Read,
            permission: None,
            required_capabilities: &[],
            input_schema: obj(
                fields(&[
                    repo_field(),
                    change_field(),
                    (
                        "fresh_only",
                        prop(
                            "Only return a verification fresh for the selected diff",
                            bool_prop(),
                        ),
                    ),
                ]),
                &["repo"],
            ),
        },
        ToolSpec {
            name: "hallmark.ci_status",
            description: "Read CI check runs for a pull request.",
            access: Access::Read,
            permission: None,
            required_capabilities: &["forge.ci_status"],
            input_schema: obj(fields(&[repo_field(), pr_field()]), &["repo"]),
        },
        ToolSpec {
            name: "hallmark.what_changed_since_review",
            description: "Show the diff, risk flags and verification state since the last recorded review.",
            access: Access::Read,
            permission: None,
            required_capabilities: &[],
            input_schema: obj(
                fields(&[
                    repo_field(),
                    (
                        "since_review_id",
                        prop("Review record id to compare against", str_prop()),
                    ),
                    change_field(),
                ]),
                &["repo"],
            ),
        },
        ToolSpec {
            name: "hallmark.comment",
            description: "Record an inline or top-level review finding. Requires per-repo permission and human approval.",
            access: Access::Mutate,
            permission: Some(Permission::Comment),
            required_capabilities: &[],
            input_schema: comment_args(false),
        },
        ToolSpec {
            name: "hallmark.suggest_change",
            description: "Record a suggested change as a review finding. Requires per-repo permission and human approval.",
            access: Access::Mutate,
            permission: Some(Permission::SuggestChange),
            required_capabilities: &[],
            input_schema: comment_args(true),
        },
        ToolSpec {
            name: "hallmark.worktree_checkout",
            description: "Create a review worktree for a PR or change. Requires per-repo permission and human approval; never pushes, merges or force-pushes.",
            access: Access::Mutate,
            permission: Some(Permission::WorktreeCheckout),
            required_capabilities: &["vcs.worktrees"],
            input_schema: worktree_args(),
        },
        ToolSpec {
            name: "hallmark.checkout_pr_in_worktree",
            description: "Alias of hallmark.worktree_checkout using issue #65 terminology.",
            access: Access::Mutate,
            permission: Some(Permission::WorktreeCheckout),
            required_capabilities: &["vcs.worktrees"],
            input_schema: worktree_args(),
        },
    ]
}

/// The full versioned catalog.
#[must_use]
pub fn catalog() -> &'static [ToolSpec] {
    static CATALOG: OnceLock<Vec<ToolSpec>> = OnceLock::new();
    CATALOG.get_or_init(build_catalog)
}

/// Look up a tool by its namespaced name.
#[must_use]
pub fn tool(name: &str) -> Option<&'static ToolSpec> {
    catalog().iter().find(|spec| spec.name == name)
}

/// Generate the MCP `tools/list` result, optionally scoped to enabled capabilities.
///
/// `enabled` of `None` advertises all tools; `Some` filters out tools whose
/// `required_capabilities` are not all present.
#[must_use]
pub fn tools_list(enabled: Option<&BTreeSet<String>>) -> Value {
    let tools = catalog()
        .iter()
        .filter(|spec| {
            enabled.is_none_or(|caps| {
                spec.required_capabilities
                    .iter()
                    .all(|cap| caps.contains(*cap))
            })
        })
        .map(|spec| {
            let meta = json!({
                "access": spec.access,
                "permission": spec.permission.map(Permission::as_str),
                "requiredCapabilities": spec.required_capabilities,
                "schemaVersion": SCHEMA_VERSION
            });
            json!({
                "name": spec.name,
                "description": spec.description,
                "inputSchema": spec.input_schema,
                "annotations": {
                    "readOnlyHint": spec.access.read_only(),
                    "destructiveHint": false,
                    "idempotentHint": spec.access.read_only(),
                    "openWorldHint": false
                },
                "_meta": { "hallmark": meta }
            })
        })
        .collect::<Vec<_>>();
    json!({ "tools": tools })
}

/// Structured, versioned schema document returned by `hallmark.schema`.
#[must_use]
pub fn schema_document() -> Value {
    let tools = catalog()
        .iter()
        .map(|spec| {
            json!({
                "name": spec.name,
                "description": spec.description,
                "access": spec.access,
                "permission": spec.permission.map(Permission::as_str),
                "requiredCapabilities": spec.required_capabilities,
                "inputSchema": spec.input_schema
            })
        })
        .collect::<Vec<_>>();
    let permissions = [
        Permission::Comment,
        Permission::SuggestChange,
        Permission::WorktreeCheckout,
    ]
    .iter()
    .map(|p| {
        json!({
            "name": p.as_str(),
            "scope": "per-repo",
            "requiresHumanApproval": true
        })
    })
    .collect::<Vec<_>>();
    json!({
        "schemaVersion": SCHEMA_VERSION,
        "protocolVersion": MCP_PROTOCOL_VERSION,
        "server": SERVER_NAME,
        "reviewSurfaceOnly": true,
        "permissions": permissions,
        "errorCodes": {
            "parse_error": -32700,
            "invalid_request": -32600,
            "method_not_found": -32601,
            "invalid_params": -32602,
            "internal_error": -32603,
            "unauthorized": -32001
        },
        "tools": tools
    })
}

/// Validate arguments against a tool's JSON Schema (type, required, enum and
/// additionalProperties). Returns a human-readable error on mismatch.
pub fn validate_arguments(spec: &ToolSpec, arguments: &Value) -> Result<(), String> {
    let obj = arguments
        .as_object()
        .ok_or_else(|| format!("{} expects an object of arguments", spec.name))?;
    let schema = &spec.input_schema;
    let allowed = schema["properties"]
        .as_object()
        .map(|map| map.keys().cloned().collect::<BTreeSet<_>>())
        .unwrap_or_default();
    for key in obj.keys() {
        if !allowed.contains(key) {
            return Err(format!("unknown argument '{key}' for {}", spec.name));
        }
    }
    let required = schema["required"]
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    for key in required {
        if !obj.contains_key(key) || obj[key].is_null() {
            return Err(format!(
                "missing required argument '{key}' for {}",
                spec.name
            ));
        }
    }
    for (key, value) in obj {
        let Some(prop) = schema["properties"].get(key) else {
            continue;
        };
        let kind = prop.get("type").and_then(Value::as_str);
        let valid = match kind {
            Some("string") => value.is_string(),
            Some("boolean") => value.is_boolean(),
            Some("integer") => value.as_u64().is_some(),
            _ => true,
        };
        if !valid {
            return Err(format!(
                "argument '{key}' for {} has the wrong type (expected {kind:?})",
                spec.name
            ));
        }
        if let Some(enum_values) = prop.get("enum").and_then(Value::as_array)
            && !enum_values.contains(value)
        {
            return Err(format!(
                "argument '{key}' for {} must be one of {enum_values:?}",
                spec.name
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_unique_names_and_versioned_schemas() {
        let names = catalog().iter().map(|s| s.name).collect::<BTreeSet<_>>();
        assert_eq!(names.len(), catalog().len());
        assert_eq!(SCHEMA_VERSION, "1.0.0");
        assert_eq!(schema_document()["schemaVersion"], SCHEMA_VERSION);
        for spec in catalog() {
            assert!(spec.name.starts_with("hallmark."));
            assert_eq!(spec.input_schema["type"], "object");
            assert_eq!(
                spec.permission.is_some(),
                spec.access == Access::Mutate,
                "{}",
                spec.name
            );
        }
    }

    #[test]
    fn tools_list_carries_permissions_and_capabilities() {
        let list = tools_list(None);
        let all = list["tools"].as_array().unwrap();
        assert_eq!(all.len(), catalog().len());
        let comment = all
            .iter()
            .find(|t| t["name"] == "comment" || t["name"] == "hallmark.comment")
            .unwrap();
        assert_eq!(comment["annotations"]["readOnlyHint"], false);
        assert_eq!(comment["_meta"]["hallmark"]["permission"], "comment");
        assert_eq!(
            comment["_meta"]["hallmark"]["schemaVersion"],
            SCHEMA_VERSION
        );

        let scoped = tools_list(Some(&BTreeSet::new()))["tools"]
            .as_array()
            .unwrap()
            .clone();
        assert!(scoped.iter().all(|t| {
            t["_meta"]["hallmark"]["requiredCapabilities"]
                .as_array()
                .is_none_or(Vec::is_empty)
        }));
        assert!(scoped.len() < all.len());
    }

    #[test]
    fn argument_validation_enforces_schema() {
        let diff = tool("hallmark.diff").unwrap();
        assert!(validate_arguments(diff, &json!({ "repo": "r1" })).is_ok());
        assert!(validate_arguments(diff, &json!({})).is_err());
        assert!(validate_arguments(diff, &json!({ "repo": 42 })).is_err());
        assert!(validate_arguments(diff, &json!({ "repo": "r1", "bogus": true })).is_err());

        let suggest = tool("hallmark.suggest_change").unwrap();
        assert!(validate_arguments(
            suggest,
            &json!({ "repo": "r1", "body": "fix", "path": "a.rs", "line": 3, "suggestion": "ok" })
        )
        .is_ok());
        assert!(validate_arguments(
            suggest,
            &json!({ "repo": "r1", "body": "fix", "path": "a.rs", "line": 3, "suggestion": "ok", "side": "both" })
        )
        .is_err());
    }
}
