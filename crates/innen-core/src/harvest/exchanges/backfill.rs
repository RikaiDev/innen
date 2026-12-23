//! One-time repair for pages archived before the sweep journaled exchanges
//! itself: read the archive pages back and journal what is missing.

use std::path::Path;

use serde_json::{json, Value};

use super::{is_noise_intent, journal_exchanges};
use crate::journal::Journal;

#[derive(Debug, serde::Serialize)]
pub struct ExchangeReport {
    pub sessions_scanned: u64,
    pub exchanges_journaled: u64,
    pub edges_journaled: u64,
    pub skipped_pages: u64,
    pub noise_neutralized: u64,
}

/// A dialogue record of a page: line, role, content.
type PageRecord = (i64, String, String);

/// The dialogue of a packed archive page; empty when it is something else.
fn packed_records(page: &Value) -> Vec<PageRecord> {
    let Ok(page) = crate::conversation::grammar::decode(page) else {
        return Vec::new();
    };
    page["records"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|record| {
            Some((
                record["line"].as_i64()?,
                record["event"]["role"].as_str()?.to_string(),
                record["event"]["content"].as_str()?.to_string(),
            ))
        })
        .collect()
}

/// A page's dialogue, and whether it is one packed archive page.
fn page_records(path: &Path) -> std::io::Result<(Vec<PageRecord>, bool)> {
    use std::io::BufRead as _;
    let file = std::fs::File::open(path)?;
    let mut reader = std::io::BufReader::with_capacity(1 << 20, file);
    let mut buf: Vec<u8> = Vec::with_capacity(1 << 16);
    let mut records = Vec::new();
    let mut packed = false;
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        while buf.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
            buf.pop();
        }
        if buf.is_empty() {
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if record.get("role").is_none() {
            packed = true;
            records.extend(packed_records(&record));
            continue;
        }
        let line_no = record.get("line").and_then(Value::as_i64).unwrap_or(0);
        let role = record
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let content = record
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if role.is_empty() {
            continue;
        }
        records.push((line_no, role, content));
    }
    Ok((records, packed))
}

/// Walk every compact page under `00-inbox/harvest/compact/<source>/` and
/// journal one exchange node per user intent through the shared core. This
/// is the ONE-TIME backfill for pages archived before the sweep learned to
/// journal exchanges itself.
pub fn backfill(root: &Path) -> Result<ExchangeReport, String> {
    let compact_root = root.join("00-inbox").join("harvest").join("compact");
    let journal = Journal::open(root).map_err(|e| e.to_string())?;
    let mut report = ExchangeReport {
        sessions_scanned: 0,
        exchanges_journaled: 0,
        edges_journaled: 0,
        skipped_pages: 0,
        noise_neutralized: 0,
    };
    let Some(source_dirs) = std::fs::read_dir(&compact_root).ok().map(|entries| {
        entries
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .map(|entry| entry.path())
            .collect::<Vec<_>>()
    }) else {
        return Ok(report);
    };
    // The sweep journals packed pages itself, so one is only read back for a
    // session that has no turn to resume from.
    let mut resumable = std::collections::HashSet::new();
    crate::journal::for_each_line(root, |line| {
        if memchr::memmem::find(line.bytes, b"\"id\":\"exchange:").is_some() {
            if let Ok(entry) = serde_json::from_slice::<crate::journal::JournalEntry>(line.bytes) {
                if let Some((session, _)) = entry.payload["id"]
                    .as_str()
                    .and_then(|id| id.strip_prefix("exchange:"))
                    .and_then(|id| id.rsplit_once(':'))
                {
                    resumable.insert(session.to_string());
                }
            }
        }
        Ok::<(), std::io::Error>(())
    })
    .map_err(|e| e.to_string())?;
    for source_dir in source_dirs {
        let source = source_dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_string();
        let Ok(pages) = std::fs::read_dir(&source_dir) else {
            continue;
        };
        for page in pages.flatten() {
            let page_path = page.path();
            if page_path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(session_id) = page_path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            let (records, packed) = match page_records(&page_path) {
                Ok(page) => page,
                Err(_) => {
                    report.skipped_pages += 1;
                    continue;
                }
            };
            if records.is_empty()
                || (packed && resumable.contains(&format!("{source}:{session_id}")))
            {
                report.skipped_pages += 1;
                continue;
            }
            report.sessions_scanned += 1;
            let page_pointer = page_path
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| page_path.to_string_lossy().to_string());
            let mut append = |op: &str, payload: &Value| {
                journal
                    .append(op, payload)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            };
            let (nodes, edges) =
                journal_exchanges(&mut append, &source, &session_id, &records, &page_pointer)?;
            report.exchanges_journaled += nodes;
            report.edges_journaled += edges;
        }
    }
    // Existing noise exchange nodes: neutralized in place — the label
    // becomes [noise] and the searchable fields empty, so they leave the
    // retrieval space while the journal keeps the record.
    // Collected first: appending while the journal is being read would make
    // the reader see its own writes.
    let mut noise = Vec::new();
    crate::journal::for_each_line(root, |line| {
        let Ok(entry) = serde_json::from_slice::<crate::journal::JournalEntry>(line.bytes) else {
            return Ok(());
        };
        let field = |key: &str| entry.payload.get(key).and_then(Value::as_str);
        if entry.op == "node.upsert"
            && field("type") == Some("exchange")
            && field("intent").is_some_and(is_noise_intent)
            && field("id").is_some()
            && field("label") != Some("[noise]")
            && entry.payload["opening"] != true
        {
            let mut marked = entry.payload;
            marked["label"] = json!("[noise]");
            marked["intent"] = json!("");
            marked["body"] = json!("");
            noise.push(marked);
        }
        Ok::<(), std::io::Error>(())
    })
    .map_err(|e| e.to_string())?;
    for marked in noise {
        journal
            .append("node.upsert", &marked)
            .map_err(|e| format!("append noise marker for {}: {e}", marked["id"]))?;
        report.noise_neutralized += 1;
    }
    Ok(report)
}
