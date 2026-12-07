//! Node text extraction: searchable text for indexing, and the identity,
//! anchor, and display-kind views every admission gate reads.

use serde_json::Value;

use crate::graph::NodeType;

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
    let mut parts = Vec::new();
    for key in [
        "label",
        "name",
        "aliases",
        "alias",
        "path",
        "document_id",
        "revision_id",
    ] {
        match node.get(key) {
            Some(Value::String(s)) if !s.is_empty() => parts.push(s.clone()),
            Some(Value::Array(values)) => parts.extend(
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            ),
            _ => {}
        }
    }
    parts.join(" ")
}

pub(super) fn node_anchor_text(node: &Value) -> String {
    let mut parts = Vec::new();
    for key in ["label", "name", "aliases", "alias"] {
        match node.get(key) {
            Some(Value::String(s)) if !s.is_empty() => parts.push(s.clone()),
            Some(Value::Array(values)) => parts.extend(
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            ),
            _ => {}
        }
    }
    parts.join(" ")
}
