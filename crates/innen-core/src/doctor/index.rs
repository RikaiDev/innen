//! `index-rebuildable`: are the derived files fresh, or nothing stale?

use std::fs;
use std::path::Path;

use super::paths::{fts_path, is_not_found, journal_path, redb_path};
use super::Check;

/// The freshness facts `crate::index::build` publishes beside the derived
/// index: the journal byte length AND hash the build covered. The journal is
/// append-only by contract, so the length alone detects appends; the hash
/// additionally detects a same-length REWRITE (corruption), which is what
/// the old per-event equality walk caught at the cost of duplicating the
/// whole journal into redb and reading both copies row by row.
fn journal_len_now(root: &Path) -> Option<u64> {
    fs::metadata(journal_path(root))
        .ok()
        .map(|m| m.len())
        .or_else(|| is_not_found(&fs::metadata(journal_path(root)).err().unwrap()).then_some(0))
}

fn journal_sha256_now(root: &Path) -> Option<String> {
    fs::read(journal_path(root))
        .map(|bytes| crate::ids::sha256_hex(&bytes))
        .ok()
}

fn read_meta(root: &Path) -> Option<(u64, String)> {
    let raw = fs::read(root.join(".innen").join("index.meta.json")).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    Some((
        value.get("journal_len")?.as_u64()?,
        value.get("journal_sha256")?.as_str()?.to_string(),
    ))
}

/// `index-rebuildable`: derived files open and fresh, or nothing stale.
///
/// * `index.meta.json` present, its journal length and sha256 match the
///   journal, and both `index.redb` and `fts/` open → `ok`.
/// * The journal grew (length differs) or was rewritten (hash differs) →
///   not `ok`; `rebuildable` → exit `1` when the journal is clean.
/// * No meta (a pre-0.27 index, or no index at all) → treated as stale when
///   the derived files exist; nothing derived at all → `ok` iff the journal
///   is clean (queries replay the journal directly).
/// * Partial set or present-but-unopenable → not `ok`; `journal_clean`
///   decides whether the detail says `rebuildable`.
pub(super) fn check_index(root: &Path, journal_clean: bool) -> Check {
    let name = "index-rebuildable".to_string();
    let rebuildable = if journal_clean {
        "rebuildable"
    } else {
        "not rebuildable (journal invalid)"
    };
    let redb = redb_path(root);
    let fts = fts_path(root);
    let redb_exists = redb.is_file();
    let fts_exists = fts.is_dir();
    if !redb_exists && !fts_exists {
        if journal_clean {
            return Check {
                name,
                ok: true,
                detail: "no derived index; journal replays clean".to_string(),
            };
        }
        return Check {
            name,
            ok: false,
            detail: format!("no derived index; {rebuildable}"),
        };
    }
    if redb_exists && fts_exists {
        // Present-but-corrupt redb, caught by the file's own 9-byte magic
        // (redb 4.x `MAGICNUMBER`) — read-only, no Database::open, which
        // would bump the mtime the no-mutation pin protects.
        const REDB_MAGIC: [u8; 9] = [b'r', b'e', b'd', b'b', 0x1A, 0x0A, 0xA9, 0x0D, 0x0A];
        let mut magic = [0u8; 9];
        let magic_ok = fs::File::open(&redb)
            .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut magic))
            .map(|_| magic == REDB_MAGIC)
            .unwrap_or(false);
        if !magic_ok {
            return Check {
                name,
                ok: false,
                detail: format!("stale index (unreadable: index.redb); {rebuildable}"),
            };
        }
        let fts_ok = tantivy::Index::open_in_dir(&fts).is_ok();
        if !fts_ok {
            return Check {
                name,
                ok: false,
                detail: format!("stale index (unreadable: fts/); {rebuildable}"),
            };
        }
        let Some((built_len, built_hash)) = read_meta(root) else {
            return Check {
                name,
                ok: false,
                detail: format!(
                    "stale index (no freshness metadata; rebuild to the 0.27 layout); {rebuildable}"
                ),
            };
        };
        let Some(len_now) = journal_len_now(root) else {
            return Check {
                name,
                ok: false,
                detail: format!("stale index (journal unreadable); {rebuildable}"),
            };
        };
        if len_now != built_len {
            return Check {
                name,
                ok: false,
                detail: format!(
                    "stale index (journal has {len_now} bytes, the build covered {built_len}); {rebuildable}"
                ),
            };
        }
        let Some(sha_now) = journal_sha256_now(root) else {
            return Check {
                name,
                ok: false,
                detail: format!("stale index (journal unreadable); {rebuildable}"),
            };
        };
        if sha_now != built_hash {
            return Check {
                name,
                ok: false,
                detail: format!(
                    "stale index (journal content differs from the built index); {rebuildable}"
                ),
            };
        }
        return Check {
            name,
            ok: true,
            detail: "index.redb + fts/ open, journal matches the build".to_string(),
        };
    }
    let mut missing = Vec::new();
    if !redb_exists {
        missing.push("index.redb");
    }

    if !fts_exists {
        missing.push("fts/");
    }
    Check {
        name,
        ok: false,
        detail: format!(
            "partial derived index (missing: {}); {rebuildable}",
            missing.join(", ")
        ),
    }
}
