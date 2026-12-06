//! Retrieval telemetry: every query lands in `.innen/query-telemetry.jsonl`
//! with its hits — the training corpus for the JEV-style verification head.
//! The record is deliberately not a journal op: the graph must not grow from
//! searches.

use assert_cmd::Command;

#[test]
fn a_query_records_itself_and_its_hits_as_telemetry() {
    let kb = tempfile::tempdir().unwrap();
    // Seed an importable note in the harvest inbox, then ingest: the import
    // creates the journal and registers the note as a source. HOME is
    // overridden so the ingest's merged sweep sees no real stores (the
    // 2026-12-05 golden-test lesson).
    let inbox = kb.path().join("00-inbox/harvest");
    std::fs::create_dir_all(&inbox).unwrap();
    std::fs::write(
        inbox.join("jev-note.md"),
        "# jev notes\n\nJEV 是正確性決策模型，AUROC 0.9913。\n",
    )
    .unwrap();

    Command::cargo_bin("innen")
        .unwrap()
        .args(["--root", kb.path().to_str().unwrap(), "ingest"])
        .env("HOME", kb.path())
        .assert()
        .code(0);

    let assert = Command::cargo_bin("innen")
        .unwrap()
        .args([
            "--root",
            kb.path().to_str().unwrap(),
            "--format",
            "json",
            "query",
            "--q",
            "JEV 正確性決策模型",
        ])
        .env("HOME", kb.path())
        .assert()
        .code(0);

    let stdout = String::from_utf8_lossy(&assert.get_output().stdout).to_string();
    assert!(
        stdout.contains("JEV"),
        "the query hit the seeded page: {stdout}"
    );

    let telemetry = kb.path().join(".innen/query-telemetry.jsonl");
    let content = std::fs::read_to_string(&telemetry).expect("telemetry file exists");
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 1, "one query, one telemetry line");
    let record: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert!(
        record["user_request"].as_str().unwrap().contains("JEV"),
        "the user request is recorded verbatim"
    );
    assert!(record["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .any(|hit| {
            hit["label"]
                .as_str()
                .is_some_and(|label| label.contains("jev"))
        }));

    // The graph must not grow from searches: the journal holds no
    // node.upsert for the telemetry record.
    let journal =
        std::fs::read_to_string(kb.path().join(".innen/journal.jsonl")).unwrap_or_default();
    assert!(
        !journal.contains("query.record"),
        "telemetry is not a journal op"
    );
}

#[test]
fn an_unwritable_telemetry_file_never_fails_a_read() {
    let kb = tempfile::tempdir().unwrap();
    // A valid journal, but the telemetry file is read-only: the record is
    // skipped silently and the read still succeeds.
    let innen_dir = kb.path().join(".innen");
    std::fs::create_dir_all(&innen_dir).unwrap();
    std::fs::write(innen_dir.join("journal.jsonl"), "").unwrap();
    let telemetry = innen_dir.join("query-telemetry.jsonl");
    std::fs::write(&telemetry, "").unwrap();
    let mut perms = std::fs::metadata(&telemetry).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&telemetry, perms).unwrap();
    let assert = Command::cargo_bin("innen")
        .unwrap()
        .args([
            "--root",
            kb.path().to_str().unwrap(),
            "--format",
            "json",
            "query",
            "--q",
            "anything",
        ])
        .assert()
        .code(0);
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout).to_string();
    assert!(
        stdout.contains("resolution"),
        "the read still returns: {stdout}"
    );
}
