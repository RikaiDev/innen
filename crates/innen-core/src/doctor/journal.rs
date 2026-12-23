//! `journal-valid`.

use std::fs;
use std::path::Path;

use crate::journal::{for_each_line, JournalEntry};

use super::paths::{is_not_found, journal_path};
use super::Check;

/// `journal-valid`: the journal opens (read-only) and all lines parse.
///
/// A missing journal file is an empty journal (`ok`). Any non-empty line
/// that fails [`JournalEntry`] parsing makes the check fail.
pub(super) fn check_journal(root: &Path) -> Check {
    let name = "journal-valid".to_string();
    if root.exists() && !root.is_dir() {
        return Check {
            name,
            ok: false,
            detail: format!("root is not a directory: {}", root.display()),
        };
    }
    if matches!(fs::metadata(journal_path(root)), Err(e) if is_not_found(&e)) {
        return Check {
            name,
            ok: true,
            detail: "no journal file (empty)".to_string(),
        };
    }
    let mut entries = 0usize;
    let mut bad = 0usize;
    let mut first_bad_line = 0usize;
    let read = for_each_line(root, |line| {
        entries += 1;
        if serde_json::from_slice::<JournalEntry>(line.bytes).is_err() {
            bad += 1;
            if first_bad_line == 0 {
                first_bad_line = line.number;
            }
        }
        Ok::<(), std::io::Error>(())
    });
    if let Err(e) = read {
        return Check {
            name,
            ok: false,
            detail: format!("journal unreadable: {e}"),
        };
    }
    if bad == 0 {
        Check {
            name,
            ok: true,
            detail: format!("{entries} entries, all parse"),
        }
    } else {
        Check {
            name,
            ok: false,
            detail: format!(
                "{bad} of {entries} lines unparseable (first at line {first_bad_line})"
            ),
        }
    }
}
