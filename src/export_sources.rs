//! Source-content observations used to qualify exported artifact provenance.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

use build_graph::export::{SourceFileDigest, SourceSnapshot, content_fingerprint};
use build_graph::graph::GraphJson;
use camino::Utf8Path;

pub fn capture(
    package_root: &Utf8Path,
    workspace_root: &Utf8Path,
    excludes: &[&Utf8Path],
) -> SourceSnapshot {
    let mut files = Vec::new();
    let mut complete = true;
    for entry in walkdir::WalkDir::new(package_root.as_std_path())
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0
                || ((!entry.file_type().is_dir()
                    || (!entry.file_name().to_string_lossy().starts_with('.')
                        && entry.file_name() != "target"))
                    && !excludes.iter().any(|path| {
                        path.as_std_path() != package_root.as_std_path()
                            && entry.path().starts_with(path.as_std_path())
                    }))
        })
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        if !entry.file_type().is_file() && !entry.file_type().is_symlink() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs")
            && path.file_name().and_then(|name| name.to_str()) != Some("Cargo.toml")
            && path.file_name().and_then(|name| name.to_str()) != Some("Cargo.lock")
        {
            continue;
        }
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        files.push(SourceFileDigest {
            path: path
                .strip_prefix(workspace_root.as_std_path())
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/"),
            content_fingerprint: content_fingerprint(&bytes),
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    // Length-prefixed fields avoid delimiter ambiguity in paths and digests.
    let mut observed = Vec::new();
    for file in &files {
        for value in [&file.path, &file.content_fingerprint] {
            observed.extend_from_slice(&(value.len() as u64).to_le_bytes());
            observed.extend_from_slice(value.as_bytes());
        }
    }
    SourceSnapshot {
        fingerprint: content_fingerprint(&observed),
        files,
        complete,
    }
}

/// Bundle bounded source from the same workspace and content observed during extraction.
pub fn previews(
    graph: &GraphJson,
    workspace_root: &Utf8Path,
    sources: &BTreeMap<String, SourceSnapshot>,
) -> BTreeMap<String, String> {
    const FILE_LIMIT: usize = 256 * 1024;
    const TOTAL_LIMIT: usize = 4 * 1024 * 1024;
    let observed: BTreeMap<_, _> = sources
        .values()
        .flat_map(|source| &source.files)
        .map(|file| (file.path.as_str(), &file.content_fingerprint))
        .collect();
    let paths: BTreeSet<_> = graph
        .nodes
        .iter()
        .filter(|node| node.source_location.is_some())
        .filter_map(|node| node.source_file.as_deref())
        .collect();
    let mut previews = BTreeMap::new();
    let mut remaining = TOTAL_LIMIT;
    let Ok(root) = workspace_root.canonicalize() else {
        return previews;
    };
    for path in paths {
        let relative = Utf8Path::new(path);
        let Some(digest) = observed.get(path) else {
            continue;
        };
        if relative.is_absolute() || relative.extension() != Some("rs") {
            continue;
        }
        let Ok(absolute) = root.join(relative).canonicalize() else {
            continue;
        };
        if !absolute.starts_with(&root) || !absolute.is_file() {
            continue;
        }
        let limit = remaining.min(FILE_LIMIT);
        let Ok(file) = std::fs::File::open(absolute) else {
            continue;
        };
        let mut bytes = Vec::new();
        if file
            .take((limit + 1) as u64)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() > limit
            || content_fingerprint(&bytes) != **digest
        {
            continue;
        }
        if let Ok(text) = String::from_utf8(bytes) {
            remaining -= text.len();
            previews.insert(path.to_owned(), text);
        }
    }
    previews
}

#[cfg(test)]
mod tests {
    use super::*;
    use build_graph::graph::{Graph, Node};
    use std::fs;

    #[test]
    fn previews_keep_only_observed_current_source_with_a_graph_location() {
        let temp = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(temp.path()).unwrap();
        fs::write(root.join("lib.rs"), "fn captured() {}\n").unwrap();
        fs::write(root.join("changed.rs"), "fn old() {}\n").unwrap();
        fs::write(root.join("unreferenced.rs"), "fn unused() {}\n").unwrap();
        fs::write(root.join("large.rs"), vec![b' '; 256 * 1024 + 1]).unwrap();
        let observed = BTreeMap::from([("fixture".into(), capture(root, root, &[]))]);
        fs::write(root.join("changed.rs"), "fn replacement() {}\n").unwrap();
        fs::write(root.join("new.rs"), "fn unobserved() {}\n").unwrap();
        let mut graph = Graph::new();
        for name in ["lib.rs", "changed.rs", "large.rs", "new.rs"] {
            graph.add_node(
                Node::new(name.into(), name, "function").with_source(Some(name.into()), Some(1)),
            );
        }
        assert_eq!(
            previews(&graph.into_doc(), root, &observed),
            BTreeMap::from([("lib.rs".into(), "fn captured() {}\n".into())])
        );
    }
}
