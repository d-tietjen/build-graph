use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use build_graph::export::{DefinitionRecord, ExportManifest, content_fingerprint};
use build_graph::graph::{
    GitChangedFile, GitComparison, GitEdgeChange, GitGraphDelta, GitNodeChange, GitPeerNode,
    GitSide, GraphJson, Node,
};
use build_graph::output;

#[derive(Default)]
pub(super) struct LineEdits {
    before: BTreeSet<usize>,
    after: BTreeSet<usize>,
}

pub(super) fn parse(bytes: &[u8]) -> Result<(Vec<GitChangedFile>, Vec<LineEdits>)> {
    if bytes.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let separator = bytes
        .windows(2)
        .position(|pair| pair == b"\0\0")
        .context("Git did not separate the path list from the patch")?;
    let mut files = super::changed_files(&bytes[..=separator])?;
    let patch = String::from_utf8_lossy(&bytes[separator + 2..]);
    let mut starts = patch
        .match_indices("diff --git ")
        .filter_map(|(at, _)| (at == 0 || patch.as_bytes()[at - 1] == b'\n').then_some(at))
        .collect::<Vec<_>>();
    ensure!(
        starts.len() == files.len(),
        "Git returned a different number of paths and patches"
    );
    starts.push(patch.len());
    let mut remaining = 4 * 1024 * 1024;
    let mut edits = Vec::with_capacity(files.len());
    for (file, bounds) in files.iter_mut().zip(starts.windows(2)) {
        let text = &patch[bounds[0]..bounds[1]];
        edits.push(changed_lines(text));
        if text.len() <= remaining && text.len() <= 128 * 1024 {
            file.patch = Some(text.to_owned());
            remaining -= text.len();
        }
    }
    Ok((files, edits))
}

fn changed_lines(patch: &str) -> LineEdits {
    let mut edits = LineEdits::default();
    let mut cursors = None;
    fn start(value: &str) -> Option<usize> {
        value.get(1..)?.split(',').next()?.parse().ok()
    }
    for line in patch.lines() {
        if let Some(header) = line.strip_prefix("@@ ") {
            let mut ranges = header.split_whitespace();
            cursors = ranges
                .next()
                .and_then(start)
                .zip(ranges.next().and_then(start));
        } else if let Some((before, after)) = cursors.as_mut() {
            match line.as_bytes().first() {
                Some(b'-') => {
                    edits.before.insert(*before);
                    *before += 1;
                }
                Some(b'+') => {
                    edits.after.insert(*after);
                    *after += 1;
                }
                Some(b' ') => {
                    *before += 1;
                    *after += 1;
                }
                _ => {}
            }
        }
    }
    edits
}

type Pair<'a> = (&'a str, &'a str, &'a str);

struct Revision<'a> {
    nodes: BTreeMap<&'a str, &'a Node>,
    edges: BTreeSet<Pair<'a>>,
    files: BTreeMap<&'a str, usize>,
    definitions: BTreeMap<&'a str, Vec<&'a DefinitionRecord>>,
    side: GitSide,
}

fn attribute<'a>(node: &'a Node, key: &str) -> &'a str {
    node.attributes.get(key).map_or("", String::as_str)
}

impl<'a> Revision<'a> {
    fn new(
        graph: &'a GraphJson,
        export: &'a ExportManifest,
        comparison: &'a GitComparison,
    ) -> Self {
        let mut nodes = BTreeMap::new();
        let mut owners = BTreeMap::new();
        let by_id: BTreeMap<_, _> = graph
            .nodes
            .iter()
            .map(|node| (node.id.as_str(), node))
            .collect();
        for node in &graph.nodes {
            let kind = attribute(node, "kind");
            if matches!(kind, "file" | "comment_corpus") {
                continue;
            }
            if kind == "flow_function"
                && !["{closure", "{coroutine", "{generator", "{async"]
                    .iter()
                    .any(|prefix| attribute(node, "path").contains(prefix))
            {
                if let Some(owner) = by_id
                    .get(attribute(node, "symbol_id"))
                    .filter(|owner| matches!(attribute(owner, "kind"), "function" | "method"))
                {
                    owners.insert(node.id.as_str(), owner.id.as_str());
                    continue;
                }
            }
            nodes.insert(node.id.as_str(), node);
        }
        let edges = graph
            .edges
            .iter()
            .filter_map(|edge| {
                let remap = matches!(
                    edge.relation.as_str(),
                    "calls" | "native_calls" | "contains"
                );
                let endpoint = |id: &'a str| {
                    if remap {
                        owners.get(id).copied().unwrap_or(id)
                    } else {
                        id
                    }
                };
                let (source, target) = (endpoint(&edge.source), endpoint(&edge.target));
                (nodes.contains_key(source) && nodes.contains_key(target)).then_some((
                    source,
                    target,
                    edge.relation.as_str(),
                ))
            })
            .collect();
        let prefix = format!("{}/", comparison.workspace_path);
        let files = comparison
            .files
            .iter()
            .enumerate()
            .filter_map(|(index, file)| {
                let path = match comparison.side {
                    GitSide::Base => &file.before,
                    GitSide::Head => &file.after,
                };
                let path = path.as_deref()?;
                let relative = if comparison.workspace_path.is_empty() {
                    path
                } else {
                    path.strip_prefix(&prefix)?
                };
                Some((relative, index))
            })
            .collect();
        let mut definitions = BTreeMap::<_, Vec<_>>::new();
        for definition in &export.definitions {
            definitions
                .entry(definition.graph_node_id.as_str())
                .or_default()
                .push(definition);
        }
        Self {
            nodes,
            edges,
            files,
            definitions,
            side: comparison.side,
        }
    }

    fn file(&self, node: &Node) -> Option<usize> {
        self.files.get(node.source_file.as_deref()?).copied()
    }

    fn touches_edit(&self, node: &Node, edits: &[LineEdits]) -> bool {
        let Some(file) = self.file(node) else {
            return false;
        };
        let changed = match self.side {
            GitSide::Base => &edits[file].before,
            GitSide::Head => &edits[file].after,
        };
        // Module spans can cover the entire file. Color the definitions within them.
        if changed.is_empty() || matches!(attribute(node, "kind"), "module" | "crate") {
            return false;
        }
        if let Some(definitions) = self.definitions.get(node.id.as_str()) {
            return definitions
                .iter()
                .filter_map(|definition| definition.span.as_ref())
                .any(|span| {
                    if node.source_file.as_deref() != Some(span.file.as_str()) {
                        return false;
                    }
                    let end = span
                        .end
                        .line
                        .saturating_sub(usize::from(span.end.column == 1))
                        .max(span.begin.line);
                    changed.range(span.begin.line..=end).next().is_some()
                });
        }
        node.source_location
            .is_some_and(|line| changed.contains(&(line as usize)))
    }
}

fn same_node(a: &Node, b: &Node) -> bool {
    a.label == b.label
        && ["kind", "crate", "path"]
            .iter()
            .all(|key| attribute(a, key) == attribute(b, key))
}

fn changed_nodes<'a>(a: &Revision<'a>, b: &Revision<'_>, edits: &[LineEdits]) -> BTreeSet<&'a str> {
    a.nodes
        .iter()
        .filter_map(|(&id, node)| {
            let changed = b
                .nodes
                .get(id)
                .is_none_or(|peer| !same_node(node, peer) || b.touches_edit(peer, edits))
                || a.touches_edit(node, edits);
            changed.then_some(id)
        })
        .collect()
}

fn edge_delta((source, target, relation): Pair<'_>, changed: bool) -> GitEdgeChange {
    GitEdgeChange {
        source: source.into(),
        target: target.into(),
        relation: relation.into(),
        changed,
    }
}

fn same_edge(a: &Revision<'_>, b: &Revision<'_>, pair: Pair<'_>) -> bool {
    b.edges.contains(&pair)
        && [pair.0, pair.1]
            .iter()
            .all(|id| same_node(a.nodes[id], b.nodes[id]))
}

fn delta(current: &Revision<'_>, peer: &Revision<'_>, edits: &[LineEdits]) -> GitGraphDelta {
    let current_nodes = changed_nodes(current, peer, edits)
        .into_iter()
        .map(|id| GitNodeChange {
            id: id.into(),
            file: current.file(current.nodes[id]),
        })
        .collect();
    let peer_changes = changed_nodes(peer, current, edits);
    let peer_nodes = peer_changes
        .iter()
        .map(|id| {
            let mut node = peer.nodes[id].clone();
            node.attributes.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "kind"
                        | "crate"
                        | "path"
                        | "version"
                        | "package_source"
                        | "workspace_member"
                        | "capture_scope"
                        | "language"
                        | "body_status"
                        | "package_role"
                )
            });
            GitPeerNode {
                file: peer.file(&node),
                node,
            }
        })
        .collect();
    let current_edges = current
        .edges
        .iter()
        .filter(|&&pair| !same_edge(current, peer, pair))
        .map(|&pair| edge_delta(pair, true))
        .collect();
    let peer_edges = peer
        .edges
        .iter()
        .filter_map(|&pair| {
            let changed = !same_edge(peer, current, pair);
            (changed || peer_changes.contains(pair.0) || peer_changes.contains(pair.1))
                .then(|| edge_delta(pair, changed))
        })
        .collect();
    GitGraphDelta {
        current_nodes,
        peer_nodes,
        current_edges,
        peer_edges,
    }
}

pub(super) fn write_maps(out: &Path, edits: &[LineEdits], compress: bool) -> Result<()> {
    fn load(out: &Path) -> Result<(GraphJson, ExportManifest)> {
        let graph = output::find_graph(out).context("comparison graph is missing")?;
        Ok((output::read_graph(&graph)?, output::read_export(out)?))
    }
    let base_path = out.join("base");
    let (mut base, mut base_export) = load(&base_path)?;
    let (mut head, mut head_export) = load(out)?;
    let base_revision = Revision::new(&base, &base_export, base.git_comparison.as_ref().unwrap());
    let head_revision = Revision::new(&head, &head_export, head.git_comparison.as_ref().unwrap());
    let base_delta = delta(&base_revision, &head_revision, edits);
    let head_delta = delta(&head_revision, &base_revision, edits);
    fn peer_previews(changes: &GitGraphDelta, peer: &GraphJson) -> BTreeMap<String, String> {
        changes
            .peer_nodes
            .iter()
            .filter_map(|entry| entry.node.source_file.as_ref())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|path| Some((path.clone(), peer.source_previews.get(path)?.clone())))
            .collect()
    }
    base.peer_source_previews = peer_previews(&base_delta, &head);
    head.peer_source_previews = peer_previews(&head_delta, &base);
    for (path, graph, export, changes) in [
        (base_path.as_path(), &mut base, &mut base_export, base_delta),
        (out, &mut head, &mut head_export, head_delta),
    ] {
        let comparison = graph.git_comparison.as_mut().unwrap();
        comparison.delta = Some(changes);
        let title = match comparison.side {
            GitSide::Base => &comparison.base.reference,
            GitSide::Head => &comparison.head.reference,
        }
        .clone();
        output::write_graph_with_title(path, graph, compress, &title)?;
        export.graph.content_fingerprint = content_fingerprint(&serde_json::to_vec(graph)?);
        output::write_export(path, export)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_patch_tracks_changed_lines_on_each_side() {
        let input = b":100644 100644 a b M\0a.rs\0\0diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -5,4 +6,5 @@\n context\n-old\n+new\n+extra\n context\n";
        let (files, edits) = parse(input).unwrap();
        assert_eq!(files[0].before.as_deref(), Some("a.rs"));
        assert!(files[0].patch.as_deref().unwrap().contains("+extra"));
        assert_eq!(edits[0].before, BTreeSet::from([6]));
        assert_eq!(edits[0].after, BTreeSet::from([7, 8]));
    }
}
