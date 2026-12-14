use super::activity::Activity;
use super::*;
use crate::session_retention::types::BLOCKER_NEEDS_COMPRESSION;
use std::collections::HashMap;

/// (session, source) -> (source_sha256, source_bytes, source_fingerprint, observed_utc).
/// Built once from the materialized journal: a per-candidate scan over all
/// 245k nodes was 5,214 × 245k comparisons of pure CPU.
pub(super) type HashIndex = HashMap<(String, String), (String, u64, Option<String>, Option<String>)>;

pub(super) fn build_hash_index(graph: &crate::graph::Materialized) -> HashIndex {
    graph
        .nodes
        .values()
        .filter_map(|node| {
            if node.get("schema").and_then(Value::as_str) != Some(SCHEMA)
                || node.get("extraction_complete").and_then(Value::as_bool) != Some(true)
                || node.get("session_closed").and_then(Value::as_bool) != Some(true)
            {
                return None;
            }
            let key = (
                node.get("session_id").and_then(Value::as_str)?.to_string(),
                node.get("source").and_then(Value::as_str)?.to_string(),
            );
            let value = (
                node.get("source_sha256").and_then(Value::as_str)?.to_string(),
                node.get("source_bytes").and_then(Value::as_u64)?,
                node.get("source_fingerprint").and_then(Value::as_str).map(str::to_string),
                node.get("observed_utc").and_then(Value::as_str).map(str::to_string),
            );
            Some((key, value))
        })
        .collect()
}


pub(super) fn assess_candidate_with_graph(
    graph: &crate::graph::Materialized,
    candidate: &Candidate,
    hash_index: &HashIndex,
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
    match assess_activity(candidate, &targets) {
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
                blockers: vec![format!("in-progress could not be verified: {detail}")],
                blocker_codes: vec![BLOCKER_ACTIVITY_UNKNOWN.into()],
                targets,
            });
        }
        Activity::Idle => {}
    }

    // Reuse the last attested hash when the native bundle is provably
    // unchanged: the inventory previously re-read and re-hashed all 5,214
    // native sessions on every sweep (the remaining I/O wall, measured
    // 2026-12-14). A fingerprint match skips the file reads entirely; a
    // size+mtime older than the attestation does the same for receipts
    // written before the fingerprint field existed.
    let targets = candidate_targets(candidate);
    let fingerprint = source_fingerprint(&targets);
    let cached = hash_index
        .get(&(candidate.id.clone(), candidate.source.as_str().to_string()))
        .and_then(|(sha, bytes, stored_fp, observed)| {
        let (sha, bytes) = (sha.as_str(), *bytes);
        let fingerprint_ok = fingerprint
            .as_deref()
            .zip(stored_fp.as_deref())
            .is_some_and(|(current, stored)| current == stored);
        // Receipts written before source_fingerprint existed: a bundle whose
        // size matches and whose newest mtime predates the attestation cannot
        // have changed after it (strict <: same-second writes stay conservative).
        let newest_secs = targets
            .iter()
            .filter_map(|path| fs::metadata(path).ok())
            .filter_map(|meta| meta.modified().ok())
            .filter_map(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs())
            .max();
        let total_bytes: u64 = targets
            .iter()
            .filter_map(|path| fs::metadata(path).ok())
            .map(|meta| meta.len())
            .sum();
        let legacy_ok = stored_fp.is_none()
            && total_bytes == bytes
            && matches!(
                (newest_secs, observed.as_deref()),
                (Some(mtime), Some(observed_at))
                    if crate::journal::format_utc(mtime).as_str() < observed_at
            );
        if !fingerprint_ok && !legacy_ok {
            return None;
        }
        Some((sha.to_string(), bytes))
    });
    let bundle = match cached {
        Some((sha256, bytes)) => Bundle {
            sha256,
            bytes,
            targets: targets.clone(),
        },
        None => bundle(candidate)?,
    };
    let mut blockers = Vec::new();
    let mut blocker_codes = Vec::new();

    // The adapter owns which sources can have children and where to look.
    let children = adapter_for(candidate.source)
        .ok_or_else(|| {
            Error::Proof(format!(
                "no store adapter for {}",
                candidate.source.as_str()
            ))
        })?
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
