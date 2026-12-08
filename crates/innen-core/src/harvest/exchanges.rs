//! Exchange-node backfill: the recall bridge from an agent's question to the
//! archived conversation.
//!
//! The layered archive preserves every user intent (the L1 pages carry them
//! verbatim, with line numbers), but the graph nodes for a session carried
//! only its id — so an agent asking "那個 PWA 白畫面的問題" could not recall
//! the session at all (measured 2026-12-08: the real intent returned 1/7
//! term matches on unrelated nodes). The exchange node is the bridge: one
//! node per user intent, carrying the intent verbatim, the assistant's
//! conclusion, and a pointer to the L1 page — `node_searchable_text`
//! already indexes `intent`, so the retrieval side needs no change.

use std::path::Path;

use serde_json::{json, Value};

use crate::journal::Journal;

/// The intent is the recall key; 2,000 chars is far beyond any phrasing an
/// agent would query with, and caps the pasted-payload user messages (one
/// archived session had 5 MB "user" records).
const INTENT_CAP_CHARS: usize = 2000;
/// The assistant conclusion carried on the node; the full answer stays in
/// the L1 page behind the pointer.
const RESPONSE_CAP_CHARS: usize = 1500;
const LABEL_CAP_CHARS: usize = 80;

#[derive(Debug, serde::Serialize)]
pub struct ExchangeReport {
    pub sessions_scanned: u64,
    pub exchanges_journaled: u64,
    pub edges_journaled: u64,
    pub skipped_pages: u64,
    pub noise_neutralized: u64,
}

struct Exchange {
    intent: String,
    intent_line: i64,
    response: String,
    line_start: i64,
    line_end: i64,
    records: usize,
}

/// Harness/system boilerplate that lands in the transcript as a "user"
/// record but is not a human intent. Journaling these as exchange nodes
/// polluted the recall index (measured: 8 of 16 recall failures were such
/// records - local-command caveats, codex internal context, subagent
/// system prompts, background-task notifications, bare continuation
/// commands).
fn is_noise_intent(content: &str) -> bool {
    let trimmed = content.trim();
    let lower_prefix = trimmed.get(..80).unwrap_or(trimmed).to_lowercase();
    const HARNESS_TAGS: [&str; 6] = [
        "<local-command-caveat>",
        "<codex_internal_context",
        "<background-task-finished>",
        "<system-reminder>",
        "<task-notification>",
        "<user-memory-input>",
    ];
    if HARNESS_TAGS.iter().any(|tag| lower_prefix.starts_with(tag)) {
        return true;
    }
    // Subagent/system prompts open with an identity assignment.
    if lower_prefix.starts_with("you are a ") || lower_prefix.starts_with("you are an ") {
        return true;
    }
    // Bare continuation commands: no recallable content.
    let bare = trimmed.to_lowercase();
    matches!(
        bare.as_str(),
        "go on"
            | "繼續"
            | "continue"
            | "keep going"
            | "next"
            | "ok"
            | "ok continue"
            | "繼續吧"
            | "請繼續"
            | "continue if you have next steps, or stop"
    )
}

fn cap(s: &str, cap: usize) -> String {
    if s.chars().count() <= cap {
        s.to_string()
    } else {
        s.chars().take(cap).collect()
    }
}

/// Fold a page's records into exchanges: a user record opens one, the
/// following assistant/tool records belong to it, and the last non-empty
/// assistant content stands as the exchange's conclusion.
fn exchanges_from_records(records: Vec<(i64, String, String)>) -> Vec<Exchange> {
    let mut ordered = records;
    ordered.sort_by_key(|(line, _, _)| *line);
    let mut exchanges: Vec<Exchange> = Vec::new();
    for (line, role, content) in ordered {
        if role == "user" {
            if is_noise_intent(&content) {
                // A harness record is a boundary, not an intent: it closes
                // the current exchange and swallows its own answer.
                continue;
            }
            if let Some(open) = exchanges.last_mut() {
                if open.intent.is_empty() {
                    exchanges.pop(); // never opened with an intent: drop
                }
            }
            exchanges.push(Exchange {
                intent: content,
                intent_line: line,
                response: String::new(),
                line_start: line,
                line_end: line,
                records: 1,
            });
            continue;
        }
        let Some(open) = exchanges.last_mut() else {
            continue; // assistant/tool records before any user intent
        };
        open.records += 1;
        open.line_end = line;
        if role == "assistant" && !content.trim().is_empty() {
            open.response = content; // the last assistant word is the conclusion
        }
    }
    exchanges.retain(|exchange| !exchange.intent.trim().is_empty());
    exchanges
}

fn page_records(path: &Path) -> std::io::Result<Vec<(i64, String, String)>> {
    use std::io::BufRead as _;
    let file = std::fs::File::open(path)?;
    let mut reader = std::io::BufReader::with_capacity(1 << 20, file);
    let mut buf: Vec<u8> = Vec::with_capacity(1 << 16);
    let mut records = Vec::new();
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
    Ok(records)
}

/// The shared journaling core: one exchange node per user intent, plus a
/// `belongs_to` edge back to the session's conversation node. The sweep
/// calls it with the in-memory layered records at compaction time (new
/// sessions get their recall bridge immediately); the backfill reads the
/// existing L1 pages into the same shape. Deterministic payloads (no
/// timestamps) make re-runs converge to the same event ids.
pub fn journal_exchanges(
    append: &mut dyn FnMut(&str, &Value) -> Result<(), String>,
    source: &str,
    session_id: &str,
    records: &[(i64, String, String)],
    page_pointer: &str,
) -> Result<(u64, u64), String> {
    let conversation_id = format!("conversation:{source}:{session_id}");
    let mut exchanges_journaled = 0u64;
    let mut edges_journaled = 0u64;
    for exchange in exchanges_from_records(records.to_vec()) {
        let intent = cap(&exchange.intent, INTENT_CAP_CHARS);
        let response = cap(&exchange.response, RESPONSE_CAP_CHARS);
        let node_id = format!("exchange:{source}:{session_id}:{}", exchange.intent_line);
        let payload = json!({
            "id": node_id,
            "type": "exchange",
            "label": cap(&intent, LABEL_CAP_CHARS),
            "intent": intent,
            "body": response,
            "path": page_pointer,
            "session_id": session_id,
            "source": source,
            "line_start": exchange.line_start,
            "line_end": exchange.line_end,
            "records": exchange.records,
        });
        append("node.upsert", &payload)?;
        exchanges_journaled += 1;
        let edge = json!({
            "from": node_id,
            "type": "belongs_to",
            "to": conversation_id,
        });
        append("edge.assert", &edge)?;
        edges_journaled += 1;
    }
    Ok((exchanges_journaled, edges_journaled))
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
            let records = match page_records(&page_path) {
                Ok(records) => records,
                Err(_) => {
                    report.skipped_pages += 1;
                    continue;
                }
            };
            if records.is_empty() {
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
    let entries = journal.read_all().map_err(|e| e.to_string())?;
    for entry in &entries {
        if entry.op != "node.upsert" {
            continue;
        }
        let payload = &entry.payload;
        if payload.get("type").and_then(Value::as_str) != Some("exchange") {
            continue;
        }
        let Some(intent) = payload.get("intent").and_then(Value::as_str) else {
            continue;
        };
        if !is_noise_intent(intent) {
            continue;
        }
        let Some(id) = payload.get("id").and_then(Value::as_str) else {
            continue;
        };
        if payload.get("label").and_then(Value::as_str) == Some("[noise]") {
            continue; // already neutralized
        }
        let mut marked = payload.clone();
        marked["label"] = json!("[noise]");
        marked["intent"] = json!("");
        marked["body"] = json!("");
        journal
            .append("node.upsert", &marked)
            .map_err(|e| format!("append noise marker for {id}: {e}"))?;
        report.noise_neutralized += 1;
    }
    Ok(report)
}
