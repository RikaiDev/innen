use serde_json::json;

use super::admission::admit_literal_candidate;

#[test]
fn multi_term_request_rejects_unrelated_quote() {
    let unrelated = json!({"label": "丙企業_花蓮報價單.pdf"});
    let matching = json!({"label": "甲研究院_甲大學_報價單.pdf"});
    let terms = ["甲研究院", "甲大學", "報價"];
    assert!(!admit_literal_candidate(&unrelated, &terms, false));
    assert!(admit_literal_candidate(&matching, &terms, false));
}

// --- The persistent-index query path (v0.27) ---

mod persistent_index {
    use crate::journal::Journal;
    use crate::task_entry::{task_entry, TaskEntryOptions};
    use serde_json::json;
    use std::path::Path;

    /// A knowledge base with nodes whose searchable text goes beyond
    /// label+body (name, summary, aliases), plus edges in three validity
    /// states: current, expired, retracted.
    fn seed(root: &Path) {
        let journal = Journal::open(root).expect("journal");
        for (id, label, name) in [
            ("asset:orchid", "orchid atlas", "atlas of orchids"),
            // A mixed-case id: the sidecar once lowercased it, and every
            // literal-scan candidate vanished from its own redb graph.
            ("asset:ORCHID-Master", "orchid master vault", ""),
            ("asset:fern", "fern guide", "guide to ferns"),
            ("project:flora", "flora project", ""),
        ] {
            journal
                .append(
                    "node.upsert",
                    &json!({"id": id, "type": "Asset", "label": label, "name": name, "summary": ["field notes"]}),
                )
                .expect("append node");
        }
        // Current edge (no valid_until).
        journal
            .append(
                "edge.assert",
                &json!({"from": "asset:orchid", "type": "relates", "to": "project:flora"}),
            )
            .expect("edge");
        // Expired edge: valid_until in the past.
        journal
            .append(
                "edge.assert",
                &json!({"from": "asset:fern", "type": "relates", "to": "project:flora",
                        "valid_from": "2020-01-01T00:00:00Z", "valid_until": "2021-01-01T00:00:00Z"}),
            )
            .expect("edge");
        journal
            .append(
                "edge.retract",
                &json!({"from": "asset:fern", "type": "relates", "to": "project:flora"}),
            )
            .expect("retract");
    }

    fn options(q: &str) -> TaskEntryOptions {
        TaskEntryOptions {
            q: q.to_string(),
            ..TaskEntryOptions::default()
        }
    }

    #[test]
    fn persistent_path_matches_replay_path_exactly() {
        let dir = tempfile::tempdir().expect("tempdir");
        seed(dir.path());

        let legacy = task_entry(dir.path(), &options("orchid")).expect("legacy query");

        crate::index::build(dir.path()).expect("index build");
        let persistent = task_entry(dir.path(), &options("orchid")).expect("persistent query");

        assert_eq!(legacy, persistent, "both query paths must agree exactly");
        assert_eq!(
            persistent["total"], 2,
            "the atlas and the mixed-case master are the candidates"
        );
    }

    #[test]
    fn as_of_expiry_agrees_between_the_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        seed(dir.path());

        let mut opts = options("flora");
        opts.as_of = Some("2020-06-01T00:00:00Z".to_string());
        let legacy = task_entry(dir.path(), &opts).expect("legacy query");

        crate::index::build(dir.path()).expect("index build");
        let persistent = task_entry(dir.path(), &opts).expect("persistent query");

        assert_eq!(legacy, persistent, "as_of edge filtering must agree");
    }

    #[test]
    fn journal_growth_reports_staleness_instead_of_silence() {
        let dir = tempfile::tempdir().expect("tempdir");
        seed(dir.path());
        crate::index::build(dir.path()).expect("index build");

        // The journal grows after the build: the index predates this node.
        let journal = Journal::open(dir.path()).expect("journal");
        journal
            .append(
                "node.upsert",
                &json!({"id": "asset:sequoia", "type": "Asset", "label": "sequoia register"}),
            )
            .expect("append");

        let out = task_entry(dir.path(), &options("sequoia")).expect("query");
        assert!(
            out.get("index_stale").is_some(),
            "a query the index cannot see must say so: {out}"
        );
        assert!(
            out["index_stale"]["journal_bytes_ahead"]
                .as_u64()
                .unwrap_or(0)
                > 0,
            "the payload reports how far the journal ran ahead"
        );
    }

    #[test]
    fn corrupt_derived_files_fall_back_to_replay() {
        let dir = tempfile::tempdir().expect("tempdir");
        seed(dir.path());

        let legacy = task_entry(dir.path(), &options("orchid")).expect("legacy query");

        crate::index::build(dir.path()).expect("index build");
        std::fs::write(
            dir.path().join(".innen").join("index.redb"),
            b"not a redb database at all",
        )
        .expect("corrupt the derived index");

        let out = task_entry(dir.path(), &options("orchid")).expect("query after corruption");
        assert_eq!(
            legacy, out,
            "a corrupt derived index degrades to the replay path, never to an error"
        );
    }
}
