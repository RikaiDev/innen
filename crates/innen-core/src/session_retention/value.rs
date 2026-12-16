//! 80/20 value triage (owner contract 2026-12-14).
//!
//! The sweep exists for the conversations worth re-entering: the substantive
//! minority. Dispatch/worker runs — the mcode local-runtime PTC invocations
//! that spawn a session per single task — carry almost no re-entry value and
//! once dominated a sweep (4,794 "compactable" sessions, the fleet's own
//! noise). They are kept natively and reported, never compacted; whether to
//! aggregate-purge them is a separate, explicit decision.

use crate::conversation::resume::Candidate;
use crate::conversation::sources::Source;
use std::path::Path;

/// A dispatch run is a PTC single-turn invocation: one protocol instruction,
/// one response. Size is NOT a value signal — a single tool payload inlines
/// 300 KB of pasted output into one line. The dispatch signature is the
/// fleet dispatcher's own stamp: the manifest says `source=local-runtime`.
/// A manifest-less transcript falls back to the trivial single-turn shape.
const DISPATCH_MAX_LINES: usize = 4;
const DISPATCH_MAX_BYTES: u64 = 64 * 1024;
/// Shared-store sessions at or under this message count are single-prompt
/// runs (fleet dispatches, one-off Q&A): measured on the production store,
/// 4,398 of 4,636 opencode sessions (95%) sit at or below it. The owner's
/// 80/20 contract puts them outside full compaction.
pub(super) const DISPATCH_MAX_MESSAGES: i64 = 5;

#[cfg(test)]
pub fn is_dispatch_noise(candidate: &Candidate, db: Option<&Path>) -> bool {
    is_dispatch_noise_with(candidate, db, None)
}

/// The same decision with facts a sweep already read in bulk. `facts` removes
/// the per-session query (and the whole-transcript read below): on the
/// production store those were 9,000+ single-row queries and 1.3 GB of
/// transcript reads per pass, all serving one boolean.
pub(super) fn is_dispatch_noise_with(
    candidate: &Candidate,
    db: Option<&Path>,
    facts: Option<&super::activity::SharedFacts>,
) -> bool {
    match candidate.source {
        Source::Mcode => {
            // Only the first few lines matter: a dispatch transcript has at
            // most DISPATCH_MAX_LINES. Reading 300 KB to count four newlines
            // was 1.3 GB per pass.
            let Ok(file) = std::fs::File::open(&candidate.path) else {
                return false;
            };
            let mut reader = std::io::BufReader::new(file);
            let mut lines = 0usize;
            let mut line = String::new();
            while lines <= DISPATCH_MAX_LINES {
                line.clear();
                match std::io::BufRead::read_line(&mut reader, &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => lines += 1,
                }
            }
            if lines > DISPATCH_MAX_LINES {
                return false;
            }
            let manifest = candidate.path.with_file_name("manifest.json");
            if let Ok(m) = std::fs::read_to_string(&manifest) {
                return m.contains("\"source\": \"local-runtime\"")
                    || m.contains("\"source\":\"local-runtime\"");
            }
            std::fs::metadata(&candidate.path)
                .map(|meta| meta.len() <= DISPATCH_MAX_BYTES)
                .unwrap_or(false)
        }
        Source::Opencode | Source::Kilo => {
            if let Some(verdict) = facts.and_then(|facts| facts.dispatch(candidate)) {
                return verdict;
            }
            let Some(db) = db else { return false };
            let id = candidate.id.as_str();
            let sql = match candidate.source {
                Source::Opencode => format!(
                    "SELECT json_object('d', (parent_id IS NOT NULL AND parent_id <> '') \
                     OR (SELECT count(*) FROM session_message m \
                         WHERE m.session_id = session_v2.id) <= {DISPATCH_MAX_MESSAGES}) \
                     FROM session_v2 WHERE id='{id}'"
                ),
                _ => format!(
                    "SELECT json_object('d', (parent_id IS NOT NULL AND parent_id <> '')) \
                     FROM session WHERE id='{id}'"
                ),
            };
            match crate::conversation::sources::sqlite(db, &sql) {
                Ok(rows) => rows
                    .first()
                    .and_then(|row| row.get("d"))
                    .and_then(serde_json::Value::as_i64)
                    .map(|flag| flag != 0)
                    .unwrap_or(false),
                Err(_) => false,
            }
        }
        _ => false,
    }
}

/// The bulk-delete rule for dispatch noise.
///
/// Two conditions, both required:
/// - the session is dispatch noise (the classifier above), and
/// - the store lists no child session for it. A session with children is a
///   PARENT, and deleting it takes its children with it — the policy blocks
///   that for the per-session path, and the aggregate path must honour the
///   same rule instead of fabricating an eligible assessment.
pub(super) fn is_bulk_dispatch_noise(
    candidate: &Candidate,
    db: Option<&Path>,
    facts: Option<&super::activity::SharedFacts>,
) -> bool {
    if let Some(facts) = facts {
        if facts.has_children(candidate) == Some(true) {
            return false;
        }
    }
    is_dispatch_noise_with(candidate, db, facts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn mcode_candidate(path: PathBuf) -> Candidate {
        Candidate {
            id: "mvs_test".into(),
            source: Source::Mcode,
            modified: None,
            path,
            project: None,
            parent_id: None,
        }
    }

    #[test]
    fn a_single_turn_ptc_run_is_dispatch_noise() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("messages.jsonl");
        std::fs::write(&path, "{\"role\":\"user\"}\n{\"role\":\"assistant\"}\n").unwrap();
        assert!(is_dispatch_noise(&mcode_candidate(path), None));
    }

    #[test]
    fn a_large_multi_turn_session_is_substantive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("messages.jsonl");
        let line = "{\"role\":\"assistant\",\"text\":\"long working transcript\"}\n";
        std::fs::write(&path, line.repeat(200)).unwrap();
        assert!(!is_dispatch_noise(&mcode_candidate(path), None));
    }

    #[test]
    fn byte_size_is_not_a_value_signal() {
        // The real failure shape: a 2-line PTC run whose single tool payload
        // inlines 300 KB. It is still a dispatch run.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("messages.jsonl");
        let payload = "x".repeat(300_000);
        std::fs::write(
            &path,
            format!("{{\"role\":\"user\",\"tool\":\"{payload}\"}}\n{{\"role\":\"assistant\"}}\n"),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("manifest.json"),
            "{\"source\":\"local-runtime\"}",
        )
        .unwrap();
        assert!(is_dispatch_noise(&mcode_candidate(path), None));
    }

    #[test]
    fn other_sources_are_never_classified_as_dispatch_noise() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("messages.jsonl");
        std::fs::write(&path, "{\"role\":\"user\"}\n").unwrap();
        let mut candidate = mcode_candidate(path);
        candidate.source = Source::Kiro;
        assert!(!is_dispatch_noise(&candidate, None));
    }

    /// The opencode dispatch rule reads the shared store: a session with at
    /// most DISPATCH_MAX_MESSAGES messages is a single-prompt run (fleet
    /// dispatch or one-off Q&A) — measured at 95% of the store — and a session
    /// that carries a parent id is a dispatch run too, because the dispatcher
    /// spawned it. The rule is "carries a parent OR has few messages", not
    /// "has no parent AND few messages".
    #[test]
    fn a_short_opencode_session_is_dispatch_noise() {
        let store = tempfile::tempdir().unwrap();
        let db = store.path().join("opencode.db");
        for sql in [
            "CREATE TABLE session_v2(id TEXT PRIMARY KEY,parent_id TEXT,time_updated INTEGER);",
            "CREATE TABLE session_message(message_id TEXT PRIMARY KEY,session_id TEXT);",
        ] {
            let status = std::process::Command::new("sqlite3")
                .arg(&db)
                .arg(sql)
                .status()
                .unwrap();
            assert!(status.success(), "{sql}");
        }
        let exec = |sql: &str| {
            std::process::Command::new("sqlite3")
                .arg(&db)
                .arg(sql)
                .status()
                .unwrap()
        };
        exec("INSERT INTO session_v2 VALUES('ses_short', NULL, 0);");
        for n in 0..3 {
            exec(&format!(
                "INSERT INTO session_message VALUES('m{n}', 'ses_short');"
            ));
        }
        exec("INSERT INTO session_v2 VALUES('ses_deep', NULL, 0);");
        for n in 0..40 {
            exec(&format!(
                "INSERT INTO session_message VALUES('dm{n}', 'ses_deep');"
            ));
        }
        let candidate = |id: &str| Candidate {
            id: id.into(),
            source: Source::Opencode,
            modified: None,
            path: db.clone(),
            project: None,
            parent_id: None,
        };
        assert!(is_dispatch_noise(&candidate("ses_short"), Some(&db)));
        assert!(!is_dispatch_noise(&candidate("ses_deep"), Some(&db)));
    }

    /// A session the dispatcher spawned carries a parent id, however long its
    /// transcript is: it is a dispatch run, not a substantive conversation.
    /// The old doc comment claimed the opposite rule ("no parent AND few
    /// messages"), which is why a parent session looked substantive while a
    /// child session with 40 messages looked substantive too.
    #[test]
    fn a_spawned_opencode_child_is_dispatch_noise() {
        let store = tempfile::tempdir().unwrap();
        let db = store.path().join("opencode.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_v2(id TEXT PRIMARY KEY,parent_id TEXT,time_updated INTEGER);
             CREATE TABLE session_message(message_id TEXT PRIMARY KEY,session_id TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_v2 VALUES('ses_child', 'ses_parent', 0)",
            [],
        )
        .unwrap();
        for n in 0..40 {
            conn.execute(
                "INSERT INTO session_message VALUES(?1, 'ses_child')",
                [format!("cm{n}")],
            )
            .unwrap();
        }
        let candidate = Candidate {
            id: "ses_child".into(),
            source: Source::Opencode,
            modified: None,
            path: db.clone(),
            project: None,
            parent_id: None,
        };
        assert!(is_dispatch_noise(&candidate, Some(&db)));
    }
}
