//! Node text extraction: searchable text for indexing, and the identity,
//! anchor, and display-kind views every admission gate reads.

use serde_json::Value;

use crate::graph::NodeType;

/// The node payloads behind one query, addressed by id. The replay path
/// holds the full materialized map; the persistent path point-reads redb
/// through a memoized [`crate::index::NodeView`] — one API, no full-graph
/// parse on the persistent side.
pub(crate) enum NodeSource<'a> {
    Full(&'a std::collections::HashMap<String, Value>),
    Lazy(&'a crate::index::NodeView),
}

impl NodeSource<'_> {
    /// The node for `id`, or None when this query's graph does not hold it.
    /// The replay path's `&nodes[id]` panics on absence; ranked ids always
    /// come from the same build that serves them, so absence here means a
    /// failed point read — skipping matches the map's absent case.
    pub(crate) fn get(&self, id: &str) -> Option<Value> {
        match self {
            NodeSource::Full(map) => map.get(id).cloned(),
            NodeSource::Lazy(view) => view.get(id).map(|node| (*node).clone()),
        }
    }

    /// Many nodes in one batch: the persistent path serves them from a
    /// single read transaction (the per-id transaction cost dominated the
    /// FTS admission loop — 93 hits at ~7 ms each).
    pub(crate) fn get_many(&self, ids: &[String]) -> std::collections::HashMap<String, Value> {
        match self {
            NodeSource::Full(map) => ids
                .iter()
                .filter_map(|id| map.get(id).cloned().map(|node| (id.clone(), node)))
                .collect(),
            NodeSource::Lazy(view) => view
                .get_many(ids)
                .into_iter()
                .filter_map(|(id, node)| node.map(|node| (id, (*node).clone())))
                .collect(),
        }
    }
}

/// Helper to extract text from a node.
pub(super) fn node_text<'a>(node: &'a Value, key: &str) -> &'a str {
    node.get(key).and_then(|v| v.as_str()).unwrap_or("")
}

/// Extract display kind from node.
pub(super) fn node_kind(node: &Value) -> String {
    match node.get("type").and_then(|v| v.as_str()) {
        Some(s) => s.parse::<NodeType>().unwrap().to_string(),
        None => "Custom".to_string(),
    }
}

/// Helper to concatenate all relevant metadata (label, aliases, summary, body, path)
/// for indexing into Tantivy.
///
/// Delegates to [`crate::index::node_searchable_text`] — the single owner of
/// the searchable-text contract. The copy that lived here drifted from the
/// one `index::build` used (label+body only), so a node findable on the
/// replay path was invisible through the persistent FTS index.
pub fn node_searchable_text(node: &Value) -> String {
    crate::index::node_searchable_text(node)
}

/// Identity-bearing fields used to admit a task candidate. Body text is kept
/// for evidence search, but a generic body term must not make an unrelated
/// node a candidate for a named task.
pub(super) fn node_identity_text(node: &Value) -> String {
    crate::index::node_identity_text(node)
}

pub(super) fn node_anchor_text(node: &Value) -> String {
    crate::index::node_anchor_text(node)
}
