//! What a sweep owes the host after it deleted something: the freed pages go
//! back to the disk and the query index covers what was just stored.

use super::activity::session_activity;
use super::*;

/// Rewriting a store costs its full size in I/O, so it waits until a quarter
/// of the file is free pages.
const RECLAIM_SHARE: u64 = 4;

#[derive(Debug, Clone, Serialize)]
pub struct StoreUpkeep {
    pub store: PathBuf,
    pub compacted: bool,
    pub bytes_before: u64,
    pub bytes_after: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

/// Return a shared store's freed pages to the disk. SQLite keeps them in the
/// file otherwise: deleting rows alone never makes it smaller. Not running is
/// never a failure; the next sweep tries again.
pub(super) fn compact_store(db: &Path) -> StoreUpkeep {
    let size = || fs::metadata(db).map(|meta| meta.len()).unwrap_or(0);
    let bytes_before = size();
    let skipped = match reclaimable(db, bytes_before) {
        Err(reason) => Some(reason),
        Ok(()) => super::delete_adapter::sqlite::run_sqlite_mutation(
            db,
            "PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .err()
        .map(|error| error.to_string()),
    };
    StoreUpkeep {
        store: db.to_path_buf(),
        compacted: skipped.is_none(),
        bytes_before,
        bytes_after: size(),
        skipped,
    }
}

fn reclaimable(db: &Path, size: u64) -> Result<(), String> {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| error.to_string())?;
    let pragma = |name: &str| {
        conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get::<_, i64>(0))
            .map(|value| value.max(0) as u64)
            .map_err(|error| error.to_string())
    };
    let free = pragma("freelist_count")? * pragma("page_size")?;
    drop(conn);
    if free == 0 || free < size / RECLAIM_SHARE {
        return Err(format!("only {free} of {size} bytes are free pages"));
    }
    let open_files: Vec<PathBuf> = ["", "-wal", "-shm"]
        .iter()
        .map(|suffix| PathBuf::from(format!("{}{suffix}", db.display())))
        .filter(|path| path.exists())
        .collect();
    if !matches!(session_activity(&open_files), Activity::Idle) {
        return Err("the store is open in its tool".into());
    }
    // The rewrite needs a copy of the live pages and the same again as WAL.
    let needed = size.saturating_sub(free) * 2;
    match free_disk_bytes(db) {
        Some(available) if available > needed => Ok(()),
        Some(available) => Err(format!("needs {needed} bytes of disk, {available} free")),
        None => Err("free disk space could not be measured".into()),
    }
}

fn free_disk_bytes(path: &Path) -> Option<u64> {
    let output = Command::new("df").arg("-Pk").arg(path).output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let kib: u64 = text
        .lines()
        .last()?
        .split_whitespace()
        .nth(3)?
        .parse()
        .ok()?;
    Some(kib * 1024)
}
