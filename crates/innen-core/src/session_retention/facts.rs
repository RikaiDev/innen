//! What the shared stores say about every session, read in bulk.

use super::activity::{shared_store_db, SHARED_STORE_ACTIVE_WINDOW_MS};
use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

/// Per-store liveness facts, read in ONE pass per store.
///
/// The per-session shape opened the store and ran two to three statements for
/// every candidate: 5,000 sessions × 3 statements on a cold 4 GB page cache is
/// minutes of random reads (measured 2026-12-15: the sweep sat in state U with
/// no progress and the machine swapped). The same facts are three grouped
/// queries.
#[derive(Default)]
pub(super) struct SharedFacts {
    stores: std::collections::HashMap<(Source, std::path::PathBuf), StoreFacts>,
}

#[derive(Default)]
struct StoreFacts {
    last_write: std::collections::HashMap<String, i64>,
    live: std::collections::HashSet<String>,
    messages: std::collections::HashMap<String, i64>,
    /// Content bytes per session (`sum(length(CAST(data AS BLOB)))` over its message rows),
    /// so a session without an attestation still reports an honest size
    /// without exporting and hashing its whole conversation.
    bytes: std::collections::HashMap<String, i64>,
    /// The session that dispatched each subagent session.
    parent_of: std::collections::HashMap<String, String>,
    /// Parents that this store actually lists a child for. Asking the adapter
    /// whether a session has children is a query per session; 5,000 sessions
    /// had seven parents between them.
    with_children: std::collections::HashSet<String>,
    /// Ids the store itself lists as sessions.
    known: std::collections::HashSet<String>,
    /// The bulk reads succeeded; a false here means "ask the store directly",
    /// never "this session is idle".
    read_ok: bool,
    messages_read: bool,
    /// The template each single-prompt session opens with.
    openings: std::collections::HashMap<String, String>,
    /// Templates sent to many sessions, here or in what earlier sweeps removed.
    templates: std::collections::HashSet<String>,
}

impl SharedFacts {
    pub(super) fn build(candidates: &[Candidate]) -> Self {
        let mut stores: std::collections::HashMap<(Source, std::path::PathBuf), StoreFacts> =
            std::collections::HashMap::new();
        for candidate in candidates {
            let Some(db) = shared_store_db(candidate) else {
                continue;
            };
            let key = (candidate.source, db.clone());
            if stores.contains_key(&key) {
                continue;
            }
            stores.insert(key, StoreFacts::read(candidate.source, &db));
        }
        Self { stores }
    }

    fn of(&self, candidate: &Candidate) -> Option<&StoreFacts> {
        let db = shared_store_db(candidate)?;
        self.stores.get(&(candidate.source, db))
    }

    /// `None` means the bulk read cannot answer for this session; the caller
    /// then asks the store directly and keeps its error handling.
    pub(super) fn activity(&self, candidate: &Candidate, now_ms: i64) -> Option<Activity> {
        let facts = self.of(candidate)?;
        if !facts.read_ok {
            return None;
        }
        if facts.live.contains(&candidate.id) {
            return Some(Activity::Active);
        }
        match facts.last_write.get(&candidate.id) {
            Some(updated) if now_ms - updated < SHARED_STORE_ACTIVE_WINDOW_MS => {
                Some(Activity::Active)
            }
            // A store that lists the session but records no write timestamp:
            // the per-session path also saw no timestamp and called it idle.
            _ => Some(Activity::Idle),
        }
    }

    /// Content bytes for a session whose bundle was never attested. The
    /// digest is not needed when there is nothing to compare it against, and
    /// computing it meant exporting every opencode conversation on every pass.
    pub(super) fn session_bytes(&self, candidate: &Candidate) -> Option<u64> {
        let facts = self.of(candidate)?;
        facts.bytes.get(&candidate.id).map(|bytes| *bytes as u64)
    }

    /// Whether the store lists any session whose parent is this one. `None`
    /// means the bulk read cannot answer, so the adapter must be asked.
    pub(super) fn has_children(&self, candidate: &Candidate) -> Option<bool> {
        let facts = self.of(candidate)?;
        if !facts.read_ok || !facts.known.contains(&candidate.id) {
            return None;
        }
        Some(facts.with_children.contains(&candidate.id))
    }

    /// The store lists the session and holds nothing said in it.
    pub(super) fn is_empty(&self, candidate: &Candidate) -> bool {
        self.of(candidate).is_some_and(|facts| {
            candidate.source == Source::Opencode
                && facts.read_ok
                && facts.messages_read
                && facts.known.contains(&candidate.id)
                && facts.messages.get(&candidate.id).copied().unwrap_or(0) == 0
        })
    }

    pub(super) fn parent_of(&self, candidate: &Candidate) -> Option<String> {
        self.of(candidate)
            .and_then(|facts| facts.parent_of.get(&candidate.id).cloned())
            .or_else(|| candidate.parent_id.clone())
    }

    /// The fingerprint of the repeated template a session opens with.
    pub(super) fn template(&self, candidate: &Candidate) -> Option<&str> {
        let facts = self.of(candidate)?;
        let opening = facts.openings.get(&candidate.id)?;
        facts
            .templates
            .contains(opening)
            .then_some(opening.as_str())
    }

    /// Purging most runs of a template must not turn the rest into
    /// conversations, so the templates of earlier sweeps still count.
    pub(super) fn remember_templates(&mut self, templates: &std::collections::HashSet<String>) {
        for facts in self.stores.values_mut() {
            facts.templates.extend(templates.iter().cloned());
        }
    }

    pub(super) fn dispatch(&self, candidate: &Candidate) -> Option<bool> {
        let facts = self.of(candidate)?;
        if !facts.read_ok || !facts.known.contains(&candidate.id) {
            return None;
        }
        let child = facts.parent_of.contains_key(&candidate.id);
        match candidate.source {
            Source::Opencode => {
                if !facts.messages_read {
                    return None;
                }
                Some(
                    child
                        || self.is_empty(candidate)
                        || facts
                            .openings
                            .get(&candidate.id)
                            .is_some_and(|opening| facts.templates.contains(opening)),
                )
            }
            Source::Kilo => Some(child),
            _ => None,
        }
    }
}

impl StoreFacts {
    fn read(source: Source, db: &Path) -> Self {
        let mut facts = StoreFacts::default();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0);
        let mut ok = true;
        let mut absorb_sessions = |table: &str, ok: &mut bool| {
            let sql =
                format!("SELECT json_object('id',id,'t',time_updated,'p',parent_id) FROM {table}");
            match crate::conversation::sources::sqlite(db, &sql) {
                Ok(rows) => {
                    for row in rows {
                        let Some(id) = row.get("id").and_then(serde_json::Value::as_str) else {
                            continue;
                        };
                        facts.known.insert(id.to_string());
                        if let Some(t) = row.get("t").and_then(serde_json::Value::as_i64) {
                            facts
                                .last_write
                                .entry(id.to_string())
                                .and_modify(|prev| *prev = (*prev).max(t))
                                .or_insert(t);
                        }
                        if let Some(parent) = row.get("p").and_then(serde_json::Value::as_str) {
                            if !parent.is_empty() {
                                facts.parent_of.insert(id.to_string(), parent.to_string());
                                facts.with_children.insert(parent.to_string());
                            }
                        }
                    }
                }
                // A generation table that never existed in this store is not
                // a failure: v1 and v2 coexist by design.
                Err(error) if error.to_string().contains("no such table") => {}
                Err(_) => *ok = false,
            }
        };
        match source {
            Source::Opencode => {
                absorb_sessions("session_v2", &mut ok);
                absorb_sessions("session", &mut ok);
                // An `idle` row marks a turn boundary and says nothing: a
                // session that holds only those is empty.
                let mut read_messages = |table: &str, count: &str| -> bool {
                    let sql = format!(
                        "SELECT json_object('id',session_id,'n',{count},'b',sum(length(CAST(data AS BLOB)))) FROM {table} GROUP BY session_id"
                    );
                    match crate::conversation::sources::sqlite(db, &sql) {
                        Ok(rows) => {
                            for row in rows {
                                let (Some(id), Some(n)) = (
                                    row.get("id").and_then(serde_json::Value::as_str),
                                    row.get("n").and_then(serde_json::Value::as_i64),
                                ) else {
                                    continue;
                                };
                                facts
                                    .messages
                                    .entry(id.to_string())
                                    .and_modify(|prev| *prev = (*prev).max(n))
                                    .or_insert(n);
                                if let Some(bytes) =
                                    row.get("b").and_then(serde_json::Value::as_i64)
                                {
                                    facts
                                        .bytes
                                        .entry(id.to_string())
                                        .and_modify(|prev| *prev = (*prev).max(bytes))
                                        .or_insert(bytes);
                                }
                            }
                            true
                        }
                        Err(error) if error.to_string().contains("no such table") => false,
                        Err(_) => false,
                    }
                };
                let spine = read_messages("session_message", "sum(type <> 'idle')");
                let legacy = read_messages("message", "count(*)");
                facts.messages_read = spine || legacy;
                (facts.openings, facts.templates) = single_prompt_templates(db);
            }
            Source::Kilo => {
                absorb_sessions("session", &mut ok);
                let sql = "SELECT json_object('id',session_id,'b',sum(length(CAST(data AS BLOB)))) FROM message GROUP BY session_id";
                if let Ok(rows) = crate::conversation::sources::sqlite(db, sql) {
                    for row in rows {
                        let (Some(id), Some(bytes)) = (
                            row.get("id").and_then(serde_json::Value::as_str),
                            row.get("b").and_then(serde_json::Value::as_i64),
                        ) else {
                            continue;
                        };
                        facts.bytes.insert(id.to_string(), bytes);
                    }
                }
            }
            Source::Mcode => {
                let sql = "SELECT json_object('id',session_id,'t',updated_at_ms) FROM local_runtime_sessions";
                match crate::conversation::sources::sqlite(db, sql) {
                    Ok(rows) => {
                        for row in rows {
                            let Some(id) = row.get("id").and_then(serde_json::Value::as_str) else {
                                continue;
                            };
                            facts.known.insert(id.to_string());
                            if let Some(t) = row.get("t").and_then(serde_json::Value::as_i64) {
                                facts.last_write.insert(id.to_string(), t);
                            }
                        }
                    }
                    Err(error) if error.to_string().contains("no such table") => {}
                    Err(_) => ok = false,
                }
                let sql = format!(
                    "SELECT json_object('id',session_id) FROM local_runtime_session_locks WHERE expires_at_ms > {now_ms}"
                );
                match crate::conversation::sources::sqlite(db, &sql) {
                    Ok(rows) => {
                        for row in rows {
                            if let Some(id) = row.get("id").and_then(serde_json::Value::as_str) {
                                facts.live.insert(id.to_string());
                            }
                        }
                    }
                    Err(error) if error.to_string().contains("no such table") => {}
                    Err(_) => ok = false,
                }
            }
            _ => ok = false,
        }
        facts.read_ok = ok;
        facts
    }
}

/// The opening of every session holding exactly one user prompt, and the
/// openings that recur across the store. Openings are fingerprints: they are
/// journaled, and the prompt itself has no business there. An unreadable store
/// yields none: a session is then kept, not purged.
fn single_prompt_templates(
    db: &Path,
) -> (
    std::collections::HashMap<String, String>,
    std::collections::HashSet<String>,
) {
    let sql = "SELECT json_object('id',session_id,'n',n,'t',t) FROM (\
               SELECT session_id, count(*) AS n, min(seq), \
               substr(json_extract(data,'$.text'),1,400) AS t \
               FROM session_message WHERE type='user' GROUP BY session_id)";
    let Ok(rows) = crate::conversation::sources::sqlite(db, sql) else {
        return Default::default();
    };
    let mut openings: std::collections::HashMap<String, String> = Default::default();
    let mut counts: std::collections::HashMap<String, usize> = Default::default();
    for row in rows {
        let (Some(id), Some(1), Some(text)) = (
            row.get("id").and_then(serde_json::Value::as_str),
            row.get("n").and_then(serde_json::Value::as_i64),
            row.get("t").and_then(serde_json::Value::as_str),
        ) else {
            continue;
        };
        let opening = super::value::prompt_opening(text);
        if !opening.is_empty() {
            let fingerprint = crate::ids::sha256_hex(opening.as_bytes())[..16].to_string();
            *counts.entry(fingerprint.clone()).or_default() += 1;
            openings.insert(id.to_string(), fingerprint);
        }
    }
    let templates = counts
        .into_iter()
        .filter(|(_, count)| *count >= super::value::DISPATCH_TEMPLATE_MIN_SESSIONS)
        .map(|(fingerprint, _)| fingerprint)
        .collect();
    (openings, templates)
}
