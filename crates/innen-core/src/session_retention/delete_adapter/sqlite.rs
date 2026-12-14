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
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_CREATE,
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
pub(super) fn delete_indexed_session(
    candidate: &Candidate,
    assessment: &Assessment,
) -> Result<(), Error> {
    let layout = indexed_store_layout(candidate)?;
    for statement in layout.statements {
        run_sqlite_mutation(&layout.index_db, &statement)?;
    }
    verify_no_remaining_rows(&layout.index_db, &candidate.id)?;
    let directory = session_directory(candidate);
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
}

/// The index database and the statements that remove one session from it.
///
/// The session id comes from the command line and is validated to be a UUID
/// or a native id of `ses_`/`mvs_` plus alphanumerics and underscores, so it
/// cannot carry a quote and is safe to inline.
fn indexed_store_layout(candidate: &Candidate) -> Result<IndexedStoreLayout, Error> {
    let id = &candidate.id;
    // mcode's session-scoped tables are enumerated from the store's own
    // schema (see `session_keyed_delete_statements`); the other stores keep
    // explicit lists.
    let dynamic_schema = candidate.source == Source::Mcode;
    let (relative_db, statements): (&str, Vec<(&str, String)>) = match candidate.source {
        Source::Mcode => ("sqlite/runtime-state.sqlite", Vec::new()),
        Source::Copilot => (
            "session-store.db",
            vec![
                (
                    "search_index",
                    format!("DELETE FROM search_index WHERE session_id='{id}';"),
                ),
                (
                    "session_refs",
                    format!("DELETE FROM session_refs WHERE session_id='{id}';"),
                ),
                (
                    "session_files",
                    format!("DELETE FROM session_files WHERE session_id='{id}';"),
                ),
                (
                    "checkpoints",
                    format!("DELETE FROM checkpoints WHERE session_id='{id}';"),
                ),
                (
                    "turns",
                    format!("DELETE FROM turns WHERE session_id='{id}';"),
                ),
                ("sessions", format!("DELETE FROM sessions WHERE id='{id}';")),
            ],
        ),
        Source::Grok => (
            "session_search.sqlite",
            vec![(
                "session_docs",
                format!("DELETE FROM session_docs WHERE session_id='{id}';"),
            )],
        ),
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
        .map(|dir| dir.join(relative_db))
        .find(|path| path.exists())
        .ok_or_else(|| {
            Error::Purge(format!(
                "session index database not found for {}: {}",
                candidate.source.as_str(),
                relative_db
            ))
        })?;
    // A store whose schema does not have every table must still be
    // reclaimable, so a statement for an absent table is dropped instead of
    // failing the whole session.
    let statements: Vec<String> = if dynamic_schema {
        session_keyed_delete_statements(&index_db, id)?
    } else {
        let present = existing_tables(&index_db);
        statements
            .into_iter()
            .filter(|(table, _)| present.iter().any(|name| name == table))
            .map(|(_, statement)| statement)
            .collect()
    };
    Ok(IndexedStoreLayout {
        index_db,
        statements,
    })
}

/// Every non-virtual table of one store that carries a session_id column.
///
/// The 2026-12-05 purge used a hand-maintained list for mcode and missed every
/// table the schema had grown since it was written, leaving orphaned rows
/// behind. The store's own schema is the source of truth. Virtual tables
/// (FTS5) are excluded because they cannot be deleted from by column; their
/// stale rows are an accepted gap (search may surface deleted ids) — clearing
/// them needs the FTS rebuild command, not a column delete.
fn session_keyed_tables(index_db: &Path) -> Result<Vec<String>, Error> {
    let tables = read_shared_store(
        index_db,
        "SELECT json_object('name',name) FROM sqlite_master WHERE type='table' AND sql NOT LIKE 'CREATE VIRTUAL%' ORDER BY name",
    )
    .map_err(|error| Error::Purge(error.to_string()))?;
    let mut keyed = Vec::new();
    for row in &tables {
        let Some(table) = row.get("name").and_then(Value::as_str) else {
            continue;
        };
        if table.contains('"') || table.contains('\'') {
            continue;
        }
        let columns = read_shared_store(
            index_db,
            &format!(
                "SELECT json_object('n',count(*)) FROM pragma_table_info('{table}') WHERE name='session_id'"
            ),
        )
        .map_err(|error| Error::Purge(error.to_string()))?;
        if columns
            .first()
            .and_then(|row| row.get("n"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
            > 0
        {
            keyed.push(table.to_string());
        }
    }
    Ok(keyed)
}

/// Delete statements for every session-keyed table of one store.
fn session_keyed_delete_statements(index_db: &Path, id: &str) -> Result<Vec<String>, Error> {
    Ok(session_keyed_tables(index_db)?
        .into_iter()
        .map(|table| format!("DELETE FROM \"{table}\" WHERE session_id='{id}';"))
        .collect())
}

/// After the listed deletions, verify no session-keyed table still holds rows
/// for this session. A table the deletion missed fails the purge loudly
/// instead of leaving orphaned rows behind.
fn verify_no_remaining_rows(index_db: &Path, id: &str) -> Result<(), Error> {
    for table in session_keyed_tables(index_db)? {
        let rows = read_shared_store(
            index_db,
            &format!("SELECT json_object('n',count(*)) FROM \"{table}\" WHERE session_id='{id}'"),
        )
        .map_err(|error| Error::Purge(error.to_string()))?;
        let remaining = rows
            .first()
            .and_then(|row| row.get("n"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if remaining > 0 {
            return Err(Error::Purge(format!(
                "table {table} still holds {remaining} rows for session {id} after delete"
            )));
        }
    }
    Ok(())
}

/// The tables an index database actually has.
pub(in crate::session_retention) fn existing_tables(index_db: &Path) -> Vec<String> {
    let output = Command::new("sqlite3")
        .arg(index_db)
        .arg("SELECT name FROM sqlite_master WHERE type='table';")
        .output();
    match output {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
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
    let id = &candidate.id;
    // A store whose schema lacks one of these tables must still be
    // reclaimable: a statement for an absent table is dropped instead of
    // failing the whole session (same contract as delete_indexed_session).
    let present = existing_tables(&candidate.path);
    let session_tables = [
        "part",
        "message",
        "session_context_epoch",
        "session_input",
        "session_message",
        "session_share",
        "todo",
    ];
    for table in session_tables {
        if !present.iter().any(|name| name == table) {
            continue;
        }
        run_sqlite_mutation(
            &candidate.path,
            &format!("DELETE FROM {table} WHERE session_id='{id}';"),
        )?;
    }
    run_sqlite_mutation(
        &candidate.path,
        &format!("DELETE FROM session WHERE id='{id}';"),
    )?;
    verify_no_remaining_rows(&candidate.path, id)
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
