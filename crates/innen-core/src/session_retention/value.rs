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
/// A dispatcher sends one prompt template to many sessions, and each session
/// takes that single prompt and ends. This many single-prompt sessions opening
/// with the same text make a template. Message count is not a signal: it
/// deleted the owner's own short questions and kept long worker runs.
pub(super) const DISPATCH_TEMPLATE_MIN_SESSIONS: usize = 3;
const DISPATCH_TEMPLATE_CHARS: usize = 40;

/// The comparable opening of a prompt: whitespace-normalised and bounded, so
/// the per-task payload behind the template does not tell the runs apart.
pub(super) fn prompt_opening(prompt: &str) -> String {
    prompt
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(DISPATCH_TEMPLATE_CHARS)
        .collect()
}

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
    facts: Option<&super::facts::SharedFacts>,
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
            // Without the bulk facts only the parent link is provable; a
            // repeated template needs the whole store.
            let table = match candidate.source {
                Source::Opencode => "session_v2",
                _ => "session",
            };
            let sql = format!(
                "SELECT json_object('d', (parent_id IS NOT NULL AND parent_id <> '')) \
                 FROM {table} WHERE id='{id}'"
            );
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

    /// Repeated single-prompt runs are dispatches; the owner's own question is
    /// not, however short, and neither is a conversation with several turns.
    #[test]
    fn a_repeated_single_prompt_is_dispatch_noise_and_a_short_question_is_not() {
        let store = tempfile::tempdir().unwrap();
        let db = store.path().join("opencode.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_v2(id TEXT PRIMARY KEY,parent_id TEXT,time_updated INTEGER);
             CREATE TABLE session_message(id INTEGER PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,data TEXT);",
        )
        .unwrap();
        let add = |id: &str, prompts: &[&str], replies: usize| {
            conn.execute("INSERT INTO session_v2 VALUES(?1, NULL, 0)", [id])
                .unwrap();
            let mut seq = 0i64;
            let mut row = |kind: &str, text: &str| {
                seq += 1;
                conn.execute(
                    "INSERT INTO session_message(session_id,type,seq,data) VALUES(?1,?2,?3,?4)",
                    rusqlite::params![
                        id,
                        kind,
                        seq,
                        serde_json::json!({ "text": text }).to_string()
                    ],
                )
                .unwrap();
            };
            for prompt in prompts {
                row("user", prompt);
            }
            for _ in 0..replies {
                row("assistant", "answer");
            }
        };
        let template = "You review one unit of a report against the rubric below. Unit";
        add("ses_run1", &[&format!("{template} 1")], 1);
        add("ses_run2", &[&format!("{template}\n 2")], 1);
        add("ses_run3", &[&format!("{template} 3")], 60);
        add("ses_question", &["Which port does the dev server use?"], 1);
        add(
            "ses_talk",
            &[&format!("{template} 4"), "Now explain why"],
            2,
        );
        add("ses_opened", &[], 0);
        conn.execute_batch(
            "INSERT INTO session_message(session_id,type,seq,data) VALUES('ses_opened','idle',1,'{}')",
        )
        .unwrap();
        let candidate = |id: &str| Candidate {
            id: id.into(),
            source: Source::Opencode,
            modified: None,
            path: db.clone(),
            project: None,
            parent_id: None,
        };
        let facts = crate::session_retention::facts::SharedFacts::build(&[candidate("ses_run1")]);
        let noise = |id: &str| is_dispatch_noise_with(&candidate(id), Some(&db), Some(&facts));
        assert!(noise("ses_run1"));
        assert!(noise("ses_run2"));
        assert!(noise("ses_run3"), "a long worker run is still a dispatch");
        assert!(noise("ses_opened"), "only an idle marker is empty");
        assert!(!noise("ses_question"));
        assert!(!noise("ses_talk"));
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
