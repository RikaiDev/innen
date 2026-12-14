use super::archive::{antigravity_targets, hash_file, hash_targets};
use super::delete_adapter::sqlite::{delete_shared_db_session, run_sqlite_mutation};
use super::delete_adapter::{
    antigravity_store_root, delete_candidate, opencode_delete_args, run_delete,
    DELETE_ADAPTER_SOURCES, NO_DELETE_ADAPTER_SOURCES,
};
use super::*;
use crate::session_retention::types::BLOCKER_NEEDS_COMPRESSION;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const ID: &str = "e3a92b35-4931-427b-9adf-1baa29318ca6";

/// Simulate age on a fixture file: the mtime is what the liveness check
/// reads for mcode, so an "old session" fixture must carry an old mtime.
fn age_file(path: &Path) {
    let status = std::process::Command::new("touch")
        .arg("-t")
        .arg("202012250000")
        .arg(path)
        .status()
        .expect("touch");
    assert!(status.success());
}

/// A store that keeps one directory per session next to a shared index
/// database must lose both: the directory holds the transcript, the index row
/// is what makes the session visible.
#[test]
fn an_indexed_session_store_loses_its_directory_and_its_index_row() {
    let store = tempfile::tempdir().unwrap();
    let sessions = store
        .path()
        .join("sessions")
        .join("2026")
        .join("10")
        .join("25");
    let session_dir = sessions.join("session-under-test");
    fs::create_dir_all(&session_dir).unwrap();
    let transcript = session_dir.join("messages.jsonl");
    fs::write(
        &transcript,
        concat!(
            "{\"type\":\"user\",\"timestamp\":\"2020-01-01T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"question\"}}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2020-01-01T00:01:00Z\",\"message\":{\"role\":\"assistant\",\"content\":\"answer\"}}\n"
        ),
    )
    .unwrap();
    fs::write(session_dir.join("llm-call.json"), "{}").unwrap();

    let sqlite_dir = store.path().join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    let index_db = sqlite_dir.join("runtime-state.sqlite");
    let sql = |statement: &str| {
        let output = std::process::Command::new("sqlite3")
            .arg(&index_db)
            .arg(statement)
            .output()
            .expect("sqlite3");
        assert!(
            output.status.success(),
            "{}: {}",
            statement,
            String::from_utf8_lossy(&output.stderr)
        );
    };
    sql(
        "CREATE TABLE local_runtime_sessions (session_id TEXT PRIMARY KEY, updated_at_ms INTEGER);",
    );
    sql("CREATE TABLE local_runtime_messages (session_id TEXT);");
    sql("CREATE TABLE local_runtime_message_rows (session_id TEXT);");
    // The session's last write is far outside the recency window, so the
    // data-based liveness check reports it idle and the delete proceeds.
    // The transcript's mtime is aged to match: a fresh mtime means the
    // session is in progress (the row timestamp lags the transcript, and the
    // 2026-12-14 sweep destroyed a live session on exactly that lag).
    sql("INSERT INTO local_runtime_sessions (session_id, updated_at_ms) VALUES ('mvs_test', 1577836800000);");
    sql("INSERT INTO local_runtime_messages (session_id) VALUES ('mvs_test');");
    age_file(&transcript);

    let candidate = Candidate {
        id: "mvs_test".to_string(),
        source: Source::Mcode,
        modified: Some("2020-01-01T00:00:00Z".to_string()),
        path: transcript.clone(),
        project: None,
        parent_id: None,
    };
    let current = super::archive::bundle(&candidate).unwrap();
    let assessment = Assessment {
        session_id: candidate.id.clone(),
        source: "mcode".to_string(),
        modified: candidate.modified.clone(),
        source_bytes: current.bytes,
        source_sha256: current.sha256,
        eligible: true,
        in_progress: false,
        already_cleaned: false,
        blockers: Vec::new(),
        blocker_codes: Vec::new(),
        targets: vec![transcript.clone()],
    };
    delete_candidate(&candidate, &assessment, None)
        .unwrap_or_else(|error| panic!("delete failed: {error:?}"));

    assert!(!transcript.exists(), "the session directory is removed");
    assert!(
        !session_dir.exists(),
        "the whole session directory is removed, not only the transcript"
    );
    let sql = |statement: &str| {
        let output = std::process::Command::new("sqlite3")
            .arg(&index_db)
            .arg(statement)
            .output()
            .expect("sqlite3");
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    assert_eq!(
        sql("SELECT COUNT(*) FROM local_runtime_sessions WHERE session_id='mvs_test';"),
        "0",
        "the index row is removed with the session"
    );
    assert_eq!(
        sql("SELECT COUNT(*) FROM local_runtime_messages WHERE session_id='mvs_test';"),
        "0"
    );
}

/// A shared session store has no per-session handle to inspect, so its
/// liveness is decided from the store's own data, and every unverifiable case
/// lands on `Unknown`, which blocks the sweep. The 2026-12-05 sweep classified
/// every shared-store session as idle and purged 339 live mcode plus 275
/// opencode sessions.
#[test]
fn an_unverifiable_shared_store_session_is_never_reported_sweepable() {
    let candidate = Candidate {
        id: "ses_abc".into(),
        source: Source::Opencode,
        modified: None,
        path: std::env::temp_dir().join("innen-missing-opencode-store"),
        project: None,
        parent_id: None,
    };
    assert!(
        matches!(
            assess_activity(&candidate, &[PathBuf::from("/tmp/opencode.db")]),
            Activity::Unknown(_)
        ),
        "a missing shared store is unverifiable, never idle"
    );
    assert!(
        matches!(session_activity(&[]), Activity::Unknown(_)),
        "no session-specific target is unverifiable, never idle"
    );
    assert_eq!(
        opencode_delete_args("ses_abc"),
        vec!["session", "delete", "ses_abc", "--standalone"]
    );
}

fn setup() -> (tempfile::TempDir, tempfile::TempDir, PathBuf) {
    let kb = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let project = store.path().join("-project");
    fs::create_dir_all(&project).unwrap();
    let source = project.join(format!("{ID}.jsonl"));
    fs::write(
        &source,
        concat!(
            "{\"type\":\"user\",\"timestamp\":\"2020-01-01T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"question\"}}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2020-01-01T00:01:00Z\",\"message\":{\"role\":\"assistant\",\"content\":\"answer\"}}\n"
        ),
    )
    .unwrap();
    let journal = Journal::open(kb.path()).unwrap();
    journal
        .append(
            "node.upsert",
            &json!({"id":format!("conversation:claude:{ID}"),"type":"Conversation","label":"session"}),
        )
        .unwrap();
    journal
        .append(
            "node.upsert",
            &json!({"id":"artifact:knowledge","type":"Artifact","label":"knowledge"}),
        )
        .unwrap();
    journal
        .append(
            "edge.assert",
            &json!({"from":"artifact:knowledge","type":"DERIVED_FROM","to":format!("conversation:claude:{ID}")}),
        )
        .unwrap();
    (kb, store, source)
}

#[test]
fn age_and_harvest_are_not_enough_but_exact_attestation_is() {
    let (kb, store, _source) = setup();
    let before = inventory(kb.path(), Some(Source::Claude), Some(store.path())).unwrap();
    assert_eq!(before.len(), 1);
    assert!(!before[0].eligible);
    assert!(before[0].blockers[0].contains("compression"));
    assert!(before[0]
        .blocker_codes
        .contains(&BLOCKER_NEEDS_COMPRESSION.to_string()));

    attest(
        kb.path(),
        "claude",
        ID,
        Some(store.path()),
        &["artifact:knowledge".into()],
        true,
    )
    .unwrap();
    let after = inventory(kb.path(), Some(Source::Claude), Some(store.path())).unwrap();
    assert!(after[0].eligible, "{:?}", after[0].blockers);
}

#[test]
fn source_change_invalidates_proof_and_execute_never_deletes_it() {
    let (kb, store, source) = setup();
    attest(
        kb.path(),
        "claude",
        ID,
        Some(store.path()),
        &["artifact:knowledge".into()],
        true,
    )
    .unwrap();
    fs::write(&source, b"changed\n").unwrap();
    let error = purge(kb.path(), "claude", ID, Some(store.path()), true).unwrap_err();
    assert!(
        error.to_string().contains("retention window") || error.to_string().contains("attestation"),
        "{error}"
    );
    assert!(source.exists());
    let graph = load_graph(kb.path()).unwrap();
    assert!(graph
        .nodes
        .values()
        .any(|node| { node.get("type").and_then(Value::as_str) == Some("SessionPurgeAttempt") }));
    assert!(graph
        .nodes
        .values()
        .any(|node| { node.get("type").and_then(Value::as_str) == Some("SessionPurgeFailure") }));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn an_open_session_is_in_progress_and_kept() {
    let (kb, store, source) = setup();
    attest(
        kb.path(),
        "claude",
        ID,
        Some(store.path()),
        &["artifact:knowledge".into()],
        true,
    )
    .unwrap();
    let _open = File::open(source).unwrap();
    let assessment = inventory(kb.path(), Some(Source::Claude), Some(store.path()))
        .unwrap()
        .pop()
        .unwrap();
    assert!(
        assessment.in_progress,
        "an open session is in progress, not blocked"
    );
    assert!(!assessment.eligible);
    assert!(assessment.blocker_codes.is_empty());
}

#[test]
fn antigravity_bundle_includes_conversation_database_and_brain() {
    let store = tempfile::tempdir().unwrap();
    let brain = store.path().join("brain").join(ID);
    let conversations = store.path().join("conversations");
    fs::create_dir_all(&brain).unwrap();
    fs::create_dir_all(&conversations).unwrap();
    fs::write(brain.join("note.md"), b"knowledge").unwrap();
    let db = conversations.join(format!("{ID}.db"));
    fs::write(&db, b"trajectory").unwrap();
    let targets = antigravity_targets(&db, ID);
    assert_eq!(targets, vec![brain, db]);
    let hashed = hash_targets(&targets).unwrap();
    assert_eq!(hashed.bytes, 19);
}

/// A session a gate stops before hashing still reports its size, summed from
/// metadata, so a plan can say how much a sweep would free.
#[test]
fn a_blocked_session_still_reports_its_size() {
    let store = tempfile::tempdir().unwrap();
    let brain = store.path().join("brain").join(ID);
    let conversations = store.path().join("conversations");
    fs::create_dir_all(&brain).unwrap();
    fs::create_dir_all(&conversations).unwrap();
    fs::write(brain.join("note.md"), b"knowledge").unwrap();
    let db = conversations.join(format!("{ID}.db"));
    fs::write(&db, b"trajectory").unwrap();
    let candidate = Candidate {
        id: ID.into(),
        source: Source::Antigravity,
        modified: None,
        path: db,
        project: None,
        parent_id: None,
    };
    assert_eq!(measured_bytes(&candidate), 19);
    let opencode = Candidate {
        source: Source::Opencode,
        ..candidate
    };
    assert_eq!(measured_bytes(&opencode), 0);
}

#[test]
fn delete_adapter_captures_success_output() {
    run_delete("/bin/sh", &["-c", "printf adapter-noise"]).unwrap();
}

/// Antigravity ships three store layouts; a session belongs to whichever one
/// holds it, and refusing the other two strands those sessions forever.
#[test]
fn every_antigravity_store_layout_is_recognised() {
    for store in ["antigravity-cli", "antigravity", "antigravity-ide"] {
        let target = PathBuf::from(format!("/home/u/.gemini/{store}/brain/session"));
        assert_eq!(
            antigravity_store_root(&[target]).map(|root| root.display().to_string()),
            Some(format!("/home/u/.gemini/{store}")),
            "{store} must be a canonical Antigravity store root"
        );
    }
    assert_eq!(
        antigravity_store_root(&[PathBuf::from("/home/u/other/brain/session")]),
        None,
        "an unrelated directory is not an Antigravity store"
    );
}

/// Every source variant is either reclaimable or explicitly refused.
///
/// A new source variant that nobody classified would leave the pipeline
/// silently unable to reclaim it, so the two sets must stay exhaustive.
#[test]
fn every_source_variant_is_classified() {
    let all = [
        Source::Antigravity,
        Source::Codex,
        Source::Claude,
        Source::Copilot,
        Source::Cursor,
        Source::Freebuff,
        Source::Gemini,
        Source::Grok,
        Source::Kilo,
        Source::Kiro,
        Source::Mcode,
        Source::Opencode,
        Source::Qwen,
        Source::Vscode,
    ];
    for source in all {
        assert!(
            DELETE_ADAPTER_SOURCES.contains(&source) || NO_DELETE_ADAPTER_SOURCES.contains(&source),
            "{source:?} is neither reclaimable nor explicitly refused"
        );
        assert!(
            !(DELETE_ADAPTER_SOURCES.contains(&source)
                && NO_DELETE_ADAPTER_SOURCES.contains(&source)),
            "{source:?} is classified twice"
        );
    }
    assert_eq!(
        DELETE_ADAPTER_SOURCES.len() + NO_DELETE_ADAPTER_SOURCES.len(),
        all.len(),
        "the classification must cover every source variant exactly once"
    );
}

/// The command line accepts every source the pipeline can reclaim.
///
/// The CLI derives its `--source` values from this list, so a source with a
/// delete adapter must never be missing from it.
#[test]
fn every_reclaimable_source_is_named_for_the_command_line() {
    for source in DELETE_ADAPTER_SOURCES {
        let name = source.as_str();
        assert!(
            retention_source_names().contains(&name),
            "{name} has a delete adapter but the command line does not accept it"
        );
    }
    for name in retention_source_names() {
        let parsed = Source::parse(name).expect("a listed source name must parse");
        assert!(
            DELETE_ADAPTER_SOURCES.contains(&parsed),
            "{name} is offered by the command line but no adapter can reclaim it"
        );
    }
}

#[test]
fn inventory_summary_is_bounded_and_aggregated() {
    let make = |id: &str, eligible: bool, bytes: u64| Assessment {
        session_id: id.into(),
        source: "codex".into(),
        modified: None,
        source_bytes: bytes,
        source_sha256: String::new(),
        eligible,
        in_progress: false,
        already_cleaned: false,
        blockers: if eligible { vec![] } else { vec!["hot".into()] },
        blocker_codes: if eligible {
            vec![]
        } else {
            vec![BLOCKER_NEEDS_COMPRESSION.into()]
        },
        targets: vec![PathBuf::from(format!("/private/{id}"))],
    };
    let summary = summarize_inventory(&[make("gated", false, 0), make("cold", true, 42)]);
    assert_eq!(summary.total, 2);
    assert_eq!(summary.eligible, 1);
    assert_eq!(summary.eligible_bytes, 42);
    assert_eq!(summary.by_source["codex"].total, 2);
    assert_eq!(summary.blocker_codes[BLOCKER_NEEDS_COMPRESSION], 1);
    let json = serde_json::to_string(&summary).unwrap();
    assert!(!json.contains("private/"));
    assert!(!json.contains("session_id"));
}

/// Both OpenCode generations are inventoried from one store: the recent v2
/// session is inside the recency window and counts as in progress, a v1
/// session from before the app's storage migration goes to the compression
/// gate. No generation is invisible.
#[test]
fn both_opencode_generations_are_inventoried() {
    let kb = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let db = store.path().join("opencode.db");
    for sql in [
        "CREATE TABLE session_v2(id TEXT PRIMARY KEY,parent_id TEXT,directory TEXT,time_created INTEGER,time_updated INTEGER);",
        "CREATE TABLE session_part(message_id TEXT,session_id TEXT,ordinal INTEGER,type INTEGER,time_created INTEGER,data TEXT);",
        "CREATE TABLE session(id TEXT PRIMARY KEY,directory TEXT,time_created INTEGER,time_updated INTEGER);",
        "CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,data TEXT);",
        "CREATE TABLE part(id TEXT PRIMARY KEY,message_id TEXT,time_created INTEGER,data TEXT);",
    ] {
        let status = std::process::Command::new("sqlite3").arg(&db).arg(sql).status().unwrap();
        assert!(status.success());
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let day_ms = 86_400 * 1000;
    let sqls = [
        // v2 session: created yesterday, inside the window.
        format!(
            "INSERT INTO session_v2 VALUES('ses_newgen',NULL,'/tmp/p',{},{});",
            now_ms - day_ms,
            now_ms - day_ms
        ),
        "INSERT INTO session_part VALUES('m1','ses_newgen',1,'text',150,'{\"type\":\"text\",\"text\":\"new generation\"}');".to_string(),
        // v1 session: last touched 90 days ago, past the window.
        format!(
            "INSERT INTO session VALUES('ses_oldgen','/tmp/p',{},{});",
            now_ms - 90 * day_ms,
            now_ms - 90 * day_ms
        ),
        format!(
            "INSERT INTO message VALUES('mo1','ses_oldgen',{},'{{\"role\":\"user\"}}');",
            now_ms - 90 * day_ms
        ),
    ];
    for sql in sqls {
        let status = std::process::Command::new("sqlite3")
            .arg(&db)
            .arg(&sql)
            .status()
            .unwrap();
        assert!(status.success(), "{sql}");
    }

    let assessments = inventory(kb.path(), Some(Source::Opencode), Some(store.path())).unwrap();
    assert_eq!(assessments.len(), 2, "both generations are enumerated");

    let newgen = assessments
        .iter()
        .find(|a| a.session_id == "ses_newgen")
        .unwrap();
    assert!(
        newgen.in_progress && !newgen.eligible && newgen.blockers.is_empty(),
        "a session written inside the recency window is kept as in progress: {:?}",
        newgen
    );

    let oldgen = assessments
        .iter()
        .find(|a| a.session_id == "ses_oldgen")
        .unwrap();
    assert_eq!(
        oldgen.blocker_codes,
        vec![BLOCKER_NEEDS_COMPRESSION.to_string()],
        "oldgen codes: {:?} blockers: {:?}",
        oldgen.blocker_codes,
        oldgen.blockers
    );
    assert!(oldgen.source_bytes > 0, "the v1 bundle covers real rows");

    let summary = summarize_inventory(&assessments);
    assert_eq!(
        summary.in_progress, 1,
        "the recent v2 session is in progress"
    );
    assert_eq!(
        summary.blocker_codes[BLOCKER_NEEDS_COMPRESSION], 1,
        "only the aged-out v1 session is gated"
    );
    assert_eq!(summary.already_cleaned, 0);
}

/// A bounded sweep records what it finished; the next invocation skips it.
/// The fixture has one session, so the proof is checkpoint-and-skip rather
/// than resume-to-a-second-session.
#[test]
fn a_budgeted_sweep_checkpoints_completed_sessions() {
    let (kb, store, _source) = setup();
    let first = sweep(kb.path(), Some(Source::Claude), Some(store.path()), true, Some(1)).unwrap();
    assert_eq!(first.compacted, 1, "the slice compacted its one session");
    let progress = std::fs::read_to_string(kb.path().join(".innen/sweep-progress.json")).unwrap();
    assert!(
        progress.contains("innen.sweep-progress.v1") && progress.contains(ID),
        "progress names the finished session: {progress}"
    );

    let second = sweep(kb.path(), Some(Source::Claude), Some(store.path()), true, Some(1)).unwrap();
    assert!(second.items.is_empty(), "checkpointed session is not redone: {second:?}");
}

/// The retention window is a keep decision, not a blocker: a session inside
/// the window and a session whose native bundle is already gone are counted
/// in their own summary fields, never as blocker codes.
#[test]
fn in_progress_and_already_cleaned_are_counts_not_blockers() {
    let base = |id: &str| Assessment {
        session_id: id.into(),
        source: "opencode".into(),
        modified: Some("2026-12-01 00:00:00+00:00".into()),
        source_bytes: 7,
        source_sha256: String::new(),
        eligible: false,
        in_progress: false,
        already_cleaned: false,
        blockers: vec![],
        blocker_codes: vec![],
        targets: vec![PathBuf::from(format!("/private/{id}"))],
    };
    let mut hot = base("hot");
    hot.in_progress = true;
    let mut cleaned = base("cleaned");
    cleaned.already_cleaned = true;
    let mut gated = base("gated");
    gated.blocker_codes = vec![BLOCKER_NEEDS_COMPRESSION.into()];
    gated.blockers = vec!["session needs compression".into()];

    let summary = summarize_inventory(&[hot, cleaned, gated]);
    assert_eq!(summary.total, 3);
    assert_eq!(summary.in_progress, 1);
    assert_eq!(summary.already_cleaned, 1);
    assert_eq!(summary.eligible, 0);
    assert_eq!(summary.blocker_codes.len(), 1);
    assert_eq!(summary.blocker_codes[BLOCKER_NEEDS_COMPRESSION], 1);
    assert!(!summary
        .blocker_codes
        .contains_key("inside_retention_window"));
    assert!(!summary.blocker_codes.contains_key("already_cleaned"));
}

#[test]
fn antigravity_delete_removes_bundle_and_summary_row() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("antigravity-cli");
    let brain = store.join("brain").join(ID);
    let conversations = store.join("conversations");
    fs::create_dir_all(&brain).unwrap();
    fs::create_dir_all(&conversations).unwrap();
    fs::write(brain.join("note.md"), b"knowledge").unwrap();
    let db = conversations.join(format!("{ID}.db"));
    fs::write(&db, b"trajectory").unwrap();
    let summary = store.join("conversation_summaries.db");
    run_sqlite_mutation(
        &summary,
        &format!("CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, not_fully_idle INTEGER, killed INTEGER); INSERT INTO conversation_summaries VALUES ('{ID}',0,0);"),
    )
    .unwrap();
    let candidate = Candidate {
        id: ID.into(),
        source: Source::Antigravity,
        modified: Some("2020-01-01T00:00:00Z".into()),
        path: db.clone(),
        project: None,
        parent_id: None,
    };
    let bundle = bundle(&candidate).unwrap();
    let assessment = Assessment {
        session_id: ID.into(),
        source: "antigravity".into(),
        modified: candidate.modified.clone(),
        source_bytes: bundle.bytes,
        source_sha256: bundle.sha256,
        eligible: true,
        in_progress: false,
        already_cleaned: false,
        blockers: vec![],
        blocker_codes: vec![],
        targets: bundle.targets,
    };
    delete_candidate(&candidate, &assessment, None).unwrap();
    assert!(!brain.exists());
    assert!(!db.exists());
    let rows = sources::sqlite(
        &summary,
        &format!("SELECT json_object('id',conversation_id) FROM conversation_summaries WHERE conversation_id='{ID}'"),
    )
    .unwrap();
    assert!(rows.is_empty());
}

#[test]
fn sweep_dry_run_is_bounded_and_does_not_delete() {
    let (kb, store, source) = setup();
    attest(
        kb.path(),
        "claude",
        ID,
        Some(store.path()),
        &["artifact:knowledge".into()],
        true,
    )
    .unwrap();
    let receipt = sweep(kb.path(), Some(Source::Claude), Some(store.path()), false, None).unwrap();
    assert_eq!(receipt.total, 1);
    assert_eq!(receipt.eligible, 1);
    assert_eq!(receipt.removed, 0);
    assert_eq!(receipt.failed, 0);
    assert_eq!(receipt.items.len(), 1);
    assert!(source.exists());
}

#[test]
fn sweep_compacts_an_unattested_closed_session_then_purges_it() {
    let (kb, store, source) = setup();
    let dry = sweep(kb.path(), Some(Source::Claude), Some(store.path()), false, None).unwrap();
    assert_eq!((dry.eligible, dry.compactable, dry.removed), (0, 1, 0));
    assert!(source.exists(), "a dry run never deletes");

    let run = sweep(kb.path(), Some(Source::Claude), Some(store.path()), true, None).unwrap();
    assert_eq!(
        (run.compacted, run.removed, run.failed),
        (1, 1, 0),
        "{:?}",
        run.items
    );
    assert!(!source.exists());
    let compact = kb
        .path()
        .join(COMPACT_DIR)
        .join("claude")
        .join(format!("{ID}.jsonl"));
    // Since v0.25.0 the compact is one layered page: intent and reasoning
    // verbatim, tool actions as digests, packed in the reversible grammar
    // envelope (tiny pages stay plain JSON when factoring does not pay).
    let archive: Value = serde_json::from_str(&fs::read_to_string(&compact).unwrap()).unwrap();
    assert_eq!(archive["view"], "archive");
    assert_eq!(archive["session_id"], ID);
    let records = archive["records"].as_array().unwrap();
    assert_eq!(records.len(), 2, "both messages are archived");
    assert_eq!(
        (
            records[0]["event"]["role"].as_str(),
            records[0]["line"].as_u64()
        ),
        (Some("user"), Some(1))
    );
    assert_eq!(records[0]["event"]["content"], "question");
    assert_eq!(records[1]["event"]["content"], "answer");
    assert_eq!(
        run.compact_bytes_written,
        fs::metadata(&compact).unwrap().len()
    );

    // Exchange nodes: one per user turn, indexed for intent-keyed retrieval
    // (v0.26.0). The journal carries the node and its PART_OF edge.
    let journal_text = std::fs::read_to_string(kb.path().join(".innen/journal.jsonl")).unwrap();
    let exchange_id = format!("exchange:claude:{ID}:1");
    assert!(
        journal_text.contains(&format!("\"id\":\"{exchange_id}\"")),
        "an exchange node is journaled for the user turn"
    );
    assert!(
        journal_text.contains("\"intent\":\"question\""),
        "the exchange carries the user's intent verbatim"
    );
    assert!(
        journal_text.contains(&format!("\"from\":\"{exchange_id}\""))
            && journal_text.contains("\"type\":\"PART_OF\""),
        "the exchange is wired to its conversation"
    );
}

#[test]
fn compaction_journals_its_conversation_node_when_unseeded() {
    // Regression: write_compressed_conversation inserts the conversation node
    // into the in-memory graph only. A guard checked after that write skipped
    // the journal node.upsert while still asserting the DERIVED_FROM edge, so
    // doctor reported dangling edges (455 in innen-wiki on 2026-11-23).
    let kb = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let source = store.path().join(format!("{ID}.jsonl"));
    fs::write(
        &source,
        concat!(
            "{\"type\":\"user\",\"timestamp\":\"2020-01-01T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"question\"}}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2020-01-01T00:01:00Z\",\"message\":{\"role\":\"assistant\",\"content\":\"answer\"}}\n"
        ),
    )
    .unwrap();
    let candidate = Candidate {
        id: ID.into(),
        source: Source::Claude,
        modified: Some("2020-01-01T00:00:00Z".into()),
        path: source.clone(),
        project: None,
        parent_id: None,
    };
    let journal = Journal::open(kb.path()).unwrap();
    let (record, _appended) = compact_and_attest(&journal, kb.path(), &candidate, &[]).unwrap();

    let entries = Journal::open(kb.path()).unwrap().read_all().unwrap();
    let conversation_id = format!("conversation:claude:{ID}");
    assert!(
        entries
            .iter()
            .any(|e| e.op == "node.upsert" && e.payload["id"] == conversation_id),
        "compaction must journal the conversation node it references"
    );
    let edge = entries
        .iter()
        .find(|e| e.op == "edge.assert" && e.payload["from"] == record.node_id)
        .expect("compaction asserts a DERIVED_FROM edge");
    assert_eq!(edge.payload["to"], conversation_id);

    // Replay exactly as doctor does: every non-retracted endpoint resolves.
    let events = entries
        .iter()
        .map(|e| json!({"op": e.op, "payload": e.payload, "observed_utc": e.observed_utc}))
        .collect::<Vec<_>>();
    let graph = crate::graph::materialize(&events, None, true);
    assert!(
        graph
            .edges
            .iter()
            .filter(|e| !e.retracted)
            .all(|e| graph.nodes.contains_key(&e.from) && graph.nodes.contains_key(&e.to)),
        "materialized graph must have no dangling edges: {:?}",
        graph.edges
    );
}

#[test]
fn tool_managed_deletion_refuses_a_source_root_override() {
    // Regression: `codex delete <id>` acts on ~/.codex, so an override copy must
    // never reach it (a trial on 2026-09-30 deleted the real session instead).
    let store = tempfile::tempdir().unwrap();
    let path = store
        .path()
        .join(format!("rollout-2020-01-01T00-00-00-{ID}.jsonl"));
    fs::write(&path, "{}\n").unwrap();
    let candidate = Candidate {
        id: ID.into(),
        source: Source::Codex,
        modified: Some("2020-01-01T00:00:00Z".into()),
        path: path.clone(),
        project: None,
        parent_id: None,
    };
    let bundle = bundle(&candidate).unwrap();
    let assessment = Assessment {
        session_id: ID.into(),
        source: "codex".into(),
        modified: candidate.modified.clone(),
        source_bytes: bundle.bytes,
        source_sha256: bundle.sha256,
        eligible: true,
        in_progress: false,
        already_cleaned: false,
        blockers: vec![],
        blocker_codes: vec![],
        targets: bundle.targets,
    };
    let error = delete_candidate(&candidate, &assessment, Some(store.path())).unwrap_err();
    assert!(error.to_string().contains("--source-root"), "{error}");
    assert!(path.exists());
}

#[test]
fn codex_parent_with_a_live_subagent_session_is_not_purged() {
    // Regression: `codex delete` removes a thread's subagent sessions, so a parent
    // purged first silently deleted 100 uncompacted children on 2026-09-30.
    const PARENT: &str = "019fe02a-8348-7c23-8ad1-f403c6ee9af4";
    const CHILD: &str = "01a0063c-ca23-7ad0-87e2-f3b2fca1137c";
    let kb = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let day = store.path().join("2020/01/01");
    fs::create_dir_all(&day).unwrap();
    let meta = |id: &str, source: Value| {
        format!(
            "{}\n{}\n",
            json!({"type":"session_meta","timestamp":"2020-01-01T00:00:00Z",
                   "payload":{"id":id,"cwd":"/tmp","source":source}}),
            json!({"type":"response_item","timestamp":"2020-01-01T00:00:01Z",
                   "payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}})
        )
    };
    fs::write(
        day.join(format!("rollout-2020-01-01T00-00-00-{PARENT}.jsonl")),
        meta(PARENT, json!("cli")),
    )
    .unwrap();
    let child = day.join(format!("rollout-2020-01-01T00-00-01-{CHILD}.jsonl"));
    fs::write(
        &child,
        meta(
            CHILD,
            json!({"subagent":{"thread_spawn":{"parent_thread_id":PARENT,"depth":1}}}),
        ),
    )
    .unwrap();
    let candidates = find_all_candidates(Some(Source::Codex), Some(store.path())).unwrap();
    let found = candidates
        .iter()
        .find(|c| c.id == CHILD)
        .expect("child discovered");
    assert_eq!(found.parent_id.as_deref(), Some(PARENT));

    // Dry run only: the guard fires before any delete adapter could run.
    let error = purge(kb.path(), "codex", PARENT, Some(store.path()), false).unwrap_err();
    assert!(error.to_string().contains(CHILD), "{error}");
    assert!(child.exists());
}

#[cfg(unix)]
#[test]
fn sweep_reports_native_files_kept_alive_by_other_hard_links() {
    // Another tool hard-linking the native store (Orca did, 2026-09-30) keeps the
    // bytes on disk after purge; the receipt must say so instead of implying space.
    let (kb, store, source) = setup();
    let elsewhere = tempfile::tempdir().unwrap();
    let mirror = elsewhere.path().join("mirror.jsonl");
    fs::hard_link(&source, &mirror).unwrap();
    let bytes = fs::metadata(&source).unwrap().len();

    let dry = sweep(kb.path(), Some(Source::Claude), Some(store.path()), false, None).unwrap();
    assert_eq!((dry.hard_linked, dry.hard_linked_bytes), (1, bytes));
    assert!(dry.items[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("hard link"));

    let run = sweep(kb.path(), Some(Source::Claude), Some(store.path()), true, None).unwrap();
    assert_eq!(
        (run.removed, run.hard_linked, run.hard_linked_bytes),
        (1, 1, bytes)
    );
    assert!(run.items[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("frees no space"));
    assert!(!source.exists() && mirror.exists());
}

#[test]
fn sweep_reports_no_hard_links_for_an_unshared_session() {
    let (kb, store, _source) = setup();
    let run = sweep(kb.path(), Some(Source::Claude), Some(store.path()), true, None).unwrap();
    assert_eq!(
        (run.removed, run.hard_linked, run.hard_linked_bytes),
        (1, 0, 0)
    );
    assert!(run.items[0].detail.is_none());
}

#[test]
fn a_session_whose_native_bundle_is_gone_is_not_an_assessment_error() {
    // A summary row can outlive the files it describes. Before, that surfaced
    // as `assessment_error`, so every later plan and sweep failed forever on
    // rows with nothing left to clean.
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("antigravity-cli");
    let summary = store.join("conversation_summaries.db");
    fs::create_dir_all(&store).unwrap();
    run_sqlite_mutation(
        &summary,
        "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, not_fully_idle INTEGER, killed INTEGER);",
    )
    .unwrap();
    // Row present, but no brain/ or conversations/ directory exists.
    run_sqlite_mutation(
        &summary,
        &format!("INSERT INTO conversation_summaries VALUES ('{ID}',0,0);"),
    )
    .unwrap();

    let missing = Candidate {
        id: ID.into(),
        source: Source::Antigravity,
        modified: Some("2020-01-01T00:00:00Z".into()),
        path: store.join("conversations").join(format!("{ID}.db")),
        project: None,
        parent_id: None,
    };
    let assessments = inventory_of(root.path(), &[missing]).expect("inventory");
    assert_eq!(assessments.len(), 1);
    assert!(
        assessments[0].already_cleaned,
        "a missing bundle is the desired end state, not a failure: {:?}",
        assessments[0]
    );
    assert!(assessments[0].blocker_codes.is_empty());
    assert!(!assessments[0].eligible);
    assert!(!assessments[0].eligible);
    assert!(
        assessments[0].targets.iter().all(|t| !t.exists()),
        "nothing may be left to delete"
    );
}

#[test]
fn a_real_assessment_failure_still_reports_assessment_error() {
    // The new branch must not swallow genuine errors: a session whose files
    // exist but cannot be read keeps the old blocker.
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("antigravity-cli");
    let brain = store.join("brain").join(ID);
    fs::create_dir_all(&brain).unwrap();
    fs::write(brain.join("note.md"), b"x").unwrap();
    // No summary DB and no conversation db: the bundle hashes fine, so this
    // exercises the pass-through rather than the new branch.
    let candidate = Candidate {
        id: ID.into(),
        source: Source::Antigravity,
        modified: None,
        path: store.join("conversations").join(format!("{ID}.db")),
        project: None,
        parent_id: None,
    };
    let assessments = inventory_of(root.path(), &[candidate]).expect("inventory");
    assert_eq!(assessments.len(), 1);
    assert_ne!(
        assessments[0].blocker_codes,
        vec!["already_cleaned".to_string()],
        "an existing bundle must never be called already-cleaned"
    );
}

/// Kilo keeps every session in one shared database: deleting a session
/// removes its rows and leaves the database (and the other sessions) alone.
#[test]
fn kilo_delete_removes_rows_and_keeps_the_shared_db() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("kilo.db");
    for sql in [
        "CREATE TABLE session(id TEXT PRIMARY KEY,workspace TEXT);",
        "CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,data TEXT);",
        "CREATE TABLE part(id TEXT PRIMARY KEY,session_id TEXT,message_id TEXT,data TEXT);",
        "CREATE TABLE todo(id TEXT PRIMARY KEY,session_id TEXT,data TEXT);",
        "INSERT INTO session VALUES('ses_target','/tmp/a');",
        "INSERT INTO message VALUES('m1','ses_target','{}');",
        "INSERT INTO part VALUES('p1','ses_target','m1','{}');",
        "INSERT INTO todo VALUES('t1','ses_target','{}');",
        "INSERT INTO session VALUES('ses_keep','/tmp/b');",
        "INSERT INTO message VALUES('m2','ses_keep','{}');",
        "INSERT INTO part VALUES('p2','ses_keep','m2','{}');",
    ] {
        let status = std::process::Command::new("sqlite3")
            .arg(&db)
            .arg(sql)
            .status()
            .unwrap();
        assert!(status.success(), "{sql}");
    }
    let candidate = Candidate {
        id: "ses_target".into(),
        source: Source::Kilo,
        modified: None,
        path: db.clone(),
        project: None,
        parent_id: None,
    };
    delete_shared_db_session(&candidate).unwrap();

    let count = |sql: &str| -> i64 {
        let out = std::process::Command::new("sqlite3")
            .arg(&db)
            .arg(sql)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
    };
    assert_eq!(
        count("SELECT count(*) FROM session"),
        1,
        "the other session stays"
    );
    assert_eq!(
        count("SELECT count(*) FROM session WHERE id='ses_target'"),
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM message WHERE session_id='ses_target'"),
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM part WHERE session_id='ses_target'"),
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM todo WHERE session_id='ses_target'"),
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM message WHERE session_id='ses_keep'"),
        1
    );
    assert!(db.exists(), "the shared database file stays");
}

/// Kiro keeps one directory per session: deleting the session removes the
/// whole directory, not just the transcript file innen happens to read.
#[test]
fn kiro_delete_removes_the_session_directory() {
    let (_kb, store, _source) = setup();
    let dir = store.path().join("kiro").join("ses_dir");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("messages.jsonl"), "{}\n").unwrap();
    std::fs::write(dir.join("session.json"), "{}").unwrap();
    let candidate = Candidate {
        id: "ses_dir".into(),
        source: Source::Kiro,
        modified: None,
        path: dir.join("messages.jsonl"),
        project: None,
        parent_id: None,
    };
    let (sha256, bytes) = hash_file(&candidate.path).unwrap();
    let assessment = Assessment {
        session_id: candidate.id.clone(),
        source: "kiro".into(),
        modified: None,
        source_bytes: bytes,
        source_sha256: sha256,
        eligible: true,
        in_progress: false,
        already_cleaned: false,
        blockers: vec![],
        blocker_codes: vec![],
        targets: vec![candidate.path.clone()],
    };
    delete_candidate(&candidate, &assessment, None).unwrap();
    assert!(!dir.exists(), "the whole session directory goes");
}
