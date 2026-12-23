//! Journal replay that never holds the journal.
//!
//! Every reader used to load all events, copy them and fold the copy: about
//! six times the journal's size in memory, per process. Readers run
//! concurrently (six at once took an 8 GB host down on 2026-12-23), so a
//! replay folds one line at a time and keeps only the fields its caller reads.

use std::collections::HashMap;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::path::Path;

use serde_json::Value;

use super::materialize::{Folder, Materialized};
use crate::journal::{for_each_line, journal_file, JournalEntry};

/// The node fields a replay keeps. `id` is always kept.
#[derive(Debug, Clone, Copy)]
pub enum Fields<'a> {
    All,
    Only(&'a [&'a str]),
}

impl Fields<'_> {
    pub(super) fn keeps(&self, key: &str) -> bool {
        match self {
            Fields::All => true,
            Fields::Only(keys) => key == "id" || keys.contains(&key),
        }
    }
}

/// Fold the journal into a graph. Lines that do not parse are skipped and a
/// missing journal is an empty graph. Takes no lock and changes nothing.
pub fn replay(
    root: &Path,
    fields: Fields<'_>,
    as_of: Option<&str>,
    include_expired: bool,
) -> io::Result<Materialized> {
    let mut folder = Folder::new(fields);
    for_each_line(root, |line| {
        if let Ok(entry) = serde_json::from_slice::<JournalEntry>(line.bytes) {
            folder.apply(&entry.op, &entry.payload, Some(&entry.observed_utc));
        }
        Ok::<(), io::Error>(())
    })?;
    Ok(folder.finish(as_of, include_expired))
}

/// Where each node's events are in the journal, so full nodes are read one at
/// a time instead of all being held.
pub struct NodeLog {
    file: Option<std::fs::File>,
    lines: HashMap<String, Vec<(u64, u32)>>,
}

impl NodeLog {
    /// The node as a full replay would build it.
    pub fn node(&self, id: &str) -> io::Result<Option<Value>> {
        let (Some(file), Some(lines)) = (&self.file, self.lines.get(id)) else {
            return Ok(None);
        };
        let mut folder = Folder::new(Fields::All);
        for (offset, length) in lines {
            let mut bytes = vec![0; *length as usize];
            file.read_exact_at(&mut bytes, *offset)?;
            let entry: JournalEntry = serde_json::from_slice(&bytes)?;
            folder.apply(&entry.op, &entry.payload, Some(&entry.observed_utc));
        }
        Ok(folder.finish(None, true).nodes.remove(id))
    }

    /// Every node id, sorted.
    pub fn ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = self.lines.keys().map(String::as_str).collect();
        ids.sort_unstable();
        ids
    }
}

/// [`replay`] plus the [`NodeLog`] of the same journal state.
pub fn replay_with_log(
    root: &Path,
    fields: Fields<'_>,
    as_of: Option<&str>,
    include_expired: bool,
) -> io::Result<(Materialized, NodeLog)> {
    // Opened first: a journal replaced meanwhile keeps this file readable.
    let file = match std::fs::File::open(journal_file(root)) {
        Ok(file) => Some(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut folder = Folder::new(fields);
    let mut lines: HashMap<String, Vec<(u64, u32)>> = HashMap::new();
    if let Some(file) = &file {
        crate::journal::for_each_line_in(file.try_clone()?, |line| {
            let Ok(entry) = serde_json::from_slice::<JournalEntry>(line.bytes) else {
                return Ok(());
            };
            folder.apply(&entry.op, &entry.payload, Some(&entry.observed_utc));
            if entry.op == "node.upsert" {
                if let Some(id) = entry.payload.get("id").and_then(Value::as_str) {
                    let length = u32::try_from(line.bytes.len()).map_err(io::Error::other)?;
                    let at = (line.offset, length);
                    match lines.get_mut(id) {
                        Some(known) => known.push(at),
                        None => {
                            lines.insert(id.to_string(), vec![at]);
                        }
                    }
                }
            }
            Ok::<(), io::Error>(())
        })?;
    }
    Ok((
        folder.finish(as_of, include_expired),
        NodeLog { file, lines },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Journal;
    use serde_json::json;

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let journal = Journal::open(dir.path()).expect("journal");
        for (op, payload) in [
            (
                "node.upsert",
                json!({"id": "t:1", "type": "Task", "label": "one", "body": "old"}),
            ),
            (
                "node.upsert",
                json!({"id": "p:1", "type": "Project", "label": "專案"}),
            ),
            (
                "edge.assert",
                json!({"from": "t:1", "to": "p:1", "type": "BELONGS_TO"}),
            ),
            (
                "node.upsert",
                json!({"id": "t:1", "body": "new", "status": "open"}),
            ),
            (
                "edge.assert",
                json!({"from": "p:1", "to": "t:1", "type": "DESCRIBES"}),
            ),
            (
                "edge.retract",
                json!({"from": "p:1", "to": "t:1", "type": "DESCRIBES"}),
            ),
        ] {
            journal.append(op, &payload).expect("append");
        }
        let path = journal_file(dir.path());
        let mut text = std::fs::read_to_string(&path).expect("read");
        text.push_str("\n{\"torn\": \n");
        std::fs::write(&path, text).expect("write");
        dir
    }

    #[test]
    fn a_streamed_replay_equals_a_fold_over_all_events() {
        let dir = fixture();
        let journal = Journal {
            root: dir.path().to_path_buf(),
        };
        let events: Vec<Value> = journal
            .read_all()
            .expect("read all")
            .iter()
            .map(|e| json!({"op": e.op, "payload": e.payload, "observed_utc": e.observed_utc}))
            .collect();
        let expected = crate::graph::materialize(&events, None, true);
        let (graph, log) = replay_with_log(dir.path(), Fields::All, None, true).expect("replay");
        assert_eq!(graph.nodes, expected.nodes);
        assert_eq!(
            format!("{:?}", graph.edges),
            format!("{:?}", expected.edges)
        );
        assert_eq!(log.ids(), ["p:1", "t:1"]);
        for (id, node) in &expected.nodes {
            assert_eq!(log.node(id).expect("read").as_ref(), Some(node));
        }
        assert_eq!(log.node("absent").expect("read"), None);
    }

    #[test]
    fn a_projection_keeps_only_the_named_fields() {
        let dir = fixture();
        let graph =
            replay(dir.path(), Fields::Only(&["type", "status"]), None, true).expect("replay");
        assert_eq!(
            graph.nodes["t:1"],
            json!({"id": "t:1", "type": "Task", "status": "open"})
        );
        assert_eq!(graph.edges.len(), 2);
    }

    #[test]
    fn a_missing_journal_is_an_empty_graph_and_is_not_created() {
        let dir = tempfile::tempdir().expect("tempdir");
        let graph = replay(dir.path(), Fields::All, None, true).expect("replay");
        assert!(graph.nodes.is_empty());
        assert!(!dir.path().join(".innen").exists());
    }
}
