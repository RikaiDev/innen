//! Reclaiming a session that lives next to a shared index database.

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

/// Stores that keep one directory per session next to a shared index
/// database.
///
/// The directory is the session; the index row is what makes it visible.
/// Removing the directory alone would leave the index pointing at a session
/// that no longer exists, so both go together. The index database is shared
/// with the tool, so its mutation goes through the retrying helper that
/// tolerates a live owner.
pub(in crate::session_retention) fn delete_indexed_session(
    candidate: &Candidate,
    assessment: &Assessment,
) -> Result<(), Error> {
    let layout = indexed_store_layout(candidate)?;
    let directory = session_directory(candidate);
    // The session directory must not hold the store's shared database. When a
    // store cannot resolve a session's own directory, the candidate's path IS
    // the shared database file — deleting "the session directory" then means
    // deleting the whole database directory, with every other session's rows
    // inside it. Refuse before touching the store at all.
    if layout.index_db.starts_with(&directory) {
        return Err(Error::Purge(format!(
            "refusing to remove {}: it holds the store's shared database {}",
            directory.display(),
            layout.index_db.display()
        )));
    }
    run_sqlite_batch(&layout.index_db, &layout.statements)?;
    verify_no_remaining_rows(
        &layout.index_db,
        std::slice::from_ref(&candidate.id),
        &layout.keyed_tables,
    )?;
    if directory.is_dir() {
        fs::remove_dir_all(&directory).map_err(|error| io(&directory, error))?;
    } else if directory.exists() {
        fs::remove_file(&directory).map_err(|error| io(&directory, error))?;
    }
    if assessment.targets.iter().any(|target| target.exists()) {
        return Err(Error::Purge(
            "indexed session targets still exist after deletion".into(),
        ));
    }
    Ok(())
}

struct IndexedStoreLayout {
    index_db: PathBuf,
    statements: Vec<String>,
    /// The store's session-keyed tables: the schema the deletion and the
    /// verification both read.
    keyed_tables: Vec<String>,
}

/// One delete statement for one table of a shared store.
type TableDelete = (&'static str, String);

/// What one shared store's layout needs: the index database's path relative
/// to the session directory, the rows keyed by the session's own id, and the
/// virtual search table.
struct StoreLayout {
    relative_db: &'static str,
    keyed_by_id: Vec<TableDelete>,
    virtual_search: Vec<TableDelete>,
}

/// The index database and the statements that remove one session from it.
///
/// The session id comes from the command line and is validated to be a UUID
/// or a native id of `ses_`/`mvs_` plus alphanumerics and underscores, so it
/// cannot carry a quote and is safe to inline.
fn indexed_store_layout(candidate: &Candidate) -> Result<IndexedStoreLayout, Error> {
    let id = &candidate.id;
    // The store's own schema is the source of truth for which tables hold
    // this session's rows. A hand-maintained list drifts: copilot grew
    // `assistant_usage_events`, the list never mentioned it, and 497 rows
    // survived the delete — the purge failed on 2026-12-16. The verification
    // after every purge already reads the schema, so the deletion reads the
    // same list.
    //
    // Two kinds of row are not session-keyed and stay explicit: the session
    // row itself (keyed by id) and the FTS5 search table (a virtual table
    // the schema walk skips, because its shadow tables have no session_id).
    let layout = match candidate.source {
        Source::Mcode => StoreLayout {
            relative_db: "sqlite/runtime-state.sqlite",
            keyed_by_id: Vec::new(),
            virtual_search: Vec::new(),
        },
        Source::Copilot => StoreLayout {
            relative_db: "session-store.db",
            keyed_by_id: vec![("sessions", format!("DELETE FROM sessions WHERE id='{id}';"))],
            virtual_search: vec![(
                "search_index",
                format!("DELETE FROM search_index WHERE session_id='{id}';"),
            )],
        },
        Source::Grok => StoreLayout {
            relative_db: "session_search.sqlite",
            keyed_by_id: Vec::new(),
            virtual_search: Vec::new(),
        },
        _ => {
            return Err(Error::Purge(
                "source has no indexed session store layout".into(),
            ))
        }
    };
    let start = candidate
        .path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| candidate.path.clone());
    let index_db = start
        .ancestors()
        .map(|dir| dir.join(layout.relative_db))
        .find(|path| path.exists())
        .ok_or_else(|| {
            Error::Purge(format!(
                "session index database not found for {}: {}",
                candidate.source.as_str(),
                layout.relative_db
            ))
        })?;
    // One schema read for the whole store: the table list and the
    // session-keyed table list used to be two separate walks.
    let schema = StoreSchema::read(&index_db)?;
    let keyed_tables = schema.session_keyed();
    let mut statements = session_keyed_delete_statements(&keyed_tables, id);
    // The search rows go before the session row, and the session row goes
    // last: a child row that still points at it must be gone first.
    statements.extend(
        layout
            .virtual_search
            .into_iter()
            .filter(|(table, _)| schema.has_table(table))
            .map(|(_, statement)| statement),
    );
    statements.extend(
        layout
            .keyed_by_id
            .into_iter()
            .filter(|(table, _)| schema.has_table(table))
            .map(|(_, statement)| statement),
    );
    Ok(IndexedStoreLayout {
        index_db,
        statements,
        keyed_tables,
    })
}

/// One store's schema, read in ONE query.
///
/// The schema walk used to run one `pragma_table_info` query per table: 19
/// queries for opencode's store, once per session. One grouped query over
/// `pragma_table_info` returns every table's columns at once, so a store's
/// schema costs one read no matter how many tables it has.
struct StoreSchema {
    /// Non-virtual tables and their column names, in schema order.
    tables: Vec<(String, Vec<String>)>,
}

impl StoreSchema {
    fn read(index_db: &Path) -> Result<Self, Error> {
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

    fn has_table(&self, name: &str) -> bool {
        self.tables.iter().any(|(table, _)| table == name)
    }

    /// Every table that carries a session_id column: the session's child rows.
    fn session_keyed(&self) -> Vec<String> {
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
    fn session_owners(&self, candidates: &[String]) -> Vec<String> {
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
fn session_keyed_delete_statements(tables: &[String], id: &str) -> Vec<String> {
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
fn run_sqlite_batch(path: &Path, statements: &[String]) -> Result<(), Error> {
    if statements.is_empty() {
        return Ok(());
    }
    let batch = format!("BEGIN IMMEDIATE;\n{}\nCOMMIT;", statements.join("\n"));
    run_sqlite_mutation(path, &batch)
}

/// After the listed deletions, verify no session-keyed table still holds rows
/// for these sessions. A table the deletion missed fails the purge loudly
/// instead of leaving orphaned rows behind.
fn verify_no_remaining_rows(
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
        let remaining = row
            .get("n")
            .and_then(Value::as_i64)
            .unwrap_or(0);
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
        let remaining = row
            .get("n")
            .and_then(Value::as_i64)
            .unwrap_or(0);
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

/// The directory that holds one session's files.
///
/// Mcode, Copilot and Grok each keep a directory per session, and the
/// transcript that innen reads is one file inside it. Removing only that
/// file would leave the rest of the session behind.
pub(in crate::session_retention) fn session_directory(candidate: &Candidate) -> PathBuf {
    candidate
        .path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| candidate.path.clone())
}
