use super::activity::Activity;
use super::*;
use crate::session_retention::types::BLOCKER_NEEDS_COMPRESSION;

pub(super) fn assess_candidate(
    root: &Path,
    candidate: &Candidate,
) -> Result<Assessment, Error> {
    let graph = load_graph(root)?;
    assess_candidate_with_graph(&graph, candidate)
}

pub(super) fn assess_candidate_with_graph(
    graph: &crate::graph::Materialized,
    candidate: &Candidate,
) -> Result<Assessment, Error> {
    let targets = candidate_targets(candidate);
    if !targets.iter().any(|target| target.exists()) {
        // The native bundle is already gone: the desired end state, not a
        // failure. Counted in its own summary field, never a blocker.
        return Ok(Assessment {
            session_id: candidate.id.clone(),
            source: candidate.source.as_str().into(),
            modified: candidate.modified.clone(),
            source_bytes: 0,
            source_sha256: String::new(),
            eligible: false,
            in_progress: false,
            already_cleaned: true,
            blockers: vec![],
            blocker_codes: vec![],
            targets,
        });
    }

    // There is no retention window: the only keep-state is a session that is
    // still in progress. A live handle on the session's own storage is that
    // signal, so it is checked before every other gate.
    match session_activity(&liveness_targets(candidate.source, &targets)) {
        Activity::Active => {
            return Ok(Assessment {
                session_id: candidate.id.clone(),
                source: candidate.source.as_str().into(),
                modified: candidate.modified.clone(),
                source_bytes: measured_bytes(candidate),
                source_sha256: String::new(),
                eligible: false,
                in_progress: true,
                already_cleaned: false,
                blockers: vec![],
                blocker_codes: vec![],
                targets,
            });
        }
        Activity::Unknown(detail) => {
            return Ok(Assessment {
                session_id: candidate.id.clone(),
                source: candidate.source.as_str().into(),
                modified: candidate.modified.clone(),
                source_bytes: measured_bytes(candidate),
                source_sha256: String::new(),
                eligible: false,
                in_progress: false,
                already_cleaned: false,
                blockers: vec![format!(
                    "in-progress could not be verified: {detail}"
                )],
                blocker_codes: vec![BLOCKER_ACTIVITY_UNKNOWN.into()],
                targets,
            });
        }
        Activity::Idle => {}
    }

    let bundle = bundle(candidate)?;
    let mut blockers = Vec::new();
    let mut blocker_codes = Vec::new();

    // The adapter owns which sources can have children and where to look.
    let children = adapter_for(candidate.source)
        .ok_or_else(|| Error::Proof(format!("no store adapter for {}", candidate.source.as_str())))?
        .child_sessions(candidate)
        .map_err(|error| Error::Conversation(error.to_string()))?;
    if !children.is_empty() {
        blockers.push(format!(
            "{} delete would also remove child sessions; attest and purge children first: {}",
            candidate.source.as_str(),
            children.join(",")
        ));
        blocker_codes.push(BLOCKER_CHILD_SESSIONS.into());
    }

    let proof_candidates = graph
        .nodes
        .values()
        .filter(|node| {
            node.get("schema").and_then(Value::as_str) == Some(SCHEMA)
                && node.get("session_id").and_then(Value::as_str) == Some(candidate.id.as_str())
                && node.get("source").and_then(Value::as_str) == Some(candidate.source.as_str())
                && node.get("extraction_complete").and_then(Value::as_bool) == Some(true)
                && node.get("session_closed").and_then(Value::as_bool) == Some(true)
        })
        .collect::<Vec<_>>();

    let already_compressed = !proof_candidates.is_empty();
    if already_compressed {
        let proof = proof_candidates.into_iter().find(|node| {
            node.get("source_sha256").and_then(Value::as_str) == Some(bundle.sha256.as_str())
        });
        match proof {
            None => {
                blockers.push(
                    "no exact, complete extraction attestation for current source bytes".into(),
                );
                blocker_codes.push(BLOCKER_ATTESTATION_MISSING.into());
            }
            Some(proof) => {
                let conversation_id = format!(
                    "conversation:{}:{}",
                    candidate.source.as_str(),
                    candidate.id
                );
                let knowledge = proof
                    .get("knowledge_node_ids")
                    .and_then(Value::as_array)
                    .map(|ids| {
                        ids.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if knowledge.is_empty() {
                    blockers.push("attestation has no knowledge nodes".into());
                    blocker_codes.push(BLOCKER_KNOWLEDGE_MISSING.into());
                }
                for id in &knowledge {
                    if !graph.nodes.contains_key(id) {
                        blockers.push(format!("knowledge node disappeared: {id}"));
                        blocker_codes.push(BLOCKER_KNOWLEDGE_MISSING.into());
                        continue;
                    }
                    let linked = graph.edges.iter().any(|edge| {
                        !edge.retracted
                            && edge.from == *id
                            && edge.to == conversation_id
                            && matches!(
                                edge.edge.to_string().as_str(),
                                "DERIVED_FROM" | "DISCUSSED_IN"
                            )
                    });
                    if !linked {
                        blockers.push(format!("knowledge provenance edge disappeared: {id}"));
                        blocker_codes.push(BLOCKER_KNOWLEDGE_MISSING.into());
                    }
                }
            }
        }
    } else {
        blockers.push("session needs compression before purge eligibility".into());
        blocker_codes.push(BLOCKER_NEEDS_COMPRESSION.into());
    }

    Ok(Assessment {
        session_id: candidate.id.clone(),
        source: candidate.source.as_str().into(),
        modified: candidate.modified.clone(),
        source_bytes: bundle.bytes,
        source_sha256: bundle.sha256,
        eligible: blockers.is_empty(),
        in_progress: false,
        already_cleaned: false,
        blockers,
        blocker_codes: blocker_codes
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        targets: bundle.targets,
    })
}

