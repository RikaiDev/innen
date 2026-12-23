//! Journal history in order, optionally filtered by a `YYYY[-MM]` prefix.

use std::path::Path;

use crate::journal::JournalEntry;

pub struct TimelineEntry {
    pub observed_utc: String,
    pub op: String,
    pub summary: String,
}

/// Journal order; filter = prefix `YYYY[-MM]`; summary = label or from->to.
pub fn timeline(root: &Path, filter: Option<&str>) -> Vec<TimelineEntry> {
    let mut out = Vec::new();
    // A torn line is skipped; an unreadable journal ends the history early.
    let _ = crate::journal::for_each_line(root, |line| {
        let Ok(e) = serde_json::from_slice::<JournalEntry>(line.bytes) else {
            return Ok(());
        };
        if let Some(f) = filter {
            if !f.is_empty() && !e.observed_utc.starts_with(f) {
                return Ok(());
            }
        }
        let summary = match e.op.as_str() {
            "node.upsert" => e
                .payload
                .get("label")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    e.payload
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_default(),
            "edge.assert" | "edge.retract" => {
                match (
                    e.payload.get("from").and_then(|v| v.as_str()),
                    e.payload.get("to").and_then(|v| v.as_str()),
                ) {
                    (Some(from), Some(to)) => format!("{from}->{to}"),
                    _ => String::new(),
                }
            }
            _ => e
                .payload
                .get("key")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_default(),
        };
        out.push(TimelineEntry {
            observed_utc: e.observed_utc,
            op: e.op,
            summary,
        });
        Ok::<(), std::io::Error>(())
    });
    out
}
