//! Reading and changing a SQLite store that its tool may hold open.

use super::super::*;

/// Read from a SQLite database that another process may own.
///
/// A hot WAL database cannot always be opened read-only: recovering the WAL
/// needs write access to the shared index, and SQLite reports that as
/// `unable to open database file`. The same repair that clears a blocked
/// mutation clears a blocked read, so the read retries after rebuilding the
/// WAL-index instead of failing the whole session.
pub(super) fn read_shared_store(path: &Path, sql: &str) -> Result<Vec<Value>, Error> {
    let mut last = String::new();
    for attempt in 0..SQLITE_MUTATION_ATTEMPTS {
        match sources::sqlite(path, sql) {
            Ok(rows) => return Ok(rows),
            Err(error) => {
                last = error.to_string();
            }
        }
        // Rebuild the WAL-index so the next attempt can open the database.
        if let Ok(conn) = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_CREATE,
        ) {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        if attempt + 1 < SQLITE_MUTATION_ATTEMPTS {
            std::thread::sleep(std::time::Duration::from_millis(
                SQLITE_MUTATION_BACKOFF_MS * (attempt as u64 + 1),
            ));
        }
    }
    Err(Error::Purge(format!(
        "sqlite3 read failed after {} attempts: {last}",
        SQLITE_MUTATION_ATTEMPTS
    )))
}

/// Run a mutation against a SQLite database that another process may own.
///
/// A live owner is not a reason to stop: the shared store is supposed to be
/// reclaimable while its tool is running. SQLite refuses to open a WAL
/// database for writing when the WAL-index files are missing while another
/// process still holds the database open (`SQLITE_CANTOPEN`), and it refuses
/// to write while another process holds the write lock (`SQLITE_BUSY`). Both
/// are transient: rebuilding the WAL-index and waiting for the lock clears
/// them, so this retries after repairing the index.
pub(in crate::session_retention) fn run_sqlite_mutation(
    path: &Path,
    sql: &str,
) -> Result<(), Error> {
    let mut last = String::new();
    for attempt in 0..SQLITE_MUTATION_ATTEMPTS {
        let outcome = (|| -> Result<(), rusqlite::Error> {
            let conn = rusqlite::Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                    | rusqlite::OpenFlags::SQLITE_OPEN_CREATE,
            )?;
            conn.busy_timeout(std::time::Duration::from_millis(
                SQLITE_MUTATION_BACKOFF_MS * (attempt as u64 + 1) * 100,
            ))?;
            conn.execute_batch(sql)
        })();
        match outcome {
            Ok(()) => return Ok(()),
            Err(error) => last = error.to_string().chars().take(512).collect(),
        }
        // Rebuild the WAL-index so the next attempt can open the database.
        if let Ok(conn) = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_CREATE,
        ) {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        if attempt + 1 < SQLITE_MUTATION_ATTEMPTS {
            std::thread::sleep(std::time::Duration::from_millis(
                SQLITE_MUTATION_BACKOFF_MS * (attempt as u64 + 1),
            ));
        }
    }
    Err(Error::Purge(format!(
        "sqlite3 mutation failed after {} attempts: {}",
        SQLITE_MUTATION_ATTEMPTS, last
    )))
}

/// Attempts and backoff for a shared-store mutation. A live owner is the
/// normal case, so the retry budget has to outlive a normal lock wait.
const SQLITE_MUTATION_ATTEMPTS: usize = 6;
const SQLITE_MUTATION_BACKOFF_MS: u64 = 500;

/// One store's schema, read in ONE query.
///
/// The schema walk used to run one `pragma_table_info` query per table: 19
/// queries for opencode's store, once per session. One grouped query over
/// `pragma_table_info` returns every table's columns at once, so a store's
/// schema costs one read no matter how many tables it has.
pub(super) struct StoreSchema {
    /// Non-virtual tables and their column names, in schema order.
    tables: Vec<(String, Vec<String>)>,
}

impl StoreSchema {
    pub(super) fn read(index_db: &Path) -> Result<Self, Error> {
        let rows = read_shared_store(
            index_db,
            "SELECT json_object('n',m.name,'v',CASE WHEN m.sql LIKE 'CREATE VIRTUAL%' THEN 1 ELSE 0 END,\
             'c',(SELECT group_concat(p.name, ',') FROM pragma_table_info(m.name) p)) \
             FROM sqlite_master m WHERE m.type='table' ORDER BY m.name",
        )
        .map_err(|error| Error::Purge(error.to_string()))?;
        let mut tables = Vec::new();
        for row in &rows {
            let Some(name) = row.get("n").and_then(Value::as_str) else {
                continue;
            };
            // Virtual tables (FTS5) cannot be deleted from by column; their
            // stale rows are an accepted gap (search may surface deleted ids)
            // — clearing them needs the FTS rebuild command.
            let virtual_table = row.get("v").and_then(Value::as_i64).unwrap_or(0) > 0;
            if virtual_table || name.contains('"') || name.contains('\'') {
                continue;
            }
            let columns = row
                .get("c")
                .and_then(Value::as_str)
                .unwrap_or("")
                .split(',')
                .filter(|column| !column.is_empty())
                .map(str::to_string)
                .collect();
            tables.push((name.to_string(), columns));
        }
        Ok(Self { tables })
    }

    pub(super) fn has_table(&self, name: &str) -> bool {
        self.tables.iter().any(|(table, _)| table == name)
    }

    /// Every table that carries a session_id column: the session's child rows.
    pub(super) fn session_keyed(&self) -> Vec<String> {
        self.tables
            .iter()
            .filter(|(_, columns)| columns.iter().any(|column| column == "session_id"))
            .map(|(table, _)| table.clone())
            .collect()
    }

    /// Every table that holds a session row itself: keyed by `id`.
    ///
    /// The owner table was found by name (`session`), and opencode's live
    /// generation is `session_v2` — the name-based rule deleted the child
    /// rows and left the owner row behind (measured 2026-12-17).
    pub(super) fn session_owners(&self, candidates: &[String]) -> Vec<String> {
        candidates
            .iter()
            .filter(|table| self.has_table(table))
            .cloned()
            .collect()
    }
}

/// The tables that hold session rows in one store.
///
/// The store's own scan knows its storage generations: opencode has `session_v2`
/// and `session` (v1 and v2 coexist), kilo has `session`. A name-based rule
/// (`session`) missed opencode's live generation, and a shape-based rule (a
/// table with `id` AND `parent_id`) missed a store whose session table has no
/// parent column. The adapter's list is the authority.
pub(in crate::session_retention) fn owner_tables(
    source: Source,
    store: &Path,
) -> Result<Vec<String>, Error> {
    match source {
        Source::Opencode => crate::conversation::opencode_db::session_tables(store)
            .map(|tables| tables.into_iter().map(str::to_string).collect())
            .map_err(|error| Error::Purge(error.to_string())),
        Source::Kilo => Ok(vec!["session".to_string()]),
        _ => Ok(Vec::new()),
    }
}

/// Delete one session's rows from a shared database that holds every session.
///
/// Kilo keeps all sessions in one SQLite file (`kilo.db`): there is no
/// per-session directory, so deletion is row deletion. The database file
/// itself stays — it is shared with the tool, and shrinking it is a separate
/// VACUUM decision, so the purge receipt records no file targets. Child rows
/// go before the session row so foreign keys never block the delete.
pub(in crate::session_retention) fn delete_shared_db_session(
    candidate: &Candidate,
) -> Result<(), Error> {
    let owner_tables = owner_tables(candidate.source, &candidate.path)?;
    delete_shared_db_sessions(
        &candidate.path,
        &owner_tables,
        std::slice::from_ref(&candidate.id),
    )
}

/// Delete statements for every session-keyed table of one store.
pub(super) fn session_keyed_delete_statements(tables: &[String], id: &str) -> Vec<String> {
    tables
        .iter()
        .map(|table| format!("DELETE FROM \"{table}\" WHERE session_id='{id}';"))
        .collect()
}

/// Run one store's delete statements as a single transaction.
///
/// One connection and one commit per store instead of one per table: a
/// shared store has 19 session-keyed tables (opencode) and every commit is
/// an fsync. The write lock is held across the batch either way — each
/// DELETE scans the table it touches — so batching costs no extra lock time
/// and saves the reconnects and the fsyncs.
pub(super) fn run_sqlite_batch(path: &Path, statements: &[String]) -> Result<(), Error> {
    if statements.is_empty() {
        return Ok(());
    }
    let batch = format!("BEGIN IMMEDIATE;\n{}\nCOMMIT;", statements.join("\n"));
    run_sqlite_mutation(path, &batch)
}

/// After the listed deletions, verify no session-keyed table still holds rows
/// for these sessions. A table the deletion missed fails the purge loudly
/// instead of leaving orphaned rows behind.
pub(super) fn verify_no_remaining_rows(
    index_db: &Path,
    ids: &[String],
    keyed_tables: &[String],
) -> Result<(), Error> {
    if keyed_tables.is_empty() {
        return Ok(());
    }
    let id_list = id_list(ids);
    // One statement for every table: the counts come back in one read on one
    // connection, instead of a query per table.
    let counts = read_shared_store(
        index_db,
        &keyed_tables
            .iter()
            .map(|table| {
                format!(
                    "SELECT json_object('t','{table}','n',count(*)) FROM \"{table}\" WHERE session_id IN ({id_list})"
                )
            })
            .collect::<Vec<String>>()
            .join(" UNION ALL "),
    )
    .map_err(|error| Error::Purge(error.to_string()))?;
    for row in &counts {
        let remaining = row.get("n").and_then(Value::as_i64).unwrap_or(0);
        if remaining > 0 {
            let table = row
                .get("t")
                .and_then(Value::as_str)
                .unwrap_or("session-keyed table");
            return Err(Error::Purge(format!(
                "table {table} still holds {remaining} rows for sessions {} after delete",
                ids.join(",")
            )));
        }
    }
    Ok(())
}

/// The session ids as one SQL literal list.
///
/// The ids come from the store's own rows and pass `sources::validate_id`
/// before they reach the sweep, but a quote would end the literal and turn
/// a delete into an injection, so the batch refuses any id that carries one.
fn id_list(ids: &[String]) -> String {
    ids.iter()
        .map(|id| format!("'{id}'"))
        .collect::<Vec<String>>()
        .join(",")
}

/// Delete many sessions from one shared store in ONE transaction.
///
/// One `BEGIN IMMEDIATE … COMMIT` per store means one connection and one
/// fsync for the whole batch. The per-session shape meant 40 connections and
/// 40 fsyncs for a 40-session slice (measured 2026-12-17), and a commit per
/// session is the syscall-heavy part of a shared-store purge.
pub(in crate::session_retention) fn delete_shared_db_sessions(
    store: &Path,
    owner_candidates: &[String],
    ids: &[String],
) -> Result<(), Error> {
    if ids.is_empty() {
        return Ok(());
    }
    if ids.iter().any(|id| id.contains('\'')) {
        return Err(Error::Purge(
            "session id carries a quote; refusing to inline it".into(),
        ));
    }
    // The store's own schema decides which tables hold these sessions' rows:
    // a hand-written list drifts (opencode's store has 16 session-keyed
    // tables; the list named seven), and the verification that follows every
    // purge already reads the schema.
    let schema = StoreSchema::read(store)?;
    let keyed_tables = schema.session_keyed();
    let owner_tables = schema.session_owners(owner_candidates);
    let id_list = id_list(ids);
    let mut statements = keyed_tables
        .iter()
        .map(|table| format!("DELETE FROM \"{table}\" WHERE session_id IN ({id_list});"))
        .collect::<Vec<String>>();
    // The session row itself is keyed by id, not by session_id.
    statements.extend(
        owner_tables
            .iter()
            .map(|table| format!("DELETE FROM \"{table}\" WHERE id IN ({id_list});")),
    );
    run_sqlite_batch(store, &statements)?;
    verify_no_remaining_rows(store, ids, &keyed_tables)?;
    verify_no_owner_rows(store, ids, &owner_tables)
}

/// The owner table's row must be gone too: the child rows can be deleted
/// while the session row survives, and a surviving session row is a session
/// the store still lists.
fn verify_no_owner_rows(
    index_db: &Path,
    ids: &[String],
    owner_tables: &[String],
) -> Result<(), Error> {
    if owner_tables.is_empty() {
        return Ok(());
    }
    let id_list = id_list(ids);
    let counts = read_shared_store(
        index_db,
        &owner_tables
            .iter()
            .map(|table| {
                format!("SELECT json_object('t','{table}','n',count(*)) FROM \"{table}\" WHERE id IN ({id_list})")
            })
            .collect::<Vec<String>>()
            .join(" UNION ALL "),
    )
    .map_err(|error| Error::Purge(error.to_string()))?;
    for row in &counts {
        let remaining = row.get("n").and_then(Value::as_i64).unwrap_or(0);
        if remaining > 0 {
            let table = row
                .get("t")
                .and_then(Value::as_str)
                .unwrap_or("session table");
            return Err(Error::Purge(format!(
                "session table {table} still holds {remaining} rows for sessions {} after delete",
                ids.join(",")
            )));
        }
    }
    Ok(())
}
