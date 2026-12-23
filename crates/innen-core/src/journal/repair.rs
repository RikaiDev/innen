//! Corrupt lines leave the journal for a quarantine file, byte for byte.

use std::fs::{self, OpenOptions};
use std::io::Write as _;

use serde_json::Value;

use super::{observed_utc_now, Journal, JournalError};

/// Quarantine predicate for `open`: keep lines that parse as JSON objects
/// with string `id` and `op`. Anything else (unparseable, non-object,
/// missing id/op) is moved to quarantine byte-for-byte.
fn keep_line(line: &str) -> bool {
    match serde_json::from_str::<Value>(line) {
        Ok(value) => keep_value(&value),
        Err(_) => false,
    }
}

/// The same predicate for an already parsed line.
pub(super) fn keep_value(value: &Value) -> bool {
    match value {
        Value::Object(obj) => {
            matches!(obj.get("id"), Some(Value::String(_)))
                && matches!(obj.get("op"), Some(Value::String(_)))
        }
        _ => false,
    }
}

impl Journal {
    pub(super) fn quarantine_scan(&self) -> Result<(), JournalError> {
        // The detection pass writes nothing: a clean journal (the normal
        // case) must not cost a full copy of 1.33 GB. The repair pass then
        // streams the file once more, writing the good lines to a replacement
        // file and the bad lines to the quarantine. The journal is never held
        // as one String — that allocation beside the parsed events was the
        // memory blow-up the streaming reader exists to avoid.
        if !self.journal_path().is_file() {
            return Ok(());
        }
        if self.count_corrupt_lines()? == 0 {
            return Ok(()); // leave a clean file untouched
        }
        self.repair_journal()
    }

    /// How many lines of the journal are corrupt.
    fn count_corrupt_lines(&self) -> Result<usize, JournalError> {
        use std::io::BufRead as _;
        let file = fs::File::open(self.journal_path())?;
        let reader = std::io::BufReader::with_capacity(1 << 20, file);
        let mut bad = 0usize;
        for line in reader.lines() {
            let line = line?;
            if line.is_empty() {
                continue;
            }
            if !keep_line(&line) {
                bad += 1;
            }
        }
        Ok(bad)
    }

    /// Rewrite the journal without its corrupt lines and quarantine them.
    ///
    /// The corrupt lines go to the quarantine as they are read: a journal
    /// whose every line is corrupt must not be held in memory to be
    /// quarantined — that was the whole point of the streaming reader.
    pub(super) fn repair_journal(&self) -> Result<(), JournalError> {
        use std::io::BufRead as _;
        let path = self.journal_path();
        let file = fs::File::open(&path)?;
        let reader = std::io::BufReader::with_capacity(1 << 20, file);
        let repair_path = self.innen_dir().join("journal.jsonl.repair");
        let mut good_tmp = std::io::BufWriter::new(fs::File::create(&repair_path)?);
        let date = observed_utc_now()[..10].to_string();
        let qdir = self.innen_dir().join("quarantine");
        fs::create_dir_all(&qdir)?;
        let qpath = qdir.join(format!("{date}.jsonl"));
        let mut quarantine = OpenOptions::new().create(true).append(true).open(&qpath)?;
        let mut bad = 0usize;
        for line in reader.lines() {
            let line = line?;
            if line.is_empty() {
                continue;
            }
            if keep_line(&line) {
                good_tmp.write_all(line.as_bytes())?;
                good_tmp.write_all(b"\n")?;
            } else {
                bad += 1;
                quarantine.write_all(line.as_bytes())?;
                quarantine.write_all(b"\n")?;
                let report = serde_json::json!({
                    "quarantined": qpath.to_string_lossy(),
                    "reason": "corrupt-line",
                    "sha": crate::ids::sha256_hex(line.as_bytes()),
                });
                eprintln!("{report}");
            }
        }
        if bad == 0 {
            // Nothing was corrupt after all: leave the journal untouched.
            let _ = fs::remove_file(&repair_path);
            return Ok(());
        }
        quarantine.sync_all()?;
        drop(quarantine);
        good_tmp.flush()?;
        good_tmp.get_ref().sync_all()?;
        drop(good_tmp);
        // Rebuild without the bad lines; rename is atomic in the same dir.
        let tmp_path = self.innen_dir().join("journal.jsonl.tmp");
        fs::rename(&repair_path, &tmp_path)?;
        fs::rename(&tmp_path, &path)?;
        Ok(())
    }
}
