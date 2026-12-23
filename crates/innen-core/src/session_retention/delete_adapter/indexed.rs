//! Reclaiming a session that lives next to a shared index database.

use super::super::*;
use super::sqlite::{
    run_sqlite_batch, session_keyed_delete_statements, verify_no_remaining_rows, StoreSchema,
};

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
