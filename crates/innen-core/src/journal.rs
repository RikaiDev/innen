//! Append-only journal with validation and quarantine.
//!
//! Layout under `<root>/.innen/`:
//! - `journal.jsonl` — one JSON object per line:
//!   `{"id","observed_utc","op","payload"}`.
//! - `journal.lock` — fs2 exclusive-lock sibling, held during
//!   [`Journal::open`] (scan) and rebuild only. Steady-state
//!   [`Journal::append`] relies on `O_APPEND` and takes no lock.
//! - `quarantine/<YYYY-MM-DD>.jsonl` — corrupt lines moved here on open,
//!   one stored line per bad line, UTC date in filename.
//!
//! Validation is minimal per-op shape only (full type checks are not enforced):
//! `payload` must be an object; `node.upsert` needs string `id`;
//! `edge.assert`/`edge.retract` need strings `from`/`to`/`type`;
//! `config.set` needs string `key`.

mod history;
mod lines;
mod repair;
mod time;
mod validate;

pub(crate) use history::node_histories;
pub(crate) use lines::{for_each_line, for_each_line_in, journal_file};
use repair::keep_value;
pub use time::{format_utc, observed_utc_now};
use validate::validate;

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use fs2::FileExt as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// Ops accepted by [`Journal::append`]. Only per-op shape is validated.
///
/// `retention.aggregate_purge` is the retention sweep's bulk-removal record:
/// the 80/20 contract removes dispatch noise under ONE record (ids, bytes,
/// provenance) instead of one record per session. It is a journal event, not a
/// graph node, so it has its own op.
pub const ALLOWED_OPS: &[&str] = &[
    "node.upsert",
    "edge.assert",
    "edge.retract",
    "config.set",
    "retention.aggregate_purge",
];

#[derive(Debug, Error)]
pub enum JournalError {
    #[error("unknown op: {0}")]
    UnknownOp(String),
    #[error("schema violation: {0}")]
    SchemaViolation(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// One validated journal line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub id: String,
    pub observed_utc: String,
    pub op: String,
    pub payload: Value,
}

/// Field order is the stored line order: id, observed_utc, op, payload.
#[derive(Serialize)]
struct StoredLine<'a> {
    id: &'a str,
    observed_utc: &'a str,
    op: &'a str,
    payload: &'a Value,
}

#[derive(Debug, Clone)]
pub struct Journal {
    pub root: PathBuf,
}

/// The event shape every reader expects: `{"id","op","payload","observed_utc"}`.
/// The fields are moved out of the parsed line, so a 1.3 GB journal is parsed
/// once and never deep-copied.
fn normalize_event(value: Value) -> Value {
    let Value::Object(mut map) = value else {
        return Value::Null;
    };
    let id = map.remove("id").unwrap_or(Value::Null);
    let op = map.remove("op").unwrap_or(Value::Null);
    let payload = map.remove("payload").unwrap_or(Value::Null);
    let observed_utc = map.remove("observed_utc").unwrap_or(Value::Null);
    serde_json::json!({
        "id": id,
        "op": op,
        "payload": payload,
        "observed_utc": observed_utc,
    })
}

/// Long text fields. Retention decides from ids, hashes and links and never
/// reads them, and they are most of the journal.
const TEXT_FIELDS: [&str; 4] = ["body", "intent", "response", "answers"];

impl Journal {
    fn innen_dir(&self) -> PathBuf {
        self.root.join(".innen")
    }

    fn journal_path(&self) -> PathBuf {
        self.innen_dir().join("journal.jsonl")
    }

    /// Open (or create) the journal at `root/.innen`. Corrupt lines are
    /// moved to `quarantine/<UTC-date>.jsonl`; real I/O errors are fatal
    /// and quarantine nothing.
    ///
    /// Takes a blocking fs2 exclusive lock on the sibling `journal.lock`
    /// for the scan/rebuild window. Must not be called re-entrantly/nested
    /// in the same process (it will self-block); restructure callers
    /// needing nested access to a single open instead.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, JournalError> {
        let journal = Self {
            root: root.as_ref().to_path_buf(),
        };
        fs::create_dir_all(journal.innen_dir())?;
        // Exclusive sibling lock for the scan/rebuild window only.
        let lock_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(journal.innen_dir().join("journal.lock"))?;
        lock_file.lock_exclusive()?;
        let result = journal.quarantine_scan();
        drop(lock_file);
        result?;
        Ok(journal)
    }

    /// Open the journal and read every line in ONE pass: the quarantine scan
    /// and the read share a single parse of the file. Opening the journal and
    /// then reading it cost two reads and two parses of the whole journal —
    /// 7m19s per sweep on the owner's 1.3 GB journal (measured 2026-12-16).
    ///
    /// The events come without [`TEXT_FIELDS`]: the caller holds them all.
    ///
    /// The lock is taken exactly as in [`Journal::open`]: one holder at a
    /// time, released before the handle is returned.
    pub fn open_with_events(root: impl AsRef<Path>) -> Result<(Self, Vec<Value>), JournalError> {
        let journal = Self {
            root: root.as_ref().to_path_buf(),
        };
        fs::create_dir_all(journal.innen_dir())?;
        let lock_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(journal.innen_dir().join("journal.lock"))?;
        lock_file.lock_exclusive()?;
        let result = journal.read_validated_events();
        drop(lock_file);
        let events = result?;
        Ok((journal, events))
    }

    /// Stream the journal: parse every line once, keep the good ones, and
    /// repair the file when a line is corrupt. One read, one parse, and the
    /// file is never held as one String.
    fn read_validated_events(&self) -> Result<Vec<Value>, JournalError> {
        use std::io::BufRead as _;
        let path = self.journal_path();
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let file = fs::File::open(&path)?;
        let reader = std::io::BufReader::with_capacity(1 << 20, file);
        let mut events = Vec::new();
        let mut corrupt = 0usize;
        for line in reader.lines() {
            let line = line?;
            // Only a truly empty line is skipped. A whitespace-only line is
            // not valid JSON and must be quarantined like any other corrupt
            // line — skipping it left the invalid line in place, and the
            // repair path never saw it.
            if line.is_empty() {
                continue;
            }
            let Ok(mut value) = serde_json::from_str::<Value>(&line) else {
                corrupt += 1;
                continue;
            };
            if !keep_value(&value) {
                corrupt += 1;
                continue;
            }
            if let Some(payload) = value.get_mut("payload").and_then(Value::as_object_mut) {
                payload.retain(|key, _| !TEXT_FIELDS.contains(&key.as_str()));
            }
            events.push(normalize_event(value));
        }
        if corrupt > 0 {
            // Repair the file: quarantine the corrupt lines and rewrite it
            // without them. The kept lines stay valid as they are. The
            // detection already happened in this pass, so the repair writes
            // the replacement directly instead of scanning again.
            self.repair_journal()?;
        }
        Ok(events)
    }

    /// Validate and append one event; returns its convergent event id.
    ///
    /// The append takes the same exclusive lock as the repair window. The
    /// repair replaces the journal by rename, so an append that raced it
    /// wrote into the replaced inode and the event was lost; the lock makes
    /// the two windows exclusive.
    pub fn append(&self, op: &str, payload: &Value) -> Result<String, JournalError> {
        validate(op, payload)?;
        let id = crate::ids::event_id(op, payload);
        let now = observed_utc_now();
        let stored = StoredLine {
            id: &id,
            observed_utc: &now,
            op,
            payload,
        };
        let mut bytes = serde_json::to_vec(&stored).expect("journal line serializes");
        bytes.push(b'\n');
        let lock_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.innen_dir().join("journal.lock"))?;
        lock_file.lock_exclusive()?;
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.journal_path())?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        lock_file.unlock()?;
        Ok(id)
    }

    /// Read back all valid entries in order. Unparseable tail lines (a
    /// crash that happened after `open`) are skipped; use `open` to
    /// quarantine them.
    pub fn read_all(&self) -> Result<Vec<JournalEntry>, JournalError> {
        let mut out = Vec::new();
        for_each_line(&self.root, |line| {
            if let Ok(entry) = serde_json::from_slice(line.bytes) {
                out.push(entry);
            }
            Ok::<(), JournalError>(())
        })?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn open_tmp() -> (tempfile::TempDir, Journal) {
        let dir = tempfile::tempdir().expect("tempdir");
        let journal = Journal::open(dir.path()).expect("open");
        (dir, journal)
    }

    #[test]
    fn rejects_unknown_op_without_touching_disk() {
        let (tmp, journal) = open_tmp();
        let journal_path = tmp.path().join(".innen/journal.jsonl");
        let quarantine_dir = tmp.path().join(".innen/quarantine");
        assert!(!journal_path.exists());

        let err = journal.append("bogus.op", &json!({"id": "x"})).unwrap_err();
        assert!(
            matches!(err, JournalError::UnknownOp(_)),
            "unexpected: {err:?}"
        );
        assert!(!journal_path.exists(), "rejected op must not write");
        assert!(!quarantine_dir.exists());

        // Schema violations also write nothing.
        for (op, payload) in [
            ("node.upsert", json!([1, 2])), // non-object payload
            ("node.upsert", json!({"label": "no-id"})),
            ("node.upsert", json!({})),
            ("edge.assert", json!({"from": "a", "to": "b"})), // missing type
            ("edge.retract", json!({"from": "a", "to": 1, "type": "t"})),
            ("config.set", json!({"key": 42})),
        ] {
            let err = journal.append(op, &payload).unwrap_err();
            assert!(
                matches!(err, JournalError::SchemaViolation(_)),
                "{op}: unexpected {err:?}"
            );
        }
        assert!(!journal_path.exists());
        assert!(!quarantine_dir.exists());
    }

    #[test]
    fn crash_half_line_quarantined_and_opens_normally() {
        // Hand-rolled UTC clock known answers.
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(951782400), "2000-02-29T00:00:00Z");
        assert_eq!(format_utc(1709164800), "2024-02-29T00:00:00Z");
        assert_eq!(format_utc(1767225600), "2026-01-01T00:00:00Z");

        let (tmp, journal) = open_tmp();
        let id = journal
            .append("node.upsert", &json!({"id": "n:1"}))
            .expect("append");

        // Simulate a crash: one garbage line plus one torn tail write.
        let journal_path = tmp.path().join(".innen/journal.jsonl");
        let torn = b"{\"id\": \"n:2\", \"op\": \"node.up";
        {
            let mut f = OpenOptions::new()
                .append(true)
                .open(&journal_path)
                .expect("reopen journal for sabotage");
            f.write_all(b"not json at all\n").expect("write garbage");
            f.write_all(torn).expect("write torn tail");
        }

        // Reopen: bad bytes move to quarantine, good entry survives.
        drop(journal);
        let journal = Journal::open(tmp.path()).expect("reopen");
        let entries = journal.read_all().expect("read");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, id);
        assert_eq!(entries[0].op, "node.upsert");

        let today = &observed_utc_now()[..10];
        let qpath = tmp.path().join(format!(".innen/quarantine/{today}.jsonl"));
        let stored = fs::read_to_string(&qpath).expect("quarantine file");
        let lines: Vec<&str> = stored.lines().collect();
        assert_eq!(lines.len(), 2, "one stored line per bad line");
        assert_eq!(lines[0], "not json at all");
        assert_eq!(lines[1], std::str::from_utf8(torn).unwrap());

        // Journal file itself is clean again.
        let journal_text = fs::read_to_string(&journal_path).expect("journal");
        assert_eq!(journal_text.lines().count(), 1);
    }

    #[test]
    fn append_then_readback_roundtrip() {
        let (_tmp, journal) = open_tmp();
        let cases = [
            ("node.upsert", json!({"id": "n:1", "label": "臺"})),
            (
                "edge.assert",
                json!({"from": "n:1", "to": "n:2", "type": "likes"}),
            ),
            ("config.set", json!({"key": "theme", "value": "dark"})),
        ];
        let mut ids = Vec::new();
        for (op, payload) in &cases {
            ids.push(journal.append(op, payload).expect("append"));
        }
        let entries = journal.read_all().expect("read");
        assert_eq!(entries.len(), cases.len());
        for (i, entry) in entries.iter().enumerate() {
            assert_eq!(entry.op, cases[i].0);
            assert_eq!(entry.payload, cases[i].1);
            assert_eq!(entry.id, crate::ids::event_id(cases[i].0, &cases[i].1));
            assert_eq!(entry.id, ids[i]);
            assert_eq!(entry.observed_utc.len(), 20);
            assert!(entry.observed_utc.ends_with('Z'));
        }
    }
}
