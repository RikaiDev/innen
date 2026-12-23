//! The selected candidates, as the two views show them.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde_json::{json, Value};

use super::compress::clip_label;
use super::node_identity::{node_kind, node_text, NodeSource};

/// A ranked candidate: id, score, and why it was admitted.
type Ranked = (String, f64, String);

pub(super) struct Selected<'a> {
    pub nodes: &'a NodeSource<'a>,
    pub shown_label: &'a HashMap<String, String>,
    pub status: &'a BTreeMap<String, String>,
}

impl Selected<'_> {
    /// Complete nodes with the raw journal history (the source of truth) of
    /// the selected nodes only; the journal is streamed, never held.
    pub(super) fn evidence(&self, root: &Path, selected: Vec<Ranked>) -> Result<Value, String> {
        let ids: Vec<String> = selected.iter().map(|(id, _, _)| id.clone()).collect();
        let mut histories: HashMap<_, _> = crate::journal::node_histories(root, &ids)
            .map_err(|e| e.to_string())?
            .into_iter()
            .collect();
        let items = selected.into_iter().map(|(id, score, why)| {
            let node = self.node(&id);
            json!({
                "id": id,
                "kind": node_kind(&node),
                "label": self.label(&id, &node),
                "score": score,
                "status": self.status(&id),
                "why": why,
                "node_sha256": crate::ids::sha256_hex(node.to_string().as_bytes()),
                "node": node,
                "history": histories.remove(&id).unwrap_or_default(),
            })
        });
        Ok(Value::Array(items.collect()))
    }

    pub(super) fn rows(&self, selected: Vec<Ranked>) -> Value {
        let rows = selected.into_iter().map(|(id, score, why)| {
            let node = self.node(&id);
            let label = clip_label(self.label(&id, &node));
            json!([id, node_kind(&node), label, score, self.status(&id), why])
        });
        Value::Array(rows.collect())
    }

    fn node(&self, id: &str) -> Value {
        self.nodes
            .get(id)
            .expect("selected id missing from its own graph")
            .clone()
    }

    fn label<'n>(&'n self, id: &str, node: &'n Value) -> &'n str {
        self.shown_label
            .get(id)
            .map(String::as_str)
            .unwrap_or_else(|| node_text(node, "label"))
    }

    fn status(&self, id: &str) -> &str {
        self.status.get(id).map_or("unknown", String::as_str)
    }
}
