use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) enum Activity {
    Idle,
    Active,
    Unknown(String),
}

/// How long a shared-store session's last write keeps counting as "still in
/// progress" without any stronger live signal. The window is deliberately
/// generous: a false "active" only delays a purge, while a false "idle"
/// destroyed live sessions in the 2026-12-05 sweep.
pub(super) const SHARED_STORE_ACTIVE_WINDOW_MS: i64 = 48 * 60 * 60 * 1000;

/// Whether one session is still in progress, before any other gate.
///
/// Shared single-database stores (opencode, kilo, mcode) have no per-session
/// file handle to inspect: every client of every session holds the same store
/// file, so a handle scan cannot tell "this session is being written" from
/// "the tool happens to be running". Their liveness comes from the store's own
/// data instead — an unexpired runtime lease, or a write inside the recency
/// window. Every measurement failure lands on `Unknown`, which the policy
/// turns into a blocker: an unverifiable session is never swept.
pub(super) fn assess_activity(
    candidate: &Candidate,
    targets: &[PathBuf],
    facts: Option<&SharedFacts>,
) -> Activity {
    match candidate.source {
        Source::Opencode | Source::Kilo | Source::Mcode => shared_store_activity(candidate, facts),
        _ => session_activity(targets),
    }
}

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
    /// Sessions that carry a parent id (subagent dispatches).
    children: std::collections::HashSet<String>,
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

    pub(super) fn dispatch(&self, candidate: &Candidate) -> Option<bool> {
        let facts = self.of(candidate)?;
        if !facts.read_ok || !facts.known.contains(&candidate.id) {
            return None;
        }
        let child = facts.children.contains(&candidate.id);
        match candidate.source {
            Source::Opencode => {
                if !facts.messages_read {
                    return None;
                }
                let few = facts.messages.get(&candidate.id).copied().unwrap_or(0)
                    <= super::value::DISPATCH_MAX_MESSAGES;
                Some(child || few)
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
                                facts.children.insert(id.to_string());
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
                let mut read_messages = |table: &str| -> bool {
                    let sql = format!(
                        "SELECT json_object('id',session_id,'n',count(*),'b',sum(length(CAST(data AS BLOB)))) FROM {table} GROUP BY session_id"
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
                let spine = read_messages("session_message");
                let legacy = read_messages("message");
                facts.messages_read = spine || legacy;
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

fn shared_store_activity(candidate: &Candidate, facts: Option<&SharedFacts>) -> Activity {
    let now_ms = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_millis() as i64,
        Err(_) => return Activity::Unknown("system clock is before the unix epoch".into()),
    };
    // Bulk facts first: they answer the same question without one store
    // round-trip per session. The mcode transcript guard still applies to an
    // "idle" verdict, because its row timestamp lags the file.
    if let Some(activity) = facts.and_then(|facts| facts.activity(candidate, now_ms)) {
        match activity {
            Activity::Active => return Activity::Active,
            Activity::Idle if candidate.source != Source::Mcode => return Activity::Idle,
            Activity::Idle => {
                if let Ok(meta) = fs::metadata(&candidate.path) {
                    if let Ok(mtime) = meta.modified() {
                        if let Ok(mtime_ms) = mtime.duration_since(UNIX_EPOCH) {
                            let mtime_ms = mtime_ms.as_millis() as i64;
                            if mtime_ms < now_ms
                                && now_ms - mtime_ms < SHARED_STORE_ACTIVE_WINDOW_MS
                            {
                                return Activity::Active;
                            }
                        }
                    }
                }
                return Activity::Idle;
            }
            Activity::Unknown(_) => {}
        }
    }
    let db = match shared_store_db(candidate) {
        Some(db) => db,
        None => {
            return Activity::Unknown(format!(
                "shared store database not found for {} session {}",
                candidate.source.as_str(),
                candidate.id
            ))
        }
    };
    let id = candidate.id.as_str();
    // Exact signal first: mcode holds an unexpired turn lease per live
    // session, which proves work is happening right now.
    match lease_is_live(&db, id, now_ms) {
        Ok(true) => return Activity::Active,
        Ok(false) => {}
        Err(detail) => return Activity::Unknown(detail),
    }
    // Then recency: a write inside the window means the session may still be
    // in use even though no lease is held between operations.
    match last_write_ms(&db, candidate.source, id) {
        Ok(Some(updated)) if now_ms - updated < SHARED_STORE_ACTIVE_WINDOW_MS => {
            return Activity::Active
        }
        Ok(_) => {}
        Err(detail) => return Activity::Unknown(detail),
    }
    // mcode is the one store whose row timestamp lags its transcript: the
    // runtime appends messages without bumping the row, and a four-day-stale
    // row described a session written today (2026-12-14 sweep destroyed a
    // live session on exactly this lag). For a per-session transcript file
    // the file mtime is the authoritative last-write. Shared-database stores
    // (opencode, kilo) must NOT use this signal: their file mtime is
    // store-wide, so one active session would mark every session live.
    if candidate.source == Source::Mcode {
        if let Ok(meta) = fs::metadata(&candidate.path) {
            if let Ok(mtime) = meta.modified() {
                if let Ok(mtime_ms) = mtime.duration_since(UNIX_EPOCH) {
                    let mtime_ms = mtime_ms.as_millis() as i64;
                    if mtime_ms < now_ms && now_ms - mtime_ms < SHARED_STORE_ACTIVE_WINDOW_MS {
                        return Activity::Active;
                    }
                }
            }
        }
    }
    Activity::Idle
}

/// The shared database file that holds one candidate's rows.
pub(super) fn shared_store_db(candidate: &Candidate) -> Option<PathBuf> {
    match candidate.source {
        Source::Opencode => Some(if candidate.path.is_dir() {
            candidate.path.join("opencode.db")
        } else {
            candidate.path.clone()
        }),
        Source::Kilo => Some(if candidate.path.is_dir() {
            candidate.path.join("kilo.db")
        } else {
            candidate.path.clone()
        }),
        Source::Mcode => candidate.path.ancestors().take(8).find_map(|dir| {
            let nested = dir.join("sqlite").join("runtime-state.sqlite");
            if nested.exists() {
                return Some(nested);
            }
            let direct = dir.join("runtime-state.sqlite");
            direct.exists().then_some(direct)
        }),
        _ => None,
    }
}

/// An unexpired lease on this session proves it is live. mcode-only; other
/// shared stores have no lease table, and a missing table means "no leases".
fn lease_is_live(db: &Path, id: &str, now_ms: i64) -> Result<bool, String> {
    let sql = format!(
        "SELECT json_object('n',count(*)) FROM local_runtime_session_locks \
         WHERE session_id='{id}' AND expires_at_ms > {now_ms}"
    );
    let rows = match crate::conversation::sources::sqlite(db, &sql) {
        Ok(rows) => rows,
        Err(error) => {
            let text = error.to_string();
            if text.contains("no such table") {
                return Ok(false);
            }
            return Err(text);
        }
    };
    let count = rows
        .first()
        .and_then(|row| row.get("n"))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    Ok(count > 0)
}

/// The newest per-session write timestamp the store records, if any. Tables
/// from storage generations absent from this store are skipped; other read
/// failures are errors, never "idle".
fn last_write_ms(db: &Path, source: Source, id: &str) -> Result<Option<i64>, String> {
    let queries: &[&str] = match source {
        Source::Opencode => &[
            "SELECT json_object('t',max(time_updated)) FROM session_v2 WHERE id='{id}'",
            "SELECT json_object('t',max(time_updated)) FROM session WHERE id='{id}'",
        ],
        Source::Kilo => &["SELECT json_object('t',max(time_updated)) FROM session WHERE id='{id}'"],
        Source::Mcode => &[
            "SELECT json_object('t',max(updated_at_ms)) FROM local_runtime_sessions WHERE session_id='{id}'",
        ],
        _ => &[],
    };
    let mut latest: Option<i64> = None;
    for template in queries {
        let sql = template.replace("{id}", id);
        let rows = match crate::conversation::sources::sqlite(db, &sql) {
            Ok(rows) => rows,
            Err(error) => {
                let text = error.to_string();
                if text.contains("no such table") {
                    continue;
                }
                return Err(text);
            }
        };
        if let Some(t) = rows
            .first()
            .and_then(|row| row.get("t"))
            .and_then(serde_json::Value::as_i64)
        {
            latest = Some(latest.map_or(t, |prev| prev.max(t)));
        }
    }
    Ok(latest)
}

#[cfg(target_os = "linux")]
pub(super) fn session_activity(targets: &[PathBuf]) -> Activity {
    if targets.is_empty() {
        // Nothing session-specific to inspect: refusing is the only safe
        // answer. Reporting idle here classified every shared-store session
        // as sweepable in the 2026-12-05 incident.
        return Activity::Unknown("no session-specific liveness target".into());
    }
    let canonical = targets
        .iter()
        .filter_map(|path| path.canonicalize().ok())
        .collect::<Vec<_>>();
    let processes = match fs::read_dir("/proc") {
        Ok(processes) => processes,
        Err(error) => return Activity::Unknown(format!("cannot inspect /proc: {error}")),
    };
    for process in processes.flatten() {
        if !process
            .file_name()
            .to_string_lossy()
            .bytes()
            .all(|byte| byte.is_ascii_digit())
        {
            continue;
        }
        let fds = match fs::read_dir(process.path().join("fd")) {
            Ok(fds) => fds,
            Err(_) => continue,
        };
        for fd in fds.flatten() {
            let Ok(open_path) = fs::read_link(fd.path()) else {
                continue;
            };
            if canonical
                .iter()
                .any(|target| open_path == *target || open_path.starts_with(target))
            {
                return Activity::Active;
            }
        }
    }
    Activity::Idle
}

#[cfg(target_os = "macos")]
pub(super) fn session_activity(targets: &[PathBuf]) -> Activity {
    if targets.is_empty() {
        // Nothing session-specific to inspect. lsof without file arguments
        // lists every open file on the machine, which would report Active for
        // the whole host; reporting idle here classified every shared-store
        // session as sweepable in the 2026-12-05 incident.
        return Activity::Unknown("no session-specific liveness target".into());
    }
    let mut command = Command::new("/usr/sbin/lsof");
    command.arg("-Fn");
    for target in targets {
        command.arg(target);
    }
    match command.output() {
        Ok(output) if output.status.success() && !output.stdout.is_empty() => Activity::Active,
        Ok(output) if output.status.code() == Some(1) && output.stdout.is_empty() => Activity::Idle,
        Ok(output) => Activity::Unknown(format!("lsof exited {}", output.status)),
        Err(error) => Activity::Unknown(format!("lsof failed: {error}")),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn session_activity(_targets: &[PathBuf]) -> Activity {
    Activity::Unknown("open-handle inspection is unsupported on this platform".into())
}

#[cfg(unix)]
pub(super) fn snapshot_target_identities(
    targets: &[PathBuf],
) -> Result<Vec<TargetIdentity>, Error> {
    targets
        .iter()
        .map(|path| {
            let metadata = fs::symlink_metadata(path).map_err(|error| io(path, error))?;
            if metadata.file_type().is_symlink() {
                return Err(Error::Purge(format!(
                    "purge target is a symlink: {}",
                    path.display()
                )));
            }
            Ok(TargetIdentity {
                path: path.clone(),
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        })
        .collect()
}

#[cfg(not(unix))]
pub(super) fn snapshot_target_identities(
    _targets: &[PathBuf],
) -> Result<Vec<TargetIdentity>, Error> {
    Err(Error::Purge(
        "filesystem identity verification is unsupported on this platform".into(),
    ))
}

#[cfg(unix)]
pub(super) fn verify_target_identities(expected: &[TargetIdentity]) -> Result<(), Error> {
    for identity in expected {
        let metadata =
            fs::symlink_metadata(&identity.path).map_err(|error| io(&identity.path, error))?;
        if metadata.file_type().is_symlink()
            || metadata.dev() != identity.device
            || metadata.ino() != identity.inode
        {
            return Err(Error::Purge(format!(
                "purge target identity changed: {}",
                identity.path.display()
            )));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn verify_target_identities(_expected: &[TargetIdentity]) -> Result<(), Error> {
    Err(Error::Purge(
        "filesystem identity verification is unsupported on this platform".into(),
    ))
}
