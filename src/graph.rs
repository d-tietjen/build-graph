//! In-memory knowledge graph + graphify-compatible serialization.
//!
//! Every node/edge here is *extracted from build artifacts* — there is no
//! inference, so every edge is `EXTRACTED` with `confidence_score = 1.0`.
//!
//! Node IDs are deterministic and derived from **paths** (crate / module /
//! symbol), never from build hashes or rustdoc's numeric ids. This is what
//! lets two runs of the same code produce byte-identical graphs, so the graph
//! diffs cleanly across rebuilds.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// graphify's `file_type` vocabulary is a closed set of six values. Everything
/// we emit is source code, so this is always `"code"`.
pub const FILE_TYPE_CODE: &str = "code";

/// Normalize an arbitrary string to graphify's id charset `[a-z0-9_]`.
pub fn norm(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// `crate__{name}`
pub fn crate_id(name: &str) -> String {
    format!("crate__{}", norm(name))
}

/// `file__{crate}__{relpath}`
pub fn file_id(krate: &str, relpath: &str) -> String {
    format!("file__{}__{}", norm(krate), norm(relpath))
}

/// `item__{crate}__{path}__{kind}` (path is a `::`-joined module + symbol path).
/// The trailing kind keeps same-named items of *different* kinds distinct after
/// case-insensitive normalization: without it an enum variant `Auth` and a
/// constructor `auth()` collapse to one id and merge into a single node.
pub fn item_id(krate: &str, path: &str, kind: &str) -> String {
    format!("item__{}__{}__{}", norm(krate), norm(path), norm(kind))
}

/// Recover the owning crate component from any id produced above. Used by the
/// incremental splice to drop/replace exactly one crate's subgraph.
pub fn crate_of_id(id: &str) -> Option<&str> {
    // ids are `{kind}__{crate}__...`; components never contain the `__`
    // delimiter because `norm` only ever emits single underscores within a
    // component.
    let mut parts = id.split("__");
    match parts.next()? {
        "crate" | "file" | "item" => parts.next(),
        _ => None,
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub label: String,
    pub file_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_location: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub captured_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contributor: Option<String>,
    /// Extra, non-graphify metadata (kind, visibility, crate, …). graphify's
    /// loader ignores unknown keys; our bundled viewer uses them for coloring.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attributes: BTreeMap<String, String>,
}

impl Node {
    pub fn new(id: String, label: impl Into<String>, kind: &str) -> Self {
        let mut attributes = BTreeMap::new();
        attributes.insert("kind".to_string(), kind.to_string());
        Node {
            id,
            label: label.into(),
            file_type: FILE_TYPE_CODE.to_string(),
            source_file: None,
            source_location: None,
            source_url: None,
            captured_at: None,
            author: None,
            contributor: None,
            attributes,
        }
    }

    pub fn with_source(mut self, file: Option<String>, line: Option<u32>) -> Self {
        self.source_file = file;
        self.source_location = line;
        self
    }

    pub fn attr(mut self, key: &str, value: impl Into<String>) -> Self {
        self.attributes.insert(key.to_string(), value.into());
        self
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Edge {
    pub source: String,
    pub target: String,
    pub relation: String,
    pub confidence: String,
    pub confidence_score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_location: Option<u32>,
    pub weight: f64,
}

/// The on-disk graph document (graphify-compatible schema).
#[derive(Serialize, Deserialize)]
pub struct GraphJson {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub hyperedges: Vec<serde_json::Value>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_coverage: Option<crate::export::CaptureCoverage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_comparison: Option<GitComparison>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub source_previews: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub peer_source_previews: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitSide {
    Base,
    Head,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct GitRevision {
    pub reference: String,
    pub commit: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct GitChangedFile {
    pub status: String,
    pub before: Option<String>,
    pub after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitNodeChange {
    pub id: String,
    pub file: Option<usize>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct GitPeerNode {
    pub node: Node,
    pub file: Option<usize>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct GitEdgeChange {
    pub source: String,
    pub target: String,
    pub relation: String,
    pub changed: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitGraphDelta {
    pub current_nodes: Vec<GitNodeChange>,
    pub peer_nodes: Vec<GitPeerNode>,
    pub current_edges: Vec<GitEdgeChange>,
    pub peer_edges: Vec<GitEdgeChange>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitComparison {
    pub base: GitRevision,
    pub head: GitRevision,
    pub side: GitSide,
    pub workspace_path: String,
    pub files: Vec<GitChangedFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<GitGraphDelta>,
}

#[derive(Default)]
pub struct Graph {
    /// id -> node, sorted by id for stable output.
    nodes: BTreeMap<String, Node>,
    /// (source, target, relation) -> edge, deduped + sorted for stable output.
    edges: BTreeMap<(String, String, String), Edge>,
}

impl Graph {
    pub fn new() -> Self {
        Graph::default()
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// Iterate all nodes (read-only) — used to build secondary indexes such as
    /// the symbol→id map the SCIP references layer resolves against.
    pub fn node_values(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values()
    }

    /// Look up one node by id.
    pub fn node(&self, id: &str) -> Option<&Node> {
        self.nodes.get(id)
    }

    /// Mutate metadata on a known node after a derived layer resolves targets.
    pub fn node_mut(&mut self, id: &str) -> Option<&mut Node> {
        self.nodes.get_mut(id)
    }

    /// Iterate all edges (read-only) — used by derived layers that aggregate
    /// previously extracted relationships without losing the original edges.
    pub fn edge_values(&self) -> impl Iterator<Item = &Edge> {
        self.edges.values()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.nodes.contains_key(id)
    }

    /// Insert a node, or enrich an existing one (fill in a missing source
    /// location / merge attributes). Idempotent: re-adding the same node is a
    /// no-op, which keeps output stable across runs.
    pub fn add_node(&mut self, node: Node) {
        match self.nodes.get_mut(&node.id) {
            None => {
                self.nodes.insert(node.id.clone(), node);
            }
            Some(existing) => {
                if existing.source_file.is_none() {
                    existing.source_file = node.source_file;
                    existing.source_location = node.source_location;
                }
                for (k, v) in node.attributes {
                    existing.attributes.entry(k).or_insert(v);
                }
            }
        }
    }

    /// Add an `EXTRACTED` edge (deduped by source/target/relation).
    pub fn add_edge(
        &mut self,
        source: impl Into<String>,
        target: impl Into<String>,
        relation: &str,
        source_file: Option<String>,
        source_location: Option<u32>,
    ) {
        let source = source.into();
        let target = target.into();
        let key = (source.clone(), target.clone(), relation.to_string());
        self.edges.entry(key).or_insert(Edge {
            source,
            target,
            relation: relation.to_string(),
            confidence: "EXTRACTED".to_string(),
            confidence_score: 1.0,
            source_file,
            source_location,
            weight: 1.0,
        });
    }

    /// Drop a crate's own nodes and the edges it *authored* (those whose source
    /// it owns), before re-extracting it incrementally.
    ///
    /// Edges authored by *other* crates that point *into* this one are kept:
    /// because node IDs are deterministic, re-extracting this crate restores the
    /// same target IDs, so those cross-crate edges stay valid. (Any that become
    /// genuinely dangling — e.g. a removed item — are swept by
    /// [`Graph::prune_dangling_edges`] before serialization.)
    pub fn remove_crate(&mut self, krate_norm: &str) {
        self.nodes
            .retain(|id, _| crate_of_id(id) != Some(krate_norm));
        self.edges
            .retain(|(source, _, _), _| crate_of_id(source) != Some(krate_norm));
    }

    /// Replace a derived node catalog without disturbing edges that will have
    /// their deterministic endpoints restored by the next extraction pass.
    pub fn remove_nodes_with_kind(&mut self, kind: &str) {
        self.nodes
            .retain(|_, node| node.attributes.get("kind").map(String::as_str) != Some(kind));
    }

    /// Replace a derived catalog selected by one exact attribute value.
    pub fn remove_nodes_with_attribute(&mut self, key: &str, value: &str) {
        self.nodes
            .retain(|_, node| node.attributes.get(key).map(String::as_str) != Some(value));
    }

    /// Drop a recomputed node catalog and only the edges touching its old IDs.
    /// Other edges with the same relation remain intact.
    pub fn remove_nodes_with_kind_and_incident_edges(&mut self, kind: &str) {
        let removed: BTreeSet<String> = self
            .nodes
            .values()
            .filter(|node| node.attributes.get("kind").map(String::as_str) == Some(kind))
            .map(|node| node.id.clone())
            .collect();
        self.nodes.retain(|id, _| !removed.contains(id));
        self.edges.retain(|(source, target, _), _| {
            !removed.contains(source) && !removed.contains(target)
        });
    }

    /// Remove every edge with the given relation. Used by the semantic
    /// references layer, which recomputes reference relations wholesale.
    pub fn remove_edges_with_relation(&mut self, relation: &str) {
        self.edges.retain(|(_, _, rel), _| rel != relation);
    }

    /// Drop edges whose endpoints are not both present. Run once before writing
    /// so an incremental update can never emit a dangling reference.
    pub fn prune_dangling_edges(&mut self) {
        let present: BTreeSet<&String> = self.nodes.keys().collect();
        self.edges
            .retain(|(s, t, _), _| present.contains(s) && present.contains(t));
    }

    /// Load a previously serialized graph back into memory (best effort —
    /// unknown fields are ignored). Powers incremental splicing.
    pub fn load(doc: GraphJson) -> Self {
        let mut g = Graph::new();
        for n in doc.nodes {
            g.nodes.insert(n.id.clone(), n);
        }
        for e in doc.edges {
            g.edges
                .insert((e.source.clone(), e.target.clone(), e.relation.clone()), e);
        }
        g
    }

    pub fn into_doc(self) -> GraphJson {
        GraphJson {
            nodes: self.nodes.into_values().collect(),
            edges: self.edges.into_values().collect(),
            hyperedges: Vec::new(),
            input_tokens: 0,
            output_tokens: 0,
            capture_coverage: None,
            git_comparison: None,
            source_previews: BTreeMap::new(),
            peer_source_previews: BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Graph, Node};

    #[test]
    fn replacing_flow_catalog_keeps_unrelated_contains_edges() {
        let mut graph = Graph::new();
        graph.add_node(Node::new("crate".into(), "crate", "crate"));
        graph.add_node(Node::new("file".into(), "file", "file"));
        graph.add_node(Node::new("old_flow".into(), "old", "flow_function"));
        graph.add_edge("crate", "file", "contains", None, None);
        graph.add_edge("crate", "old_flow", "contains", None, None);
        graph.add_edge("file", "old_flow", "has_flow", None, None);

        graph.remove_nodes_with_kind_and_incident_edges("flow_function");

        assert!(!graph.contains("old_flow"));
        assert_eq!(graph.edge_count(), 1);
        assert!(graph.edge_values().any(|edge| edge.source == "crate"
            && edge.target == "file"
            && edge.relation == "contains"));
    }
}
