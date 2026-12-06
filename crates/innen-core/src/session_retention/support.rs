//! Primitives shared by every retention module: reading the materialized graph,
//! formatting an io failure, computing the retention cutoff, and measuring hard
//! links left behind by other tools.

use super::*;
use std::io::Write;

/// Hot-session window boundary: anything modified at or after this instant is
/// still inside the retention window.
/// Largest count of *other* hard links among the native files under `targets`,
/// and the bytes of the files that have any. Another tool that hard-links a
/// native store keeps those bytes on disk after this path is deleted.
pub(super) fn hard_links(targets: &[PathBuf]) -> (u64, u64) {
    fn visit(path: &Path, links: &mut u64, bytes: &mut u64) {
        let Ok(metadata) = fs::symlink_metadata(path) else {
            return;
        };
        if metadata.is_dir() {
            for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                visit(&entry.path(), links, bytes);
            }
        } else if metadata.is_file() {
            #[cfg(unix)]
            {
                let others = metadata.nlink().saturating_sub(1);
                if others > 0 {
                    *links = (*links).max(others);
                    *bytes = bytes.saturating_add(metadata.len());
                }
            }
        }
    }
    let (mut links, mut bytes) = (0, 0);
    for target in targets {
        visit(target, &mut links, &mut bytes);
    }
    (links, bytes)
}

/// The parsed journal events, cached against the journal's own state.
///
/// Every query re-read and re-parsed the entire journal (104 MB, ~100k
/// events) before it could materialize anything — minutes per query on a
/// large knowledge base. The journal is append-only, so its parsed events
/// can be cached keyed by the journal's length and mtime: a cache hit skips
/// straight to the parsed events, a changed journal rebuilds the cache.
/// Semantics are unchanged — the caller still materializes per its own
/// `as_of` — only the read and parse are skipped.
pub(crate) fn load_journal_events_cached(root: &Path) -> Result<Vec<Value>, Error> {
    let journal = root.join(".innen").join("journal.jsonl");
    if !journal.is_file() {
        // A fresh knowledge base: no journal, no events. (task_entry checks
        // journal presence itself and reports its own error; the retention
        // paths treat a missing journal as an empty graph.)
        return Ok(Vec::new());
    }
    let meta = fs::metadata(&journal).map_err(|error| io(&journal, error))?;
    let journal_len = meta.len();
    let journal_mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0);

    let innen_dir = root.join(".innen");
    let cache_meta = innen_dir.join("journal-events-cache.meta.json");
    let cache_data = innen_dir.join("journal-events-cache.json");

    if journal_len > 0 {
        if let Ok(meta_text) = fs::read_to_string(&cache_meta) {
            let cache_valid =
                serde_json::from_str::<Value>(&meta_text)
                    .ok()
                    .is_some_and(|stored| {
                        stored.get("journal_len").and_then(Value::as_u64) == Some(journal_len)
                            && stored.get("journal_mtime").and_then(Value::as_u64)
                                == Some(journal_mtime)
                    });
            if cache_valid {
                if let Ok(bytes) = fs::read(&cache_data) {
                    if let Ok(events) = serde_json::from_slice::<Vec<Value>>(&bytes) {
                        return Ok(events);
                    }
                }
            }
        }
    }

    // Cache miss: the authoritative path. Journal::open runs its quarantine
    // scan; read_all parses every line.
    let handle = Journal::open(root).map_err(|error| Error::Journal(error.to_string()))?;
    let events: Vec<Value> = handle
        .read_all()
        .map_err(|error| Error::Journal(error.to_string()))?
        .into_iter()
        .map(|entry| {
            json!({
                "id": entry.id,
                "op": entry.op,
                "payload": entry.payload,
                "observed_utc": entry.observed_utc,
            })
        })
        .collect();

    // Best-effort cache write. Serialize first, then swap the files into
    // place so a partial write is never mistaken for a valid cache.
    if let Ok(data) = serde_json::to_vec(&events) {
        let data_tmp = innen_dir.join("journal-events-cache.json.tmp");
        let meta_tmp = innen_dir.join("journal-events-cache.meta.json.tmp");
        if fs::write(&data_tmp, &data).is_ok()
            && fs::write(
                &meta_tmp,
                json!({"journal_len": journal_len, "journal_mtime": journal_mtime}).to_string(),
            )
            .is_ok()
        {
            let _ = fs::rename(&data_tmp, &cache_data);
            let _ = fs::rename(&meta_tmp, &cache_meta);
        }
    }
    Ok(events)
}

pub(super) fn load_graph(root: &Path) -> Result<crate::graph::Materialized, Error> {
    let journal = Journal::open(root).map_err(|error| Error::Journal(error.to_string()))?;
    let events = journal
        .read_all()
        .map_err(|error| Error::Journal(error.to_string()))?
        .into_iter()
        .map(|entry| json!({"op": entry.op, "payload": entry.payload, "observed_utc": entry.observed_utc}))
        .collect::<Vec<_>>();
    Ok(materialize(&events, None, false))
}

/// The graph of ONE session, filtered from pre-serialized journal events.
/// The full-graph load re-reads and re-materializes the entire journal per
/// candidate — at 104 MB and 325 candidates that was hours of pure I/O (the
/// 2026-12-05 hang). The filter is exact: ids are unique strings, so an event
/// whose serialized form mentions this id belongs to this session (bare id —
/// composite node ids like `compact-transcript:<source>:<id>` embed it
/// unquoted); materialize() applies the same ops it applies to the full
/// stream, so the per-session graph carries exactly the nodes and edges the
/// assessments read.
pub(crate) fn session_graph_from_events(
    events: &[(String, Value)],
    session_id: &str,
) -> crate::graph::Materialized {
    let scoped: Vec<Value> = events
        .iter()
        .filter(|(text, _)| text.contains(session_id))
        .map(|(_, event)| event.clone())
        .collect();
    materialize(&scoped, None, false)
}

/// The journal events with their serialized forms, cached against the
/// journal's own state — the sweep loads this once and filters per candidate.
pub(crate) fn load_journal_events_with_text(root: &Path) -> Result<Vec<(String, Value)>, Error> {
    let events = load_journal_events_cached(root)?;
    Ok(events
        .into_iter()
        .map(|event| {
            let text = serde_json::to_string(&event).unwrap_or_default();
            (text, event)
        })
        .collect())
}

pub(super) fn io(path: &Path, error: impl std::fmt::Display) -> Error {
    Error::Io(path.display().to_string(), error.to_string())
}

/// The journal events appended after `from_offset` (the journal is
/// append-only, so a seek-and-read tail is exact), paired with their
/// serialized forms — the same shape [`load_journal_events_with_text`]
/// returns, so a sweep can fold the delta into its in-memory event list.
pub(crate) fn read_journal_tail(
    root: &Path,
    from_offset: u64,
) -> Result<Vec<(String, Value)>, Error> {
    use std::io::{BufRead, Seek};
    let journal = root.join(".innen").join("journal.jsonl");
    if !journal.is_file() {
        return Ok(Vec::new());
    }
    let mut file = fs::File::open(&journal).map_err(|error| io(&journal, error))?;
    file.seek(std::io::SeekFrom::Start(from_offset))
        .map_err(|error| io(&journal, error))?;
    let mut pairs = Vec::new();
    for line in std::io::BufReader::new(file).lines() {
        let line = line.map_err(|error| io(&journal, error))?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let text = line;
        let event = json!({
            "id": entry.get("id").cloned().unwrap_or(Value::Null),
            "op": entry.get("op").cloned().unwrap_or(Value::Null),
            "payload": entry.get("payload").cloned().unwrap_or(Value::Null),
            "observed_utc": entry.get("observed_utc").cloned().unwrap_or(Value::Null),
        });
        pairs.push((text, event));
    }
    Ok(pairs)
}

/// Record one retrieval into `.innen/query-telemetry.jsonl`: the query, its
/// hits and scores. This file is the training corpus for the JEV-style
/// retrieval verification head (#1) — implicit feedback accumulates here, so
/// the tiny relevance head can eventually be trained from what the owner's
/// own searches actually surfaced and used. Deliberately NOT a journal op:
/// the journal is the knowledge base's provenance ledger with a closed op
/// contract; retrieval telemetry is training data with its own lifecycle.
/// Best effort — an unwritable telemetry file never fails a read.
pub fn record_query_telemetry(root: &Path, query: &str, output: &Value) {
    let dir = root.join(".innen");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("query-telemetry.jsonl");
    let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| io(&path, error))
    else {
        return;
    };
    let hits: Vec<Value> = output
        .get("rows")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    json!({
                        "id": row.get(0),
                        "kind": row.get(1),
                        "label": row.get(2),
                        "score": row.get(3),
                        "status": row.get(4),
                        "why": row.get(5),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let record = json!({
        "observed_utc": observed_utc_now(),
        "user_request": query,
        "view": "task_context_entry",
        "total": output.get("total"),
        "resolution": output.get("resolution"),
        "hits": hits,
    });
    let Ok(mut encoded) = serde_json::to_vec(&record) else {
        return;
    };
    encoded.push(b'\n');
    let _ = file.write_all(&encoded);
}
