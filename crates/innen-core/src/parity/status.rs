//! Journal counts: materialized nodes, edges, events, and artifacts.

use std::path::Path;

use crate::graph::{Fields, Folder};
use crate::journal::JournalEntry;

pub struct StatusReport {
    pub nodes: u64,
    pub edges: u64,
    pub events: u64,
    pub artifacts: u64,
}

/// Graph and journal counts; artifacts = artifact-type nodes.
pub fn status(root: &Path) -> std::io::Result<StatusReport> {
    let mut events = 0;
    let mut folder = Folder::new(Fields::Only(&["type"]));
    crate::journal::for_each_line(root, |line| {
        if let Ok(entry) = serde_json::from_slice::<JournalEntry>(line.bytes) {
            events += 1;
            folder.apply(&entry.op, &entry.payload, Some(&entry.observed_utc));
        }
        Ok::<(), std::io::Error>(())
    })?;
    let graph = folder.finish(None, true);
    let artifacts = graph
        .nodes
        .values()
        .filter(|n| {
            n.get("type")
                .and_then(|v| v.as_str())
                .is_some_and(|t| t.eq_ignore_ascii_case("artifact"))
        })
        .count() as u64;
    Ok(StatusReport {
        nodes: graph.nodes.len() as u64,
        edges: graph.edges.len() as u64,
        events,
        artifacts,
    })
}
