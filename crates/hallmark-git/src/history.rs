//! Visual commit graph extracted from `gix`'s topological revwalk.
//!
//! The graph is an ordered list of [`GraphNode`]s (newest/topological first) with lane assignments
//! and junction markers suitable for drawing a `git log --graph`-style gutter. Callers render a
//! window of rows via virtualized scrolling; no repository I/O happens while rendering a frame.
//!
//! ```no_run
//! use hallmark_git::history::{HistoryFilter, HistoryGraph};
//!
//! let mut graph = HistoryGraph::from_repo(std::path::Path::new("."))?;
//! graph.attach_paths(std::path::Path::new("."))?;
//! let matches = graph.filter(&HistoryFilter {
//!     author: "quinn".into(),
//!     path: "src/".into(),
//!     message: String::new(),
//! });
//! assert!(matches.len() <= graph.nodes.len());
//! # Ok::<(), hallmark_git::history::HistoryError>(())
//! ```

use std::collections::{HashMap, HashSet};
use std::path::Path;

use thiserror::Error;

/// Errors while reading or validating a history graph.
#[derive(Debug, Error)]
pub enum HistoryError {
    #[error(transparent)]
    Gix(#[from] gix::error::Error),
    #[error("history graph topology invalid: {0}")]
    Topology(String),
}

/// Options for loading a graph from a repository.
#[derive(Clone, Debug, Default)]
pub struct LoadOptions {
    /// Stop after at most this many commits (useful for very large repositories).
    pub max_commits: Option<usize>,
    /// Populate [`GraphNode::changed_paths`] via tree diffs while walking.
    ///
    /// Off by default: for 100k+ commits it is cheaper to defer this with
    /// [`HistoryGraph::attach_paths`] until a path filter is actually used.
    pub include_paths: bool,
    /// Use the commit-graph cache when available.
    pub use_commit_graph: bool,
}

/// A ref pointing at a commit in the graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefTip {
    /// Ref name, e.g. `HEAD`, `refs/heads/main`, `refs/remotes/origin/main`.
    pub name: String,
    /// Fully qualified commit hex OID.
    pub id: String,
}

/// A lane connector drawn at a commit row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GraphJunction {
    /// A new lane starts at this commit (an additional parent / branch tip).
    Branch { to_lane: usize },
    /// An existing lane merges into this commit's lane.
    Merge { from_lane: usize },
}

/// One commit in the visual history graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphNode {
    /// Full hex commit OID.
    pub id: String,
    /// Abbreviated OID (`id[..7]`).
    pub short_id: String,
    /// Parent OIDs in stored commit order (first parent first).
    pub parents: Vec<String>,
    /// Author name.
    pub author: String,
    /// Commit message summary (first paragraph).
    pub message: String,
    /// Committer timestamp, Unix seconds.
    pub time: i64,
    /// Lane (column) this commit is drawn in, zero-based.
    pub lane: usize,
    /// Refs attached to this commit.
    pub refs: Vec<String>,
    /// Paths touched by this commit; empty until loaded with `include_paths`/`attach_paths`.
    pub changed_paths: Vec<String>,
    /// Lane junctions drawn on this commit's row.
    pub junctions: Vec<GraphJunction>,
    /// Pre-rendered graph gutter (one mono column per lane plus a `●` marker).
    pub gutter: String,
}

impl GraphNode {
    /// True when this commit is a merge commit (two or more parents).
    pub fn is_merge(&self) -> bool {
        self.parents.len() >= 2
    }

    /// True when this commit is a root commit (no parents).
    pub fn is_root(&self) -> bool {
        self.parents.is_empty()
    }
}

/// Case-insensitive substring filters over author, path and message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryFilter {
    pub author: String,
    pub path: String,
    pub message: String,
}

impl HistoryFilter {
    /// True when all three filter fields are empty.
    pub fn is_empty(&self) -> bool {
        self.author.is_empty() && self.path.is_empty() && self.message.is_empty()
    }

    /// Matches a node against all active filters (case-insensitive).
    ///
    /// A non-empty `path` filter requires [`GraphNode::changed_paths`] to be populated via
    /// [`HistoryGraph::attach_paths`] or [`LoadOptions::include_paths`].
    pub fn matches(&self, node: &GraphNode) -> bool {
        let contains = |haystack: &str, needle: &str| {
            needle.is_empty() || haystack.to_lowercase().contains(&needle.to_lowercase())
        };
        if !contains(&node.author, &self.author) || !contains(&node.message, &self.message) {
            return false;
        }
        if !self.path.is_empty() {
            let needle = self.path.to_lowercase();
            if !node
                .changed_paths
                .iter()
                .any(|p| p.to_lowercase().contains(&needle))
            {
                return false;
            }
        }
        true
    }
}

/// An ordered commit graph and its lane layout.
#[derive(Clone, Debug, Default)]
pub struct HistoryGraph {
    pub nodes: Vec<GraphNode>,
    pub tips: Vec<RefTip>,
    /// Maximum number of columns used by the graph gutter.
    pub lanes: usize,
}

impl HistoryGraph {
    /// Loads all commits reachable from `HEAD` and local/remote/tag refs using `gix` revwalk.
    pub fn from_repo(path: &Path) -> Result<Self, HistoryError> {
        Self::from_repo_with_options(path, LoadOptions::default())
    }

    /// Loads a graph with explicit limits and optional path tracking.
    pub fn from_repo_with_options(path: &Path, options: LoadOptions) -> Result<Self, HistoryError> {
        let repo = gix::open(path)?;
        let mut refs: Vec<RefTip> = Vec::new();
        if let Ok(head) = repo.head_id() {
            refs.push(RefTip {
                name: "HEAD".to_owned(),
                id: head.detach().to_string(),
            });
        }
        for reference in repo.references()?.all()? {
            let mut reference = reference?;
            let name = reference.name().to_string();
            if !name.starts_with("refs/heads/")
                && !name.starts_with("refs/remotes/")
                && !name.starts_with("refs/tags/")
            {
                continue;
            }
            let id = reference.peel_to_id()?.detach().to_string();
            refs.push(RefTip { name, id });
        }
        refs.sort_by(|a, b| a.name.cmp(&b.name));

        let mut tips: Vec<gix::ObjectId> = Vec::new();
        for tip in &refs {
            let oid = repo
                .rev_parse_single(gix::objs::bstr::BStr::new(tip.id.as_str()))?
                .detach();
            if !tips.contains(&oid) {
                tips.push(oid);
            }
        }
        if tips.is_empty() {
            return Ok(Self::default());
        }

        let walk = repo
            .rev_walk(tips)
            .sorting(gix::revision::walk::Sorting::DateOrder)
            .use_commit_graph(options.use_commit_graph)
            .all()?;

        let mut nodes = Vec::new();
        for info in walk {
            let info = info?;
            let commit = info.object()?;
            let id = info.id.to_string();
            let parents: Vec<String> = commit.parent_ids().map(|p| p.to_string()).collect();
            let author = commit
                .author()
                .map(|sig| String::from_utf8_lossy(sig.name).into_owned())
                .unwrap_or_default();
            let commit_message = commit.message()?;
            let summary = commit_message.summary();
            let message = String::from_utf8_lossy(&summary).into_owned();
            let time = commit.time().map(|t| t.seconds).unwrap_or(0);
            let changed_paths = if options.include_paths {
                paths_changed_by(&repo, &commit)?
            } else {
                Vec::new()
            };
            nodes.push(GraphNode {
                short_id: id.chars().take(7).collect(),
                id,
                parents,
                author,
                message,
                time,
                lane: 0,
                refs: Vec::new(),
                changed_paths,
                junctions: Vec::new(),
                gutter: String::new(),
            });
            if options
                .max_commits
                .is_some_and(|limit| nodes.len() >= limit)
            {
                break;
            }
        }

        let mut refs_by_oid: HashMap<String, Vec<String>> = HashMap::new();
        for tip in &refs {
            refs_by_oid
                .entry(tip.id.clone())
                .or_default()
                .push(tip.name.clone());
        }
        for node in &mut nodes {
            if let Some(names) = refs_by_oid.get(&node.id) {
                node.refs = names.clone();
            }
        }

        let mut graph = Self {
            nodes,
            tips: refs,
            lanes: 0,
        };
        graph.assign_lanes();
        Ok(graph)
    }

    /// Lazily fills [`GraphNode::changed_paths`] for nodes that do not have them yet.
    pub fn attach_paths(&mut self, repo_path: &Path) -> Result<(), HistoryError> {
        let repo = gix::open(repo_path)?;
        for node in &mut self.nodes {
            if !node.changed_paths.is_empty() {
                continue;
            }
            let oid = repo.rev_parse_single(gix::objs::bstr::BStr::new(node.id.as_str()))?;
            let commit = oid.object()?.into_commit();
            node.changed_paths = paths_changed_by(&repo, &commit)?;
        }
        Ok(())
    }

    /// Indices of nodes matching `filter`, in graph order.
    pub fn filter(&self, filter: &HistoryFilter) -> Vec<usize> {
        self.nodes
            .iter()
            .enumerate()
            .filter_map(|(i, node)| filter.matches(node).then_some(i))
            .collect()
    }

    /// Returns the node with full OID `id`, if present.
    pub fn node(&self, id: &str) -> Option<&GraphNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// Returns the lane of node `index`, or `0` when empty.
    pub fn lane_at(&self, index: usize) -> usize {
        self.nodes.get(index).map_or(0, |n| n.lane)
    }

    /// Builds a deterministic synthetic graph of `count` commits for virtualization benchmarks.
    ///
    /// Every 16th commit is a merge with two parents and a side branch lane, so the gutter and
    /// filter paths exercise the same code as a real repository without creating 100k git objects.
    pub fn synthetic(count: usize) -> Self {
        let authors = ["Quinn", "Ada", "Grace", "Linus"];
        let messages = [
            "fix diff gutter",
            "add hunk anchors",
            "refactor graph",
            "tidy whitespace",
        ];
        let paths = [
            "src/diff_view.rs",
            "src/history.rs",
            "docs/PLAN.md",
            "Cargo.toml",
        ];
        let mut nodes = Vec::with_capacity(count);
        for i in 0..count {
            // Topological order: newest first, so parent OIDs are larger indices.
            let id = format!("{:040x}", count - i);
            let mut parents = Vec::new();
            if i + 1 < count {
                parents.push(format!("{:040x}", count - i - 1));
            }
            if i % 16 == 0 && i + 4 < count {
                parents.push(format!("{:040x}", count - i - 4));
            }
            nodes.push(GraphNode {
                short_id: id[..7].to_owned(),
                id,
                parents,
                author: authors[i % authors.len()].to_owned(),
                message: format!("{} #{}", messages[(i / 4) % messages.len()], i),
                time: 1_700_000_000 - i as i64,
                lane: 0,
                refs: if i == 0 {
                    vec!["HEAD".to_owned(), "refs/heads/main".to_owned()]
                } else {
                    Vec::new()
                },
                changed_paths: vec![paths[i % paths.len()].to_owned()],
                junctions: Vec::new(),
                gutter: String::new(),
            });
        }
        let mut graph = Self {
            nodes,
            tips: Vec::new(),
            lanes: 0,
        };
        graph.assign_lanes();
        graph
    }

    /// Checks ordering, lane and junction invariants of the rendered graph.
    pub fn validate_topology(&self) -> Result<(), HistoryError> {
        let mut seen: HashSet<&str> = HashSet::with_capacity(self.nodes.len());
        for (index, node) in self.nodes.iter().enumerate() {
            if !seen.insert(node.id.as_str()) {
                return Err(HistoryError::Topology(format!(
                    "duplicate commit {} at row {index}",
                    node.short_id
                )));
            }
            for parent in &node.parents {
                if seen.contains(parent.as_str()) {
                    return Err(HistoryError::Topology(format!(
                        "parent {parent} of {} appears before its child",
                        node.short_id
                    )));
                }
            }
            if node.lane >= self.lanes.max(1) {
                return Err(HistoryError::Topology(format!(
                    "lane {} out of range at row {index}",
                    node.lane
                )));
            }
            let columns: Vec<&str> = node.gutter.split(' ').collect();
            if columns.get(node.lane).copied() != Some("●") {
                return Err(HistoryError::Topology(format!(
                    "missing commit marker in lane {} at row {index}: {:?}",
                    node.lane, node.gutter
                )));
            }
            if columns.len() != self.lanes.max(1) {
                return Err(HistoryError::Topology(format!(
                    "gutter has {} columns at row {index}, expected {}",
                    columns.len(),
                    self.lanes.max(1)
                )));
            }
            for junction in &node.junctions {
                match *junction {
                    GraphJunction::Branch { to_lane }
                    | GraphJunction::Merge { from_lane: to_lane }
                        if to_lane >= self.lanes.max(1) =>
                    {
                        return Err(HistoryError::Topology(format!(
                            "junction lane {to_lane} out of range at row {index}"
                        )));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Assigns lanes and draws the gutter from the topological commit order.
    fn assign_lanes(&mut self) {
        // `lanes[k] = Some(oid)` means `oid` is the next commit to be drawn in column `k`.
        let mut lanes: Vec<Option<String>> = Vec::new();
        for i in 0..self.nodes.len() {
            let id = self.nodes[i].id.clone();
            let parents = self.nodes[i].parents.clone();
            let lane = lanes
                .iter()
                .position(|slot| slot.as_deref() == Some(id.as_str()))
                .unwrap_or_else(|| {
                    lanes.push(Some(id.clone()));
                    lanes.len() - 1
                });
            lanes[lane] = None;
            self.nodes[i].lane = lane;
            let mut junctions = Vec::new();

            if let Some(first_parent) = parents.first() {
                if let Some(existing) = lanes
                    .iter()
                    .position(|slot| slot.as_deref() == Some(first_parent.as_str()))
                {
                    junctions.push(GraphJunction::Merge {
                        from_lane: existing,
                    });
                } else {
                    lanes[lane] = Some(first_parent.clone());
                }
            }
            for parent in parents.iter().skip(1) {
                if let Some(existing) = lanes
                    .iter()
                    .position(|slot| slot.as_deref() == Some(parent.as_str()))
                {
                    junctions.push(GraphJunction::Merge {
                        from_lane: existing,
                    });
                } else {
                    let free = lanes
                        .iter()
                        .position(|slot| slot.is_none())
                        .unwrap_or_else(|| {
                            lanes.push(None);
                            lanes.len() - 1
                        });
                    lanes[free] = Some(parent.clone());
                    junctions.push(GraphJunction::Branch { to_lane: free });
                }
            }

            let width = lanes.len().max(lane + 1);
            let mut columns = Vec::with_capacity(width);
            for col in 0..width {
                if col == lane {
                    columns.push("●");
                } else if lanes.get(col).is_some_and(|slot| slot.is_some())
                    || junctions.iter().any(|j| match j {
                        GraphJunction::Branch { to_lane }
                        | GraphJunction::Merge { from_lane: to_lane } => *to_lane == col,
                    })
                {
                    columns.push("│");
                } else {
                    columns.push(" ");
                }
            }
            self.nodes[i].junctions = junctions;
            self.nodes[i].gutter = columns.join(" ");
            while lanes.last().is_some_and(|slot| slot.is_none()) {
                lanes.pop();
            }
            self.lanes = self.lanes.max(width);
        }
        // Normalise gutter width so every row has the same number of columns.
        for node in &mut self.nodes {
            let mut columns: Vec<&str> = node.gutter.split(' ').collect();
            while columns.len() < self.lanes.max(1) {
                columns.push(" ");
            }
            node.gutter = columns.join(" ");
        }
    }
}

/// Compares a commit's tree with every parent's tree, returning paths that differ from all
/// parents (matching `git log -- <path>`'s TREESAME simplification for merges).
fn paths_changed_by(
    repo: &gix::Repository,
    commit: &gix::Commit<'_>,
) -> Result<Vec<String>, HistoryError> {
    let parent_trees: Vec<HashMap<String, gix::ObjectId>> = commit
        .parent_ids()
        .map(|parent| {
            repo.find_commit(parent)
                .and_then(|c| c.tree())
                .and_then(|tree| tree_entries(repo, &tree, ""))
                .map_err(HistoryError::from)
        })
        .collect::<Result<_, _>>()?;
    let new = tree_entries(repo, &commit.tree()?, "")?;
    let mut all_paths: HashSet<&str> = new.keys().map(String::as_str).collect();
    for parent in &parent_trees {
        all_paths.extend(parent.keys().map(String::as_str));
    }
    let mut paths: Vec<String> = all_paths
        .into_iter()
        .filter(|path| {
            let new_oid = new.get(*path);
            parent_trees
                .iter()
                .all(|parent| parent.get(*path) != new_oid)
        })
        .map(str::to_owned)
        .collect();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn tree_entries(
    repo: &gix::Repository,
    tree: &gix::Tree<'_>,
    prefix: &str,
) -> Result<HashMap<String, gix::ObjectId>, HistoryError> {
    let mut out = HashMap::new();
    for entry in tree.iter() {
        let entry = entry?;
        let name = String::from_utf8_lossy(entry.filename()).into_owned();
        let path = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if entry.mode().is_tree() {
            let child = repo.find_tree(entry.oid().to_owned())?;
            out.extend(tree_entries(repo, &child, &path)?);
        } else {
            out.insert(path, entry.oid().to_owned());
        }
    }
    Ok(out)
}
