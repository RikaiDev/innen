//! Raw journal history of selected nodes, streamed line by line.
//!
//! The evidence views need the events of a handful of selected nodes. Loading every
//! event to filter them held about 3 GB per query on a 1.3 GB journal, and
//! parallel queries multiplied it (host crash, 2026-12-23). Only the selected
//! nodes' events are kept here.

use std::collections::HashMap;
use std::path::Path;

use serde_json::{json, Value};

use crate::journal::JournalEntry;

/// The journal events of each id, in journal order.
pub(crate) fn node_histories(
    root: &Path,
    ids: &[String],
) -> std::io::Result<HashMap<String, Vec<Value>>> {
    let mut histories: HashMap<String, Vec<Value>> =
        ids.iter().map(|id| (id.clone(), Vec::new())).collect();
    if ids.is_empty() {
        return Ok(histories);
    }
    // Parsing is the cost, so a line is parsed only when it can name an id:
    // literally, or through a JSON `\u` escape.
    let finders: Vec<_> = ids
        .iter()
        .map(|id| {
            let quoted = Value::from(id.as_str()).to_string();
            memchr::memmem::Finder::new(quoted.as_bytes()).into_owned()
        })
        .collect();
    let escape = memchr::memmem::Finder::new(b"\\u");
    let any_escapable = ids.iter().any(|id| !id.is_ascii());

    crate::journal::for_each_line(root, |line| {
        let named = finders
            .iter()
            .any(|finder| finder.find(line.bytes).is_some());
        let may_name = named || (any_escapable && escape.find(line.bytes).is_some());
        if !may_name {
            return Ok(());
        }
        let Ok(entry) = serde_json::from_slice::<JournalEntry>(line.bytes) else {
            return Ok(());
        };
        let fields: &[&str] = match entry.op.as_str() {
            "node.upsert" => &["id"],
            "edge.assert" | "edge.retract" => &["from", "to"],
            _ => return Ok(()),
        };
        let mut named: Vec<&str> = fields
            .iter()
            .filter_map(|field| entry.payload[*field].as_str())
            .collect();
        named.dedup();
        for id in named {
            if let Some(history) = histories.get_mut(id) {
                history.push(json!({
                    "line": line.number,
                    "event": entry.id,
                    "at": entry.observed_utc,
                    "op": entry.op,
                    "payload": entry.payload,
                }));
            }
        }
        Ok::<(), std::io::Error>(())
    })?;
    Ok(histories)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Journal;

    #[test]
    fn streamed_history_equals_a_full_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let journal = Journal::open(dir.path()).expect("journal");
        for (op, payload) in [
            (
                "node.upsert",
                json!({"id": "t:1", "type": "Task", "label": "one"}),
            ),
            (
                "node.upsert",
                json!({"id": "t:10", "type": "Task", "label": "mentions t:1"}),
            ),
            (
                "node.upsert",
                json!({"id": "wiki:測試", "type": "WikiPage", "label": "頁"}),
            ),
            (
                "edge.assert",
                json!({"from": "t:1", "to": "wiki:測試", "type": "FOLLOWS_UP"}),
            ),
            (
                "edge.assert",
                json!({"from": "t:10", "to": "t:10", "type": "FOLLOWS_UP"}),
            ),
            (
                "node.upsert",
                json!({"id": "t:1", "type": "Task", "label": "one, revised"}),
            ),
        ] {
            journal.append(op, &payload).expect("append");
        }
        // A line whose id is written with JSON escapes names the same node.
        let path = dir.path().join(".innen/journal.jsonl");
        let mut text = std::fs::read_to_string(&path).expect("read");
        text.push_str(
            "{\"id\":\"e7\",\"observed_utc\":\"2026-01-01T00:00:00Z\",\"op\":\"node.upsert\",\
             \"payload\":{\"id\":\"wiki:\\u6e2c\\u8a66\",\"type\":\"WikiPage\"}}\n",
        );
        std::fs::write(&path, text).expect("write");

        let ids: Vec<String> = ["t:1", "t:10", "wiki:測試", "absent"]
            .map(String::from)
            .to_vec();
        let histories = node_histories(dir.path(), &ids).expect("histories");
        let entries = journal.read_all().expect("read all");
        for id in &ids {
            let expected: Vec<usize> = entries
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    let is = |field: &str| e.payload[field] == json!(id);
                    (e.op == "node.upsert" && is("id"))
                        || (e.op.starts_with("edge.") && (is("from") || is("to")))
                })
                .map(|(index, _)| index + 1)
                .collect();
            let lines: Vec<usize> = histories[id]
                .iter()
                .map(|event| event["line"].as_u64().expect("line") as usize)
                .collect();
            assert_eq!(lines, expected, "{id}");
        }
        assert_eq!(histories["wiki:測試"].len(), 3);
        assert_eq!(histories["t:1"][2]["payload"]["label"], "one, revised");
    }
}
