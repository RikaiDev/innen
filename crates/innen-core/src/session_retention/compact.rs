//! Compaction: the zero-token retention output for a closed native session.
//!
//! Keeps only the user/assistant dialogue (with original source line numbers
//! for evidence expansion) and drops tool output, file dumps and attachments,
//! which are almost all of a native session's bytes and are never needed to
//! continue work. The compact transcript becomes the knowledge node that
//! authorizes purging the native bundle.
//!
//! Additionally creates a compressed Conversation node with semantic extraction
//! (decisions, code changes, blockers, handoffs, requirements) for RAG retrieval.

use super::*;
use crate::conversation::compress::{
    compress_conversation, graph_write::write_compressed_conversation as write_compressed,
    CompressInput,
};
use crate::conversation::sources::Located;
use std::io::Write;

/// Directory, relative to the knowledge-base root, holding compact transcripts.
/// It lives under the gitignored harvest inbox: private transcripts never enter Git.
pub const COMPACT_DIR: &str = "00-inbox/harvest/compact";

/// Where one compaction's wall time went. The sweep reports these per
/// session: the wall time is the sum of the parts, and a background job that
/// cannot say where its minutes go cannot be made cheap.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct CompactTimings {
    pub bundle_before_ms: u64,
    pub dialogue_ms: u64,
    pub bundle_after_ms: u64,
    pub coverage_gate_ms: u64,
    pub compress_ms: u64,
    pub graph_ms: u64,
    pub total_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompactRecord {
    pub node_id: String,
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
    pub messages: usize,
    pub source_sha256: String,
    pub source_bytes: u64,
    #[serde(default)]
    pub timings: CompactTimings,
}

/// Write the compact transcript and record conversation, compact-transcript,
/// provenance edge and retention proof in the journal. Refuses when the native
/// session is active or its bytes change while compacting.
pub(super) fn compact_and_attest(
    journal: &Journal,
    root: &Path,
    candidate: &Candidate,
    index: &crate::session_retention::support::SessionEventIndex,
    events: &[Value],
) -> Result<(CompactRecord, Vec<(String, Value)>), Error> {
    let started = std::time::Instant::now();
    let mut timings = CompactTimings::default();
    let before = bundle(candidate)?;
    timings.bundle_before_ms = started.elapsed().as_millis() as u64;
    match assess_activity(candidate, &before.targets, None) {
        Activity::Idle => {}
        Activity::Active => {
            return Err(Error::Proof(
                "native session has an open file handle".into(),
            ))
        }
        Activity::Unknown(detail) => {
            return Err(Error::Proof(format!(
                "native session activity could not be verified: {detail}"
            )))
        }
    }
    let source = candidate.source.as_str();
    let dir = root.join(COMPACT_DIR).join(source);
    fs::create_dir_all(&dir).map_err(|error| io(&dir, error))?;
    let path = dir.join(format!("{}.jsonl", candidate.id));
    let partial = dir.join(format!("{}.jsonl.partial", candidate.id));
    let located = Located {
        source: candidate.source,
        path: candidate.path.clone(),
    };

    let mut warnings: Vec<String> = Vec::new();
    let dialogue_started = std::time::Instant::now();
    let result = (|| -> Result<(u64, usize, usize, layers::Layered, String), Error> {
        // Layered build: intent and reasoning verbatim, tool actions as
        // evidence digests (owner contract 2026-12-05, #1).
        let mut layered = layers::Layered::default();
        crate::conversation::stream_dialogue(
            &located,
            &candidate.id,
            &mut warnings,
            |line, event| {
                layers::fold(
                    &mut layered,
                    line,
                    event["role"].as_str().unwrap_or(""),
                    event["content"].as_str().unwrap_or(""),
                    None,
                );
                Ok(())
            },
        )
        .map_err(|error| Error::Conversation(error.to_string()))?;
        let user_messages = layered.accounting.user_lines;

        let page = layers::pack(
            &candidate.id,
            candidate.source,
            &located.path,
            None,
            &layered.records,
            &warnings,
        );
        let mut file = File::create(&partial).map_err(|error| io(&partial, error))?;
        let mut hasher = Sha256::new();
        let encoded = serde_json::to_vec(&page).expect("archive page serializes");
        file.write_all(&encoded)
            .map_err(|error| crate::conversation::ReadError(error.to_string()))?;
        hasher.update(&encoded);
        let bytes = encoded.len() as u64;
        let messages = layered.records.len();
        file.sync_all().map_err(|error| io(&partial, error))?;
        Ok((
            bytes,
            messages,
            user_messages,
            layered,
            hex(&hasher.finalize()),
        ))
    })();
    let (bytes, messages, user_messages, layered, sha256) = match result {
        Ok(value) => value,
        Err(error) => {
            let _ = fs::remove_file(&partial);
            return Err(error);
        }
    };
    timings.dialogue_ms = dialogue_started.elapsed().as_millis() as u64;
    let bundle_started = std::time::Instant::now();
    let after = bundle(candidate)?;
    timings.bundle_after_ms = bundle_started.elapsed().as_millis() as u64;
    if after.sha256 != before.sha256 {
        let _ = fs::remove_file(&partial);
        return Err(Error::Proof(
            "native session changed while compacting".into(),
        ));
    }
    // Coverage gate: the store must not give up bytes the read layer never
    // saw. The 2026-12-05 reader regression hid every user message from the
    // part-only projection while the store held 56; the compact attested as
    // complete and the purge destroyed the originals. A short extraction now
    // refuses the compact, which keeps the session and surfaces the failure.
    let gate_started = std::time::Instant::now();
    let native_floor = native_user_message_floor(&located, &candidate.id)?;
    timings.coverage_gate_ms = gate_started.elapsed().as_millis() as u64;
    if let Some(native) = native_floor {
        if (user_messages as u64) < native {
            let _ = fs::remove_file(&partial);
            return Err(Error::Proof(format!(
                "dialogue extraction covered {user_messages} of {native} user messages; \
                 refusing to compact and purge a partially read session"
            )));
        }
    }
    fs::rename(&partial, &path).map_err(|error| io(&path, error))?;

    // Create compressed conversation with semantic extraction
    let conversation_id = format!("conversation:{source}:{}", candidate.id);
    let records = crate::conversation::read_all_dialogue(&located, &candidate.id)?;
    if records.is_empty() {
        // An empty dialogue means the read layer cannot see this session's
        // content (a storage generation the reader does not support, not an
        // empty session). Attesting nothing and purging the native bytes
        // would destroy the conversation for zero value, so this is a hard
        // failure the sweep reports per item; the session stays due and is
        // retried once the read layer understands it.
        return Err(Error::Proof(
            "dialogue read produced no records; refusing to compact and purge a session the read layer cannot see".into(),
        ));
    }
    let latest_checkpoint =
        crate::conversation::checkpoint::latest_checkpoint_for_session(root, &candidate.id)?;
    let compress_started = std::time::Instant::now();
    let compressed = compress_conversation(CompressInput {
        session_id: &candidate.id,
        source: candidate.source,
        project: candidate.project.as_deref().unwrap_or("unknown"),
        records: &records,
        source_sha256: &before.sha256,
        source_bytes: before.bytes,
        session_closed: true,
        latest_checkpoint: latest_checkpoint.as_ref(),
    })?;
    timings.compress_ms = compress_started.elapsed().as_millis() as u64;
    let graph_started = std::time::Instant::now();
    let mut graph = crate::session_retention::support::session_graph_from_index(
        index,
        events,
        &[],
        &candidate.id,
    );
    timings.graph_ms = graph_started.elapsed().as_millis() as u64;
    // `write_compressed_conversation` inserts the conversation node into the
    // in-memory graph without journaling it. Snapshot journal-backed presence
    // first: checking after the write always sees the node as present and
    // silently skips its `node.upsert` while the edge below is still asserted.
    let conversation_known = graph.nodes.contains_key(&conversation_id);
    write_compressed(&mut graph, &compressed)?;

    let node_id = format!(
        "compact-transcript:{source}:{}:{}",
        candidate.id,
        &sha256[..16]
    );
    let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
    // The caller owns the single sweep-wide journal handle: opening here ran a
    // whole-journal quarantine scan per session (~1.3 GB re-read × 533).
    let mut appended: Vec<(String, Value)> = Vec::new();
    let mut append = |op: &str, payload: Value| -> Result<(), Error> {
        let id = journal
            .append(op, &payload)
            .map_err(|error| Error::Journal(error.to_string()))?;
        // The purge's session graph materializes the fresh events on top of
        // the indexed snapshot: the text carries the session id, the event
        // carries the node and the edge.
        let observed_utc = observed_utc_now();
        let text = json!({
            "id": id, "observed_utc": observed_utc, "op": op, "payload": payload.clone(),
        })
        .to_string();
        let event = json!({
            "id": id, "op": op, "payload": payload, "observed_utc": observed_utc,
        });
        appended.push((text, event));
        Ok(())
    };
    if !conversation_known {
        append(
            "node.upsert",
            json!({
                "id": conversation_id, "type": "Conversation",
                "label": format!("{source} session {}", candidate.id),
                "provenance": "innen retention sweep",
                "project": candidate.project, "modified": candidate.modified,
            }),
        )?;
    }
    append(
        "node.upsert",
        json!({
            "id": node_id, "type": "CompactTranscript",
            "label": format!("compact transcript {source}:{}", candidate.id),
            "provenance": "innen retention sweep",
            "path": relative, "sha256": sha256, "bytes": bytes, "messages": messages,
            "source_sha256": before.sha256, "source_bytes": before.bytes,
            "observed_utc": observed_utc_now(),
            "warnings": warnings,
        }),
    )?;
    // The recall bridge, at compaction time: one exchange node per user
    // intent (verbatim) plus the assistant conclusion and the page pointer,
    // so an agent's question hits the intent directly instead of hunting
    // through the L1 page. Best effort — a failed exchange journal never
    // fails the compaction; the backfill fills the gap.
    {
        let exchange_records: Vec<(i64, String, String)> = layered
            .records
            .iter()
            .map(|record| {
                (
                    record.line as i64,
                    record
                        .event
                        .get("role")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    record
                        .event
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                )
            })
            .collect();
        let mut exchange_append = |op: &str, payload: &Value| {
            append(op, payload.clone())
                .map(|_| ())
                .map_err(|error| error.to_string())
        };
        if let Err(error) = crate::harvest::exchanges::journal_exchanges(
            &mut exchange_append,
            source,
            &candidate.id,
            &exchange_records,
            &relative.to_string_lossy(),
        ) {
            eprintln!("warning: exchange journaling for {}: {error}", candidate.id);
        }
    }
    append(
        "edge.assert",
        json!({"from": node_id, "type": "DERIVED_FROM", "to": conversation_id}),
    )?;

    // Exchange nodes: one per user turn — the retrieval granularity of the
    // graph (v0.26.0, #1). The intent is verbatim; the response is the last
    // reasoning line's leading text with a pointer back to the archive, so
    // nodes stay small and the full exchange loads on demand.
    struct ExchangeDraft {
        open_line: usize,
        intent: Value,
        response: Option<Value>,
        response_line: usize,
        actions: usize,
    }
    let mut exchanges: Vec<ExchangeDraft> = Vec::new();
    for record in &layered.records {
        match record.layer {
            layers::Layer::Intent => exchanges.push(ExchangeDraft {
                open_line: record.line,
                intent: record.event.clone(),
                response: None,
                response_line: record.line,
                actions: 0,
            }),
            layers::Layer::Reasoning => match exchanges.last_mut() {
                Some(last) => {
                    last.response = Some(record.event.clone());
                    last.response_line = record.line;
                }
                None => exchanges.push(ExchangeDraft {
                    open_line: record.line,
                    intent: record.event.clone(),
                    response: Some(record.event.clone()),
                    response_line: record.line,
                    actions: 0,
                }),
            },
            layers::Layer::Action => match exchanges.last_mut() {
                Some(last) => last.actions += 1,
                None => exchanges.push(ExchangeDraft {
                    open_line: record.line,
                    intent: json!({}),
                    response: None,
                    response_line: record.line,
                    actions: 1,
                }),
            },
        }
    }
    for exchange in &exchanges {
        let exchange_id = format!("exchange:{source}:{}:{}", candidate.id, exchange.open_line);
        let response = exchange
            .response
            .as_ref()
            .and_then(|event| event["content"].as_str())
            .map(|content| {
                content
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(300)
                    .collect::<String>()
            });
        append(
            "node.upsert",
            json!({
                "id": exchange_id,
                "type": "Exchange",
                "label": format!("exchange {source}:{}:{}", candidate.id, exchange.open_line),
                "intent": exchange.intent["content"].as_str().unwrap_or(""),
                "response": response,
                "response_line": exchange.response_line,
                "actions": exchange.actions,
                "session_id": candidate.id,
                "provenance": "innen layered compaction",
            }),
        )?;
        append(
            "edge.assert",
            json!({"from": exchange_id, "type": "PART_OF", "to": conversation_id}),
        )?;
    }
    append(
        "node.upsert",
        json!({
            "id": format!("session-retention:{source}:{}:{}", candidate.id, &before.sha256[..16]),
            "type": "SessionRetentionReceipt",
            "label": format!("compact retention proof {source}:{}", candidate.id),
            "provenance": "innen retention sweep (compact)",
            "schema": SCHEMA,
            "session_id": candidate.id, "source": source,
            "source_sha256": before.sha256, "source_bytes": before.bytes,
            "source_fingerprint": source_fingerprint(&before.targets),
            "knowledge_node_ids": [node_id],
            "extraction_complete": true, "session_closed": true,
            "observed_utc": observed_utc_now(),
        }),
    )?;
    timings.total_ms = started.elapsed().as_millis() as u64;
    Ok((
        CompactRecord {
            node_id,
            path: relative,
            sha256,
            bytes,
            messages,
            source_sha256: before.sha256,
            source_bytes: before.bytes,
            timings,
        },
        appended,
    ))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The store-side user-message count for database-backed sources; `None` when
/// the source has no store-side floor to compare against (file-backed stores
/// are already covered by the byte digest).
fn native_user_message_floor(located: &Located, id: &str) -> Result<Option<u64>, Error> {
    let count = match located.source {
        Source::Opencode => {
            crate::conversation::sources::native_user_message_count(&located.path, id)
        }
        Source::Kilo => {
            crate::conversation::sources::kilo_db::native_user_message_count(&located.path, id)
        }
        _ => Ok(None),
    };
    count.map_err(|error| Error::Conversation(error.to_string()))
}
