//! Primitives shared by every retention module: reading the materialized graph,
//! formatting an io failure, computing the retention cutoff, and measuring hard
//! links left behind by other tools.

use super::*;
use crate::graph::materialize_stream;
use std::collections::{HashMap, HashSet};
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
    // One read, one parse: the journal's own reader validates the file and
    // hands back the parsed events, so the graph costs no second pass.
    let (_journal, events) =
        Journal::open_with_events(root).map_err(|error| Error::Journal(error.to_string()))?;
    Ok(materialize_stream(events.iter(), None, false))
}

/// The journal's events, indexed by the session they belong to.
///
/// The sweep scoped a session's graph by scanning every journal event's
/// serialized text for the session id: 1.33 GB per session, twice per
/// session (compaction and purge), 42-111 s each (measured 2026-12-16).
/// The index is built once, while the journal is being parsed, and answers
/// "this session's events" with a hash lookup.
///
/// An event belongs to a session when one of the fields `materialize`
/// actually reads names it: the node id (`payload.id`), the edge endpoints
/// (`payload.from` / `payload.to`), or an explicit `payload.session_id`.
/// Every session-scoped id in the journal embeds the session id —
/// `conversation:<source>:<id>`, `knowledge:<kind>:<conversation>:<hash>`,
/// `compact-transcript:<source>:<id>:<hash>`,
/// `session-retention:<source>:<id>:<hash>` — so the index sees the
/// session's graph. The only lines the old text filter caught and this one
/// does not are `Artifact` nodes whose body happens to mention the id (16 of
/// 682 lines over a 9-session sample); the retention assessment never reads
/// them, and the text filter pulled them in only as false positives.
pub(crate) struct SessionEventIndex {
    /// session id -> the journal positions of its events.
    by_session: HashMap<String, Vec<usize>>,
    /// node id -> the journal positions of the events that carry the node.
    by_node_id: HashMap<String, Vec<usize>>,
}

impl SessionEventIndex {
    /// Index the events in one pass. `session_ids` are the sessions the
    /// caller may ask about; ids outside that set are not indexed.
    pub(crate) fn build(events: &[Value], session_ids: &[String]) -> Self {
        let known: HashSet<&str> = session_ids.iter().map(String::as_str).collect();
        // A session id that itself contains `:` cannot be a `:`-separated
        // component, so those ids (none in practice) are matched by
        // substring instead.
        let complex: Vec<&str> = session_ids
            .iter()
            .map(String::as_str)
            .filter(|id| id.contains(':'))
            .collect();
        let mut by_session: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_node_id: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, event) in events.iter().enumerate() {
            let Some(payload) = event.get("payload").and_then(Value::as_object) else {
                continue;
            };
            let mut matched: Vec<&str> = Vec::new();
            if let Some(id) = payload.get("id").and_then(Value::as_str) {
                by_node_id.entry(id.to_string()).or_default().push(index);
                match_sessions(id, &known, &complex, &mut matched);
            }
            for key in ["from", "to"] {
                if let Some(field) = payload.get(key).and_then(Value::as_str) {
                    match_sessions(field, &known, &complex, &mut matched);
                }
            }
            if let Some(session_id) = payload.get("session_id").and_then(Value::as_str) {
                if known.contains(session_id) && !matched.contains(&session_id) {
                    matched.push(session_id);
                }
            }
            for session_id in matched {
                by_session
                    .entry(session_id.to_string())
                    .or_default()
                    .push(index);
            }
        }
        Self {
            by_session,
            by_node_id,
        }
    }

    /// The session's own events, in journal order.
    ///
    /// A retention receipt names the knowledge nodes the session must keep.
    /// Those ids are not always session-scoped, so the events that carry them
    /// are added by id — the assessment checks that each named node still
    /// exists and is still linked to the conversation.
    pub(crate) fn scoped<'a>(&self, session_id: &str, events: &'a [Value]) -> Vec<&'a Value> {
        let Some(own) = self.by_session.get(session_id) else {
            return Vec::new();
        };
        let mut indices: Vec<usize> = own.clone();
        let mut extra: Vec<usize> = Vec::new();
        for &index in own {
            let Some(payload) = events[index].get("payload") else {
                continue;
            };
            let Some(knowledge) = payload.get("knowledge_node_ids").and_then(Value::as_array) else {
                continue;
            };
            for id in knowledge.iter().filter_map(Value::as_str) {
                if let Some(positions) = self.by_node_id.get(id) {
                    extra.extend(positions.iter().copied());
                }
            }
        }
        indices.extend(extra);
        indices.sort_unstable();
        indices.dedup();
        indices.into_iter().map(|index| &events[index]).collect()
    }
}

/// The sessions named by one journal field.
///
/// A session-scoped id embeds the session id as its own `:`-separated
/// component (`conversation:opencode:ses_abc`), so the component lookup is
/// the cheap path: one hash lookup per component, once per journal event.
fn match_sessions<'a>(
    field: &str,
    known: &HashSet<&'a str>,
    complex: &[&'a str],
    matched: &mut Vec<&'a str>,
) {
    for component in field.split(':') {
        if let Some(session_id) = known.get(component) {
            if !matched.contains(session_id) {
                matched.push(session_id);
            }
        }
    }
    for id in complex {
        if field.contains(id) && !matched.contains(id) {
            matched.push(id);
        }
    }
}

/// The graph of ONE session, filtered from the journal's events by the index.
///
/// `appended` holds the events this run just wrote for the session; they are
/// not in the journal snapshot yet, so they are added on top.
pub(crate) fn session_graph_from_index(
    index: &SessionEventIndex,
    events: &[Value],
    appended: &[(String, Value)],
    session_id: &str,
) -> crate::graph::Materialized {
    let scoped = index.scoped(session_id, events);
    let fresh = appended
        .iter()
        .filter(|(text, _)| text.contains(session_id))
        .map(|(_, event)| event);
    materialize_stream(scoped.into_iter().chain(fresh), None, false)
}

pub(super) fn io(path: &Path, error: impl std::fmt::Display) -> Error {
    Error::Io(path.display().to_string(), error.to_string())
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
