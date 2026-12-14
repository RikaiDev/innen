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
const DISPATCH_MAX_MESSAGES: i64 = 5;

pub fn is_dispatch_noise(candidate: &Candidate, db: Option<&Path>) -> bool {
    match candidate.source {
        Source::Mcode => {
            let Ok(text) = std::fs::read_to_string(&candidate.path) else {
                return false;
            };
            if text.lines().count() > DISPATCH_MAX_LINES {
                return false;
            }
            let manifest = candidate.path.with_file_name("manifest.json");
            if let Ok(m) = std::fs::read_to_string(&manifest) {
                return m.contains("\"source\": \"local-runtime\"")
                    || m.contains("\"source\":\"local-runtime\"");
            }
            text.len() as u64 <= DISPATCH_MAX_BYTES
        }
        Source::Opencode | Source::Kilo => {
            let Some(db) = db else { return false };
            let id = candidate.id.as_str();
            let sql = match candidate.source {
                Source::Opencode => format!(
                    "SELECT json_object('d', parent_id IS NOT NULL \
                     OR (SELECT count(*) FROM session_message m \
                         WHERE m.session_id = session_v2.id) <= {DISPATCH_MAX_MESSAGES}) \
                     FROM session_v2 WHERE id='{id}'"
                ),
                _ => format!(
                    "SELECT json_object('d', parent_id IS NOT NULL) \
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

    /// The opencode dispatch rule reads the shared store: a session with no
    /// parent and at most DISPATCH_MAX_MESSAGES messages is a single-prompt
    /// run (fleet dispatch or one-off Q&A) — measured at 95% of the store.
    #[test]
    fn a_short_childless_opencode_session_is_dispatch_noise() {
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
}
