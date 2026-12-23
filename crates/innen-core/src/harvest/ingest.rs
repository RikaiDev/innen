//! Applying the harvest tap: append clean files, report credential hits.
//!
//! Selection lives in the parent module and is shared with `check`, so a dry
//! run can never disagree with the run it previews. This module owns only the
//! append side and what a skipped file reports.

use std::path::Path;

use crate::config::Config;
use crate::credentials::credential_preview;
use serde_json::Value;

use super::report::{IngestReport, Skipped};
use super::scan::{advance, event_for_file, unconsumed};
use super::tap::TAP_ID;

/// Append one `node.upsert` per clean file, skip credential hits
/// (reported, never appended), then record every consumed name —
/// added and skipped alike, so a credential hit is not retried forever
/// and a clean file is never skipped by a shifted cursor.
pub fn run(root: &Path, config: &Config) -> IngestReport {
    let (pending, state) = unconsumed(root, config);
    let total = pending.len();
    if total == 0 {
        return IngestReport {
            added: 0,
            skipped: Vec::new(),
        };
    }
    let Ok(journal) = crate::journal::Journal::open(root) else {
        return IngestReport {
            added: 0,
            skipped: Vec::new(),
        };
    };
    let inbox = root.join(&config.inbox_path);
    let mut added: u64 = 0;
    let mut skipped = Vec::new();
    let mut processed: Vec<String> = Vec::with_capacity(total);
    for rel in &pending {
        let bytes = match std::fs::read(inbox.join(rel)) {
            Ok(b) => b,
            Err(_) => continue,
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let hits = crate::credentials::scan_credentials(&text);
        if let Some(pattern) = hits.first() {
            skipped.push(Skipped {
                path: rel.clone(),
                pattern: pattern.to_string(),
                preview: credential_preview(&text, pattern),
            });
            processed.push(rel.clone());
            continue;
        }
        let event = event_for_file(rel, &bytes, &text);
        match journal.append(&event.op, &event.payload) {
            Ok(_) => {
                added += 1;
                processed.push(rel.clone());
            }
            Err(_) => break,
        }
    }
    if !processed.is_empty() {
        let cursor = advance(&state, &processed);
        let _ = crate::tap::store_cursor(root, TAP_ID, &cursor);
    }
    IngestReport { added, skipped }
}

/// The report of one slim pass: how many Artifact nodes were re-journaled
/// with capped bodies, and the payload bytes before and after.
#[derive(Debug, serde::Serialize)]
pub struct SlimReport {
    pub slimmed: u64,
    pub payload_bytes_before: u64,
    pub payload_bytes_after: u64,
}

/// Re-journal capped bodies for Artifact nodes whose journaled body exceeds
/// [`super::scan::BODY_CAP_CHARS`]. The journal is append-only: the slim
/// upserts ride the same last-write-wins fold the graph already applies, so
/// the derived index slims on the next `innen index rebuild` while history
/// keeps the fat originals. Idempotent — an already-capped body is skipped.
pub fn slim_artifact_bodies(root: &Path) -> Result<SlimReport, String> {
    let journal = crate::journal::Journal::open(root).map_err(|e| e.to_string())?;
    let artifact_type = crate::graph::NodeType::Artifact.to_string();
    let mut report = SlimReport {
        slimmed: 0,
        payload_bytes_before: 0,
        payload_bytes_after: 0,
    };
    // Last upsert per id: the graph folds the same way, so a slim pass sees
    // exactly the nodes a query would — and an already-capped node is
    // naturally skipped, making the pass idempotent.
    // Only the nodes that need slimming are held.
    let mut latest: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
    crate::journal::for_each_line(root, |line| {
        let Ok(entry) = serde_json::from_slice::<crate::journal::JournalEntry>(line.bytes) else {
            return Ok(());
        };
        if entry.op != "node.upsert"
            || entry.payload.get("type").and_then(Value::as_str) != Some(artifact_type.as_str())
        {
            return Ok(());
        }
        let Some(id) = entry.payload.get("id").and_then(Value::as_str) else {
            return Ok(());
        };
        let fat = entry
            .payload
            .get("body")
            .and_then(Value::as_str)
            .is_some_and(|body| body.chars().count() > super::scan::BODY_CAP_CHARS);
        if fat {
            latest.insert(id.to_string(), entry.payload);
        } else {
            latest.remove(id);
        }
        Ok::<(), std::io::Error>(())
    })
    .map_err(|e| e.to_string())?;
    for (id, payload) in latest {
        let Some(body) = payload.get("body").and_then(Value::as_str) else {
            continue;
        };
        let (head, _) = super::scan::capped_body(body);
        let mut slim = payload.clone();
        slim["body"] = serde_json::Value::String(head);
        slim["body_truncated"] = serde_json::Value::Bool(true);
        report.payload_bytes_before += payload.to_string().len() as u64;
        report.payload_bytes_after += slim.to_string().len() as u64;
        report.slimmed += 1;
        journal
            .append("node.upsert", &slim)
            .map_err(|e| format!("append slim upsert for {id}: {e}"))?;
    }
    Ok(report)
}

#[cfg(test)]
mod slim_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn slim_caps_fat_artifact_bodies_is_idempotent_and_spares_small_nodes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let journal = crate::journal::Journal::open(dir.path()).expect("journal");
        journal
            .append(
                "node.upsert",
                &json!({
                    "id": "source:abc", "type": "Artifact", "label": "big.txt",
                    "body": "x".repeat(10_000), "path": "00-inbox/big.txt"
                }),
            )
            .expect("append fat");
        journal
            .append(
                "node.upsert",
                &json!({"id": "source:small", "type": "Artifact", "label": "small.txt", "body": "tiny"}),
            )
            .expect("append small");

        let report = slim_artifact_bodies(dir.path()).expect("slim");
        assert_eq!(report.slimmed, 1, "only the fat artifact: {report:?}");

        let events = journal.read_all().expect("reread");
        let last_fat = events
            .iter()
            .rev()
            .find(|e| e.payload.get("id").and_then(Value::as_str) == Some("source:abc"))
            .expect("slim upsert appended");
        assert_eq!(last_fat.payload["body_truncated"], json!(true));
        assert!(
            last_fat.payload["body"].as_str().unwrap().chars().count()
                <= super::super::scan::BODY_CAP_CHARS
        );

        let second = slim_artifact_bodies(dir.path()).expect("second pass");
        assert_eq!(second.slimmed, 0, "already-capped bodies are skipped");
    }
}
