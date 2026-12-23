use super::archive::{antigravity_targets, hash_file, hash_targets};
use super::delete_adapter::sqlite::{
    delete_shared_db_session, delete_shared_db_sessions, run_sqlite_mutation,
};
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
            assess_activity(&candidate, &[PathBuf::from("/tmp/opencode.db")], None),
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
    let first = sweep(
        kb.path(),
        Some(Source::Claude),
        Some(store.path()),
        true,
        Some(1),
    )
    .unwrap();
    assert_eq!(first.compacted, 1, "the slice compacted its one session");
    let progress = std::fs::read_to_string(kb.path().join(".innen/sweep-progress.json")).unwrap();
    assert!(
        progress.contains("innen.sweep-progress.v1") && progress.contains(ID),
        "progress names the finished session: {progress}"
    );

    let second = sweep(
        kb.path(),
        Some(Source::Claude),
        Some(store.path()),
        true,
        Some(1),
    )
    .unwrap();
    assert!(
        second.items.is_empty(),
        "checkpointed session is not redone: {second:?}"
    );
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
    let receipt = sweep(
        kb.path(),
        Some(Source::Claude),
        Some(store.path()),
        false,
        None,
    )
    .unwrap();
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
    let dry = sweep(
        kb.path(),
        Some(Source::Claude),
        Some(store.path()),
        false,
        None,
    )
    .unwrap();
    assert_eq!((dry.eligible, dry.compactable, dry.removed), (0, 1, 0));
    assert!(source.exists(), "a dry run never deletes");

    let run = sweep(
        kb.path(),
        Some(Source::Claude),
        Some(store.path()),
        true,
        None,
    )
    .unwrap();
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
    // (v0.26.0). The journal carries the node and its belongs_to edge.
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
            && journal_text.contains("\"type\":\"belongs_to\""),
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
    // The sweep scopes a session's graph from the indexed journal snapshot;
    // this fixture starts with an empty journal.
    let events: Vec<Value> = Vec::new();
    let index = SessionEventIndex::build(&events, std::slice::from_ref(&candidate.id));
    let (record, _appended) =
        compact_and_attest(&journal, kb.path(), &candidate, &index, &events).unwrap();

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

    let dry = sweep(
        kb.path(),
        Some(Source::Claude),
        Some(store.path()),
        false,
        None,
    )
    .unwrap();
    assert_eq!((dry.hard_linked, dry.hard_linked_bytes), (1, bytes));
    assert!(dry.items[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("hard link"));

    let run = sweep(
        kb.path(),
        Some(Source::Claude),
        Some(store.path()),
        true,
        None,
    )
    .unwrap();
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
    let run = sweep(
        kb.path(),
        Some(Source::Claude),
        Some(store.path()),
        true,
        None,
    )
    .unwrap();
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
    let facts = SharedFacts::build(std::slice::from_ref(&missing));
    let assessments = inventory_of(root.path(), &[missing], &facts).expect("inventory");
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
    let facts = SharedFacts::build(std::slice::from_ref(&candidate));
    let assessments = inventory_of(root.path(), &[candidate], &facts).expect("inventory");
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

/// A shared store's own schema decides which tables hold the session's rows.
///
/// Copilot grew `assistant_usage_events`, the hand-written table list never
/// mentioned it, and 497 rows survived the delete — the purge failed on
/// 2026-12-16. A table nobody listed must still be cleared.
#[test]
fn a_shared_store_purge_clears_every_session_keyed_table() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("session-store.db");
    let session_dir = root
        .path()
        .join("sessions")
        .join("f3853ecd-4bbc-4b1b-afd5-0e31f868b42c");
    fs::create_dir_all(&session_dir).unwrap();
    let transcript = session_dir.join("transcript.jsonl");
    fs::write(&transcript, "{}\n").unwrap();
    for sql in [
        "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT);",
        "CREATE TABLE turns (id TEXT PRIMARY KEY, session_id TEXT);",
        // The table that drifted out of the hand-written list.
        "CREATE TABLE assistant_usage_events (id TEXT PRIMARY KEY, session_id TEXT, tokens INTEGER);",
        "INSERT INTO sessions VALUES ('f3853ecd-4bbc-4b1b-afd5-0e31f868b42c','/tmp');",
        "INSERT INTO turns VALUES ('t1','f3853ecd-4bbc-4b1b-afd5-0e31f868b42c');",
        "INSERT INTO assistant_usage_events VALUES ('u1','f3853ecd-4bbc-4b1b-afd5-0e31f868b42c',7);",
    ] {
        let status = std::process::Command::new("sqlite3")
            .arg(&db)
            .arg(sql)
            .status()
            .unwrap();
        assert!(status.success(), "{sql}");
    }
    let candidate = Candidate {
        id: "f3853ecd-4bbc-4b1b-afd5-0e31f868b42c".into(),
        source: Source::Copilot,
        modified: None,
        path: transcript.clone(),
        project: None,
        parent_id: None,
    };
    let (sha256, bytes) = hash_file(&candidate.path).unwrap();
    let assessment = Assessment {
        session_id: candidate.id.clone(),
        source: "copilot".into(),
        modified: None,
        source_bytes: bytes,
        source_sha256: sha256,
        eligible: true,
        in_progress: false,
        already_cleaned: false,
        blockers: vec![],
        blocker_codes: vec![],
        targets: vec![transcript.clone()],
    };

    delete_candidate(&candidate, &assessment, None).unwrap();

    let count = |sql: &str| -> i64 {
        let out = std::process::Command::new("sqlite3")
            .arg(&db)
            .arg(sql)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
    };
    assert_eq!(
        count("SELECT count(*) FROM assistant_usage_events WHERE session_id='f3853ecd-4bbc-4b1b-afd5-0e31f868b42c'"),
        0,
        "a table nobody listed must not keep the session's rows"
    );
    assert_eq!(
        count("SELECT count(*) FROM turns WHERE session_id='f3853ecd-4bbc-4b1b-afd5-0e31f868b42c'"),
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM sessions WHERE id='f3853ecd-4bbc-4b1b-afd5-0e31f868b42c'"),
        0,
        "the session row goes last"
    );
    assert!(!session_dir.exists(), "the session directory goes");
}

/// A refused compaction is a failure the receipt must count.
///
/// The sweep's item said "failed" while the counter said 0: the refusal
/// happens before the purge step, so the counter never saw it. Measured on
/// the production knowledge base, 2026-12-17: five refused compactions and a
/// receipt that claimed zero failures.
#[test]
fn a_refused_compaction_is_counted_as_a_failure() {
    let kb = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let project = store.path().join("-project");
    fs::create_dir_all(&project).unwrap();
    // A transcript the read layer cannot see: no dialogue records.
    let source = project.join(format!("{ID}.jsonl"));
    fs::write(
        &source,
        "{\"type\":\"system\",\"timestamp\":\"2020-01-01T00:00:00Z\"}\n",
    )
    .unwrap();
    Journal::open(kb.path())
        .unwrap()
        .append(
            "node.upsert",
            &json!({"id":format!("conversation:claude:{ID}"),"type":"Conversation","label":"session"}),
        )
        .unwrap();

    let run = sweep(
        kb.path(),
        Some(Source::Claude),
        Some(store.path()),
        true,
        None,
    )
    .unwrap();
    assert_eq!(run.failed, 1, "the refusal is a failure: {:?}", run.items);
    assert_eq!(run.items.len(), 1);
    assert_eq!(run.items[0].status, "failed");
    assert!(run.items[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("dialogue read produced no records"));
    assert!(source.exists(), "a refused session is never purged");
}

/// The sweep scopes a session's graph from the indexed journal snapshot.
/// Before, it scanned every event's serialized text for the session id:
/// 1.33 GB per session, twice per session (42-111 s each, measured
/// 2026-12-16).
#[test]
fn the_session_index_scopes_a_session_by_structure() {
    let events = vec![
        json!({"op":"node.upsert","payload":{"id":"conversation:opencode:ses_alpha","type":"Conversation"},"observed_utc":"2026-01-01T00:00:00Z"}),
        json!({"op":"node.upsert","payload":{"id":"knowledge:decision:ses_alpha:h1","type":"Knowledge"},"observed_utc":"2026-01-01T00:00:01Z"}),
        json!({"op":"edge.assert","payload":{"from":"knowledge:decision:ses_alpha:h1","to":"conversation:opencode:ses_alpha","type":"DERIVED_FROM"},"observed_utc":"2026-01-01T00:00:02Z"}),
        json!({"op":"node.upsert","payload":{"id":"session-retention:opencode:ses_alpha:h2","session_id":"ses_alpha","source":"opencode"},"observed_utc":"2026-01-01T00:00:03Z"}),
        json!({"op":"node.upsert","payload":{"id":"conversation:opencode:ses_beta","type":"Conversation"},"observed_utc":"2026-01-01T00:00:04Z"}),
        // A prose mention is not a structural link: the text filter pulled
        // this node into the session's graph as a false positive (16 of 682
        // lines over a 9-session sample of the real journal).
        json!({"op":"node.upsert","payload":{"id":"artifact:notes","type":"Artifact","body":"saw ses_alpha once"},"observed_utc":"2026-01-01T00:00:05Z"}),
    ];
    let index = SessionEventIndex::build(&events, &["ses_alpha".into(), "ses_beta".into()]);

    let alpha = index.scoped("ses_alpha", &events);
    assert_eq!(alpha.len(), 4, "the session's own events: {alpha:?}");
    assert!(alpha
        .iter()
        .any(|event| event["payload"]["id"] == "conversation:opencode:ses_alpha"));
    assert!(alpha
        .iter()
        .any(|event| event["payload"]["id"] == "knowledge:decision:ses_alpha:h1"));
    assert!(alpha
        .iter()
        .any(|event| event["payload"]["id"] == "session-retention:opencode:ses_alpha:h2"));
    assert!(alpha.iter().any(|event| event["op"] == "edge.assert"));
    assert!(
        !alpha
            .iter()
            .any(|event| event["payload"]["id"] == "conversation:opencode:ses_beta"),
        "another session's node stays out"
    );
    assert!(
        !alpha
            .iter()
            .any(|event| event["payload"]["id"] == "artifact:notes"),
        "a prose mention is not a link"
    );

    let beta = index.scoped("ses_beta", &events);
    assert_eq!(beta.len(), 1, "the other session keeps its own event only");
}

/// A receipt names the knowledge nodes the session must keep. Those ids are
/// not always session-scoped, so the events that carry them join the scope.
#[test]
fn the_session_index_pulls_in_knowledge_nodes_named_by_the_receipt() {
    let events = vec![
        json!({"op":"node.upsert","payload":{"id":"session-retention:opencode:ses_alpha:h2","knowledge_node_ids":["knowledge:shared:abc"]},"observed_utc":"2026-01-01T00:00:00Z"}),
        json!({"op":"node.upsert","payload":{"id":"knowledge:shared:abc","type":"Knowledge"},"observed_utc":"2026-01-01T00:00:01Z"}),
        json!({"op":"node.upsert","payload":{"id":"knowledge:shared:unrelated","type":"Knowledge"},"observed_utc":"2026-01-01T00:00:02Z"}),
    ];
    let index = SessionEventIndex::build(&events, &["ses_alpha".into()]);
    let scoped = index.scoped("ses_alpha", &events);
    assert_eq!(
        scoped.len(),
        2,
        "the named knowledge node must be in scope: {scoped:?}"
    );
    assert!(scoped
        .iter()
        .any(|event| event["payload"]["id"] == "knowledge:shared:abc"));
    assert!(
        !scoped
            .iter()
            .any(|event| event["payload"]["id"] == "knowledge:shared:unrelated"),
        "an unnamed knowledge node stays out"
    );
}

/// The scoped events become the session's graph: its own nodes and the edges
/// between them, and nothing from another session.
#[test]
fn the_session_graph_holds_only_the_session_nodes() {
    let events = vec![
        json!({"op":"node.upsert","payload":{"id":"conversation:opencode:ses_alpha","type":"Conversation"},"observed_utc":"2026-01-01T00:00:00Z"}),
        json!({"op":"node.upsert","payload":{"id":"knowledge:decision:ses_alpha:h1","type":"Knowledge"},"observed_utc":"2026-01-01T00:00:01Z"}),
        json!({"op":"edge.assert","payload":{"from":"knowledge:decision:ses_alpha:h1","to":"conversation:opencode:ses_alpha","type":"DERIVED_FROM"},"observed_utc":"2026-01-01T00:00:02Z"}),
        json!({"op":"node.upsert","payload":{"id":"conversation:opencode:ses_beta","type":"Conversation"},"observed_utc":"2026-01-01T00:00:03Z"}),
    ];
    let index = SessionEventIndex::build(&events, &["ses_alpha".into(), "ses_beta".into()]);
    let graph = super::support::session_graph_from_index(&index, &events, &[], "ses_alpha");
    assert!(graph.nodes.contains_key("conversation:opencode:ses_alpha"));
    assert!(graph.nodes.contains_key("knowledge:decision:ses_alpha:h1"));
    assert!(!graph.nodes.contains_key("conversation:opencode:ses_beta"));
    assert_eq!(graph.edges.len(), 1);
    assert_eq!(graph.edges[0].from, "knowledge:decision:ses_alpha:h1");
    assert_eq!(graph.edges[0].to, "conversation:opencode:ses_alpha");
}

/// One shared store, many sessions: the delete is one transaction for the
/// whole store.
///
/// The per-session shape meant one connection and one fsync per session — 40
/// of each for a 40-session slice (measured 2026-12-17). The batch deletes
/// every listed session's rows in one `BEGIN IMMEDIATE … COMMIT` and leaves
/// the sessions it was not asked about untouched.
#[test]
fn a_shared_store_purge_batches_the_whole_store_in_one_transaction() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE session_v2(id TEXT PRIMARY KEY,parent_id TEXT,time_updated INTEGER);
         CREATE TABLE session_message(message_id TEXT PRIMARY KEY,session_id TEXT,data TEXT);
         CREATE TABLE todo(id TEXT PRIMARY KEY,session_id TEXT,content TEXT);",
    )
    .unwrap();
    for id in ["ses_one", "ses_two"] {
        conn.execute(
            "INSERT INTO session_v2 VALUES(?1, NULL, 0)",
            rusqlite::params![id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message VALUES(?1, ?2, '{}')",
            rusqlite::params![format!("m_{id}"), id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO todo VALUES(?1, ?2, 'x')",
            rusqlite::params![format!("t_{id}"), id],
        )
        .unwrap();
    }
    conn.execute("INSERT INTO session_v2 VALUES('ses_keep', NULL, 0)", [])
        .unwrap();
    conn.execute(
        "INSERT INTO session_message VALUES('m_keep', 'ses_keep', '{}')",
        [],
    )
    .unwrap();

    delete_shared_db_sessions(
        &db,
        &["session_v2".to_string()],
        &["ses_one".to_string(), "ses_two".to_string()],
    )
    .unwrap();

    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap() };
    assert_eq!(count("SELECT count(*) FROM session_v2"), 1);
    assert_eq!(
        count("SELECT count(*) FROM session_v2 WHERE id IN ('ses_one','ses_two')"),
        0,
        "the owner rows go"
    );
    assert_eq!(
        count("SELECT count(*) FROM session_message WHERE session_id IN ('ses_one','ses_two')"),
        0,
        "the child rows go"
    );
    assert_eq!(
        count("SELECT count(*) FROM todo WHERE session_id IN ('ses_one','ses_two')"),
        0,
        "every session-keyed table is cleared"
    );
    assert_eq!(
        count("SELECT count(*) FROM session_message WHERE session_id='ses_keep'"),
        1,
        "the session the batch was not asked about stays"
    );
}

/// The live generation's owner table is `session_v2`, not `session`.
///
/// The delete used to look for a table NAMED `session`, so opencode's live
/// rows survived every purge: the child rows went, the session row stayed,
/// and the store still listed the session (measured 2026-12-17).
#[test]
fn the_owner_table_is_found_by_its_shape_not_its_name() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE session_v2(id TEXT PRIMARY KEY,parent_id TEXT,time_updated INTEGER);
         CREATE TABLE session_message(message_id TEXT PRIMARY KEY,session_id TEXT,data TEXT);
         INSERT INTO session_v2 VALUES('ses_live', NULL, 0);
         INSERT INTO session_message VALUES('m1', 'ses_live', '{}');",
    )
    .unwrap();
    let candidate = Candidate {
        id: "ses_live".into(),
        source: Source::Opencode,
        modified: None,
        path: db.clone(),
        project: None,
        parent_id: None,
    };
    delete_shared_db_session(&candidate).unwrap();
    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap() };
    assert_eq!(count("SELECT count(*) FROM session_v2"), 0);
    assert_eq!(count("SELECT count(*) FROM session_message"), 0);
}

/// A session directory that holds the store's shared database must never be
/// removed.
///
/// When a store cannot resolve a session's own directory, the candidate's
/// path IS the shared database file; deleting "the session directory" then
/// means deleting the whole database directory, with every other session's
/// rows inside it (mcode's `sqlite/runtime-state.sqlite`, reachable through
/// `conversation/resume/mcode.rs`).
#[test]
fn a_session_directory_holding_the_shared_database_is_never_removed() {
    let root = tempfile::tempdir().unwrap();
    // mcode's layout: the shared database lives under `sqlite/` beside the
    // session's own files, and the fallback path can point at the store root.
    let store = root.path().join("store");
    let sqlite_dir = store.join("sqlite");
    fs::create_dir_all(&sqlite_dir).unwrap();
    let db = sqlite_dir.join("runtime-state.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE local_runtime_sessions(session_id TEXT PRIMARY KEY,updated_at_ms INTEGER);
         CREATE TABLE local_runtime_messages(id TEXT PRIMARY KEY,session_id TEXT,data TEXT);
         INSERT INTO local_runtime_sessions VALUES('mvs_target', 0);
         INSERT INTO local_runtime_messages VALUES('m1', 'mvs_target', '{}');",
    )
    .unwrap();
    drop(conn);
    // The candidate's path is the shared database itself: the "session
    // directory" then is the whole `sqlite/` directory.
    let candidate = Candidate {
        id: "mvs_target".into(),
        source: Source::Mcode,
        modified: None,
        path: db.clone(),
        project: None,
        parent_id: None,
    };
    let assessment = Assessment {
        session_id: candidate.id.clone(),
        source: "mcode".into(),
        modified: None,
        source_bytes: 1,
        source_sha256: "x".into(),
        eligible: true,
        in_progress: false,
        already_cleaned: false,
        blockers: vec![],
        blocker_codes: vec![],
        targets: vec![db.clone()],
    };
    let error = super::delete_adapter::indexed::delete_indexed_session(&candidate, &assessment)
        .expect_err("the shared database's directory must be refused");
    assert!(
        error.to_string().contains("shared database"),
        "the refusal names the reason: {error}"
    );
    assert!(db.exists(), "the shared database file is still there");
    assert!(
        sqlite_dir.exists(),
        "the directory holding the shared database is still there"
    );
    let rows: i64 = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row("SELECT count(*) FROM local_runtime_sessions", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1, "the refused delete touched no row");
}

/// One budget is the slice's total work.
///
/// The dispatch queue and the compaction queue used to take a budget each, so
/// `--budget 40` processed 80 sessions while the changelog promised "at most
/// N". The split gives each queue a share of the one budget and hands an
/// unused share back.
#[test]
fn one_budget_covers_both_queues() {
    assert_eq!(super::sweep::split_budget(Some(40), 100, 100), (20, 20));
    assert_eq!(super::sweep::split_budget(Some(40), 3, 100), (3, 37));
    // The regular queue cannot use its share, so the dispatch queue takes it:
    // the TOTAL is still the budget.
    assert_eq!(super::sweep::split_budget(Some(40), 100, 3), (37, 3));
    assert_eq!(super::sweep::split_budget(Some(40), 0, 100), (0, 40));
    assert_eq!(super::sweep::split_budget(Some(40), 10, 10), (10, 10));
    assert_eq!(super::sweep::split_budget(None, 10, 10), (10, 10));
    for (dispatch_len, regular_len) in [(0usize, 0usize), (1, 100), (100, 1), (25, 25)] {
        let (dispatch, regular) = super::sweep::split_budget(Some(40), dispatch_len, regular_len);
        assert_eq!(
            dispatch + regular,
            40.min(dispatch_len + regular_len),
            "the split stays inside the budget"
        );
        assert!(dispatch <= dispatch_len && regular <= regular_len);
    }
}

/// One store with every family shape the sweep has to tell apart.
fn family_store() -> tempfile::TempDir {
    let store = tempfile::tempdir().unwrap();
    let conn = rusqlite::Connection::open(store.path().join("opencode.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE session_v2(id TEXT PRIMARY KEY,parent_id TEXT,directory TEXT,time_created INTEGER,time_updated INTEGER);
         CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,data TEXT);
         CREATE TABLE session_part(id TEXT PRIMARY KEY,message_id TEXT,session_id TEXT,ordinal INTEGER,type TEXT,time_created INTEGER,data TEXT);",
    )
    .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let add = |id: &str, parent: Option<&str>, updated: i64, rows: &[(&str, &str)]| {
        conn.execute(
            "INSERT INTO session_v2 VALUES(?1,?2,'/tmp/p',1000,?3)",
            rusqlite::params![id, parent, updated],
        )
        .unwrap();
        for (seq, (kind, text)) in rows.iter().enumerate() {
            conn.execute(
                "INSERT INTO session_message VALUES(?1,?2,?3,?4,1000,?5)",
                rusqlite::params![
                    format!("{id}-{seq}"),
                    id,
                    kind,
                    seq as i64,
                    json!({ "text": text }).to_string()
                ],
            )
            .unwrap();
        }
    };
    let talk = [
        ("user", "Which port does the server use?"),
        ("assistant", "Port 3000"),
    ];
    let task = [("user", "Check the third file"), ("assistant", "done")];
    let template = [
        ("user", "Review one unit of the report against the rubric"),
        ("assistant", "ok"),
    ];
    add("ses_lead", None, 2000, &talk);
    add("ses_lead_a", Some("ses_lead"), 2000, &task);
    add("ses_lead_b", Some("ses_lead"), 2000, &task);
    add("ses_lead_b_deep", Some("ses_lead_b"), 2000, &task);
    // The template would make this one a dispatch; it dispatched another.
    add("ses_run_lead", None, 2000, &template);
    add("ses_run_lead_a", Some("ses_run_lead"), 2000, &task);
    for n in 1..=4 {
        add(&format!("ses_run{n}"), None, 2000, &template);
    }
    add("ses_busy", None, 2000, &talk);
    add("ses_busy_idle", Some("ses_busy"), 2000, &task);
    add("ses_busy_live", Some("ses_busy"), now, &task);
    add("ses_blank", None, 2000, &[("idle", "")]);
    add(
        "ses_worker",
        None,
        2000,
        &[
            ("user", "You are a bounded worker. Count the files."),
            ("assistant", "There are 7"),
        ],
    );
    store
}

/// The plan does not depend on how the work is sliced.
///
/// The sweep changes the store that it classifies. It used to classify again
/// on every invocation, so removing the children of a kept conversation made
/// the next slice remove the conversation, and a dry run named neither.
#[test]
fn a_dry_run_one_run_and_many_slices_agree_on_every_session() {
    let outcome = |receipt: &SweepReceipt, into: &mut BTreeMap<String, &'static str>| {
        for item in &receipt.items {
            let action = match item.status.as_str() {
                "dispatch-noise" | "aggregate-purged" => "drop",
                "compactable" | "eligible" | "removed" => "store",
                other => panic!("{}: {other} {:?}", item.session_id, item.detail),
            };
            assert!(into.insert(item.session_id.clone(), action).is_none());
        }
        assert!(
            receipt.unplanned_gone.is_empty(),
            "{:?}",
            receipt.unplanned_gone
        );
    };
    let run = |kb: &Path, store: &Path, execute, budget| {
        sweep(kb, Some(Source::Opencode), Some(store), execute, budget).unwrap()
    };

    let (kb, store) = (tempfile::tempdir().unwrap(), family_store());
    let (mut planned, mut at_once, mut sliced) =
        (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    let dry = run(kb.path(), store.path(), false, None);
    outcome(&dry, &mut planned);
    assert_eq!(dry.kept["a child session is kept"], 1, "{:?}", dry.kept);
    assert_eq!(dry.in_progress, 1);
    let expected: BTreeMap<String, &str> = [
        ("ses_lead", "store"),
        ("ses_lead_a", "drop"),
        ("ses_lead_b", "drop"),
        ("ses_lead_b_deep", "drop"),
        ("ses_run_lead", "store"),
        ("ses_run_lead_a", "drop"),
        ("ses_run1", "drop"),
        ("ses_run2", "drop"),
        ("ses_run3", "drop"),
        ("ses_run4", "drop"),
        ("ses_busy_idle", "drop"),
        ("ses_blank", "drop"),
        ("ses_worker", "store"),
    ]
    .into_iter()
    .map(|(id, action)| (id.to_string(), action))
    .collect();
    assert_eq!(planned, expected);

    let whole = run(kb.path(), store.path(), true, None);
    outcome(&whole, &mut at_once);
    assert_eq!(at_once, expected);
    assert_eq!(whole.index.as_deref(), Some("rebuilt"));
    assert_eq!(whole.upkeep.len(), 1);
    // Everything stored resumes, also the prompt that reads as harness text.
    for (id, action) in &expected {
        let brief = crate::conversation::resume::archived_brief(kb.path(), "opencode", id).unwrap();
        assert_eq!(brief.is_some(), *action == "store", "{id}");
    }

    let (kb, store) = (tempfile::tempdir().unwrap(), family_store());
    for _ in 0..40 {
        let slice = run(kb.path(), store.path(), true, Some(2));
        outcome(&slice, &mut sliced);
        if slice.remaining == 0 {
            break;
        }
    }
    assert_eq!(sliced, expected);
}

/// Freed pages go back to the disk, but never under a tool that is running.
#[test]
fn a_store_is_compacted_only_when_nobody_has_it_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE t(x BLOB);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<200)
         INSERT INTO t SELECT randomblob(4000) FROM n;
         DELETE FROM t;",
    )
    .unwrap();
    let held = super::upkeep::compact_store(&db);
    assert!(
        !held.compacted && held.bytes_after == held.bytes_before,
        "{held:?}"
    );
    drop(conn);
    let released = super::upkeep::compact_store(&db);
    assert!(released.compacted, "{released:?}");
    assert!(released.bytes_after < released.bytes_before / 4);
    assert!(
        !super::upkeep::compact_store(&db).compacted,
        "nothing left to reclaim"
    );
}

/// The receipt's counters are the item list's own counts.
///
/// The counters used to be atomics read once per depth group and added up: a
/// second group added the running total again, and the native-bytes counter
/// was never incremented at all.
#[test]
fn the_receipt_counters_match_its_items() {
    let kb = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let project = store.path().join("-project");
    fs::create_dir_all(&project).unwrap();
    // A transcript the read layer cannot see: the compaction is refused, so
    // the slice ends with one failed item.
    let source = project.join(format!("{ID}.jsonl"));
    fs::write(
        &source,
        "{\"type\":\"system\",\"timestamp\":\"2020-01-01T00:00:00Z\"}\n",
    )
    .unwrap();
    Journal::open(kb.path())
        .unwrap()
        .append(
            "node.upsert",
            &json!({"id":format!("conversation:claude:{ID}"),"type":"Conversation","label":"session"}),
        )
        .unwrap();

    let run = sweep(
        kb.path(),
        Some(Source::Claude),
        Some(store.path()),
        true,
        None,
    )
    .unwrap();
    let failed = run
        .items
        .iter()
        .filter(|item| item.status == "failed")
        .count();
    assert_eq!(run.failed, failed, "the counter matches the items");
    let purged = run
        .items
        .iter()
        .filter(|item| item.status == "removed" || item.status == "aggregate-purged")
        .count();
    assert_eq!(run.removed + run.aggregate_purged, purged);
    let bytes: u64 = run
        .items
        .iter()
        .filter(|item| item.status == "removed" || item.status == "aggregate-purged")
        .map(|item| item.source_bytes)
        .sum();
    assert_eq!(run.native_bytes_removed, bytes);
    // A failure is still owed work: the next slice retries it.
    assert!(run.remaining >= failed, "remaining: {}", run.remaining);
    assert!(run.sliced);
}

/// The demotion is part of the slice's measured time.
///
/// The phase clock started AFTER the demotion, so `phase_ms.demote` was
/// always 0 and the receipt could not say whether the background class was
/// actually entered.
#[test]
fn the_receipt_measures_the_demotion() {
    let kb = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let run = sweep(
        kb.path(),
        Some(Source::Claude),
        Some(store.path()),
        false,
        None,
    )
    .unwrap();
    assert!(
        run.phase_ms.contains_key("demote"),
        "the receipt names the demotion phase: {:?}",
        run.phase_ms
    );
}

/// The journal's repair path streams, and a whitespace-only line is corrupt.
///
/// A whitespace-only line is not valid JSON: skipping it left the invalid
/// line in the journal and the repair never saw it. The repair also used to
/// read the whole 1.33 GB file into one String beside the parsed events.
#[test]
fn a_whitespace_only_journal_line_is_quarantined() {
    let kb = tempfile::tempdir().unwrap();
    let journal = Journal::open(kb.path()).unwrap();
    journal
        .append(
            "node.upsert",
            &json!({"id":"conversation:claude:ses_ok","type":"Conversation"}),
        )
        .unwrap();
    // A line that is not valid JSON, surrounded by whitespace.
    let path = kb.path().join(".innen").join("journal.jsonl");
    let mut body = fs::read_to_string(&path).unwrap();
    body.push_str("   \n");
    fs::write(&path, body).unwrap();

    let (journal, events) = Journal::open_with_events(kb.path()).unwrap();
    assert_eq!(events.len(), 1, "the good event survives");
    let repaired = fs::read_to_string(&path).unwrap();
    assert!(
        !repaired.contains("   \n"),
        "the corrupt line is gone from the journal: {repaired:?}"
    );
    let quarantine_dir = kb.path().join(".innen").join("quarantine");
    let quarantined: String = fs::read_dir(&quarantine_dir)
        .unwrap()
        .flatten()
        .map(|entry| fs::read_to_string(entry.path()).unwrap_or_default())
        .collect();
    assert!(
        quarantined.contains("   "),
        "the corrupt line is quarantined: {quarantined:?}"
    );
    drop(journal);
}

/// The checkpoint is written AFTER the aggregate purge, and it leaves no
/// half-written file behind.
///
/// The checkpoint had a fixed `.partial` name: two sweeps running at once
/// wrote the same path, and one could rename it while the other still held
/// it open — the checkpoint then described a half-written slice. The write
/// now uses a unique temporary name, fsyncs it, and happens after the
/// aggregate purge, so a bulk-purged session is not re-triaged by the next
/// slice.
#[test]
fn the_checkpoint_records_the_aggregate_purge_and_leaves_no_partial_file() {
    let kb = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let db = store.path().join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE session_v2(id TEXT PRIMARY KEY,parent_id TEXT,directory TEXT,time_created INTEGER,time_updated INTEGER);
         CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,seq INTEGER,type INTEGER,time_created INTEGER,data TEXT);
         CREATE TABLE session_part(message_id TEXT,session_id TEXT,ordinal INTEGER,type INTEGER,time_created INTEGER,data TEXT);",
    )
    .unwrap();
    // An old session a dispatcher spawned: dispatch noise by its parent link,
    // and old enough to leave the recency window (2020, in epoch milliseconds).
    conn.execute(
        "INSERT INTO session_v2 VALUES('ses_noise','ses_dispatcher','/tmp/p',1000,2000)",
        [],
    )
    .unwrap();
    for n in 0..2 {
        conn.execute(
            "INSERT INTO session_message VALUES(?1,'ses_noise',?2,'text',1000,'{}')",
            rusqlite::params![format!("m{n}"), n],
        )
        .unwrap();
    }
    let run = sweep(
        kb.path(),
        Some(Source::Opencode),
        Some(store.path()),
        true,
        Some(1),
    )
    .unwrap();
    let purged = run
        .items
        .iter()
        .find(|item| item.session_id == "ses_noise")
        .unwrap_or_else(|| panic!("the session is in the receipt: {run:?}"));
    assert_eq!(
        purged.status, "aggregate-purged",
        "the dispatch run went under the aggregate record: {purged:?}"
    );
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM session_v2", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0, "the owner row is gone");
    let messages: i64 = conn
        .query_row("SELECT count(*) FROM session_message", [], |row| row.get(0))
        .unwrap();
    assert_eq!(messages, 0, "the session's rows are gone");

    // The checkpoint names the purged session: it is written after the
    // aggregate purge, so the next slice does not re-triage it. It lives in
    // the knowledge base's own state directory, `<root>/.innen/`.
    let checkpoint_dir = kb.path().join(".innen");
    let checkpoint =
        fs::read_to_string(checkpoint_dir.join("sweep-progress.json")).unwrap_or_else(|error| {
            panic!(
                "the checkpoint is missing: {error}; the state directory holds {:?}",
                fs::read_dir(&checkpoint_dir)
                    .map(|entries| entries
                        .flatten()
                        .map(|entry| entry.file_name().to_string_lossy().to_string())
                        .collect::<Vec<_>>())
                    .unwrap_or_else(|error| vec![format!("<unreadable: {error}>")])
            )
        });
    assert!(
        checkpoint.contains("ses_noise") && checkpoint.contains("innen.sweep-progress.v1"),
        "the checkpoint names the purged session: {checkpoint}"
    );
    // No half-written file is left behind.
    let leftovers: Vec<String> = fs::read_dir(&checkpoint_dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.contains("partial"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "the checkpoint leaves no temporary file behind: {leftovers:?}"
    );
}
