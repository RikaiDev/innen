//! Deleting an attested native bundle: re-assess, guard children, hand the
//! deletion to the source's own adapter, then journal what actually happened.

use super::*;

pub fn purge(
    root: &Path,
    source_name: &str,
    session_id: &str,
    source_root: Option<&Path>,
    execute: bool,
) -> Result<PurgeReceipt, Error> {
    let source = Source::parse(source_name).map_err(|error| Error::Proof(error.to_string()))?;
    let id = sources::validate_id(session_id).map_err(|error| Error::Proof(error.to_string()))?;
    let candidates = find_all_candidates(Some(source), source_root)
        .map_err(|error| Error::Conversation(error.to_string()))?;
    // One read, one parse: the journal's reader validates the file and hands
    // back the events the session graph is filtered from.
    let (journal, events) =
        Journal::open_with_events(root).map_err(|error| Error::Journal(error.to_string()))?;
    let index = crate::session_retention::support::SessionEventIndex::build(
        &events,
        std::slice::from_ref(&id),
    );
    let candidate = candidates
        .iter()
        .find(|candidate| candidate.id == id)
        .ok_or_else(|| Error::Proof(format!("session not found: {}:{id}", source.as_str())))?;
    purge_candidate(
        &journal,
        candidate,
        &candidates,
        source_root,
        execute,
        &JournalScope {
            index: &index,
            events: &events,
            appended: &[],
        },
    )
}

/// The journal state one purge reads.
///
/// The sweep holds one parsed snapshot for the whole run and hands each purge
/// the session's own freshly appended events; grouping them keeps the purge
/// signature about the session, not about the journal's plumbing.
pub(super) struct JournalScope<'a> {
    /// The journal's session index.
    pub index: &'a crate::session_retention::support::SessionEventIndex,
    /// The parsed journal snapshot.
    pub events: &'a [Value],
    /// The events this run just wrote for the session.
    pub appended: &'a [(String, Value)],
}

/// Purge one session of an already enumerated store (see [`inventory_of`]).
pub(super) fn purge_candidate(
    journal: &Journal,
    candidate: &Candidate,
    store: &[Candidate],
    source_root: Option<&Path>,
    execute: bool,
    scope: &JournalScope<'_>,
) -> Result<PurgeReceipt, Error> {
    let source = candidate.source;
    let session_id = candidate.id.as_str();
    // `codex delete` also removes a thread's subagent sessions: purge children first.
    if candidate.source == Source::Codex {
        let children = live_children(candidate, store);
        if !children.is_empty() {
            return Err(Error::Proof(format!(
                "codex delete would also remove child sessions; purge them first: {}",
                children.join(",")
            )));
        }
    }
    let attempt_id = if execute {
        Some(record_purge_attempt(journal, candidate)?)
    } else {
        None
    };
    let graph_started = std::time::Instant::now();
    let session_graph = crate::session_retention::support::session_graph_from_index(
        scope.index,
        scope.events,
        scope.appended,
        candidate.id.as_str(),
    );
    eprintln!(
        "{{\"session\":\"{}\",\"source\":\"{}\",\"step\":\"purge-graph\",\"ms\":{}}}",
        candidate.id,
        source.as_str(),
        graph_started.elapsed().as_millis()
    );
    let hash_index = build_hash_index(&session_graph);
    let assessment_index = AssessmentIndex::build(&session_graph);
    let assessment = match assess_candidate_with_graph(
        &session_graph,
        candidate,
        &hash_index,
        &assessment_index,
        None,
    ) {
        Ok(assessment) => assessment,
        Err(error) => {
            if let Some(id) = attempt_id.as_deref() {
                record_purge_failure(journal, id, candidate, &error.to_string())?;
            }
            return Err(error);
        }
    };
    if !assessment.eligible {
        // In-window and already-cleaned sessions carry no blockers by design,
        // so the refusal reason comes from the triage, not the blocker list.
        let reason = if assessment.already_cleaned {
            "native bundle already removed".to_string()
        } else if assessment.in_progress {
            "session is still in progress".to_string()
        } else if assessment.blockers.is_empty() {
            "not eligible".to_string()
        } else {
            assessment.blockers.join("; ")
        };
        let error = Error::Proof(reason);
        if let Some(id) = attempt_id.as_deref() {
            record_purge_failure(journal, id, candidate, &error.to_string())?;
        }
        return Err(error);
    }
    if !execute {
        let (other_hard_links, hard_linked_bytes) = hard_links(&assessment.targets);
        return Ok(PurgeReceipt {
            session_id: session_id.into(),
            source: source.as_str().into(),
            executed: false,
            deleted_targets: vec![],
            source_sha256: assessment.source_sha256,
            other_hard_links,
            hard_linked_bytes,
        });
    }
    let (other_hard_links, hard_linked_bytes) = hard_links(&assessment.targets);

    let deleted_targets = match delete_candidate(candidate, &assessment, source_root) {
        Ok(targets) => targets,
        Err(error) => {
            if let Some(id) = attempt_id.as_deref() {
                record_purge_failure(journal, id, candidate, &error.to_string())?;
            }
            return Err(error);
        }
    };
    let receipt = json!({
        "id": format!("session-purge:{}:{}:{}", source.as_str(), session_id, &assessment.source_sha256[..16]),
        "type": "SessionPurgeReceipt",
        "label": format!("purged {}:{}", source.as_str(), session_id),
        "provenance": "innen retention purge --execute",
        "schema": SCHEMA,
        "session_id": session_id,
        "source": source.as_str(),
        "source_sha256": assessment.source_sha256,
        "attempt_id": attempt_id,
        "parent_id": candidate.parent_id,
        "deleted_targets": deleted_targets,
        "observed_utc": observed_utc_now(),
    });
    journal
        .append("node.upsert", &receipt)
        .map_err(|error| Error::Journal(error.to_string()))?;
    Ok(PurgeReceipt {
        session_id: session_id.into(),
        source: source.as_str().into(),
        executed: true,
        deleted_targets: serde_json::from_value(receipt["deleted_targets"].clone())
            .unwrap_or_default(),
        source_sha256: assessment.source_sha256,
        other_hard_links,
        hard_linked_bytes,
    })
}

/// Children of `candidate` that still exist on disk; `store` may predate deletions.
fn live_children(candidate: &Candidate, store: &[Candidate]) -> Vec<String> {
    store
        .iter()
        .filter(|child| {
            child.parent_id.as_deref() == Some(candidate.id.as_str()) && child.path.exists()
        })
        .map(|child| child.id.clone())
        .collect()
}
