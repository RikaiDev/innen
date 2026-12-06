use super::*;
use crate::session_retention::types::BLOCKER_NEEDS_COMPRESSION;

#[derive(Debug, Clone, Serialize)]
pub struct SweepItem {
    pub session_id: String,
    pub source: String,
    pub status: String,
    pub source_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_bytes: Option<u64>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SweepReceipt {
    pub schema: &'static str,
    pub total: usize,
    pub eligible: usize,
    /// Sessions still in progress: kept by design, never swept.
    pub in_progress: usize,
    /// Sessions whose native bundle is already gone.
    pub already_cleaned: usize,
    /// Closed sessions whose only blocker is a missing extraction; sweep compacts them first.
    pub compactable: usize,
    pub blocked: usize,
    pub compacted: usize,
    pub removed: usize,
    pub failed: usize,
    pub native_bytes_removed: u64,
    pub compact_bytes_written: u64,
    /// Swept sessions whose native files have other hard links: their bytes
    /// stay on disk until the other links are removed too.
    pub hard_linked: usize,
    pub hard_linked_bytes: u64,
    pub executed: bool,
    pub items: Vec<SweepItem>,
}

fn only_missing_extraction(assessment: &Assessment) -> bool {
    let blockers: BTreeSet<_> = assessment.blocker_codes.iter().cloned().collect();
    blockers
        == [BLOCKER_ATTESTATION_MISSING.to_string()]
            .into_iter()
            .collect()
        || blockers
            == [BLOCKER_NEEDS_COMPRESSION.to_string()]
                .into_iter()
                .collect()
}

pub fn sweep(
    root: &Path,
    source: Option<Source>,
    source_root: Option<&Path>,
    execute: bool,
) -> Result<SweepReceipt, Error> {
    // One enumeration for the whole sweep: it reads the tail of every session.
    // The sweep runs for hours and owns only spare capacity (owner ruling
    // 2026-12-05): demote before touching anything, then keep yielding to the
    // host between sessions so a running program is never stalled.
    idle::demote_self();
    let store = find_all_candidates(source, source_root)
        .map_err(|error| Error::Conversation(error.to_string()))?;
    let assessments = inventory_of(root, &store)?;
    let eligible = assessments.iter().filter(|item| item.eligible).count();
    let compactable = assessments
        .iter()
        .filter(|item| only_missing_extraction(item))
        .count();
    let mut receipt = SweepReceipt {
        schema: "innen.session-retention-sweep.v3",
        total: assessments.len(),
        eligible,
        in_progress: assessments.iter().filter(|item| item.in_progress).count(),
        already_cleaned: assessments
            .iter()
            .filter(|item| item.already_cleaned)
            .count(),
        compactable,
        blocked: assessments.len()
            - eligible
            - assessments.iter().filter(|item| item.in_progress).count()
            - assessments
                .iter()
                .filter(|item| item.already_cleaned)
                .count()
            - compactable,
        compacted: 0,
        removed: 0,
        failed: 0,
        native_bytes_removed: 0,
        compact_bytes_written: 0,
        hard_linked: 0,
        hard_linked_bytes: 0,
        executed: execute,
        items: Vec::new(),
    };
    // Children first: deleting a Codex parent also deletes its subagent sessions,
    // so each child must be compacted and purged before its parent is reached.
    let parents: BTreeMap<&str, &str> = store
        .iter()
        .filter_map(|candidate| Some((candidate.id.as_str(), candidate.parent_id.as_deref()?)))
        .collect();
    let depth = |id: &str| {
        let mut depth = 0usize;
        let mut current = id;
        while let Some(parent) = parents.get(current) {
            depth += 1;
            if depth > 64 {
                break; // malformed cycle; order is best effort, purge still guards
            }
            current = parent;
        }
        depth
    };
    // The journal events (with their serialized forms) load ONCE per sweep:
    // per-candidate session graphs filter from this in memory instead of
    // re-streaming the 104 MB journal per candidate (the O(N×size) storm).
    let mut events_with_text =
        crate::session_retention::support::load_journal_events_with_text(root)?;
    let journal_path = root.join(".innen").join("journal.jsonl");
    let mut journal_offset = fs::metadata(&journal_path).map(|m| m.len()).unwrap_or(0);

    let mut work: Vec<Assessment> = assessments
        .into_iter()
        .filter(|item| item.eligible || only_missing_extraction(item))
        .collect();
    work.sort_by_key(|item| std::cmp::Reverse(depth(&item.session_id)));
    for assessment in work {
        idle::yield_to_pressure();
        let needs_compact = !assessment.eligible;
        // Measured before anything is deleted; reported in dry runs too.
        let (other_links, linked_bytes) = hard_links(&assessment.targets);
        let link_note = (other_links > 0).then(|| {
            format!(
                "{other_links} other hard link(s) keep {linked_bytes} bytes on disk; removing this path frees no space"
            )
        });
        if other_links > 0 {
            receipt.hard_linked += 1;
            receipt.hard_linked_bytes = receipt.hard_linked_bytes.saturating_add(linked_bytes);
        }
        if !execute {
            receipt.items.push(SweepItem {
                session_id: assessment.session_id,
                source: assessment.source,
                status: if needs_compact {
                    "compactable"
                } else {
                    "eligible"
                }
                .into(),
                source_bytes: assessment.source_bytes,
                compact_bytes: None,
                detail: link_note,
            });
            continue;
        }
        let mut compact_bytes = None;
        let mut native_bytes = assessment.source_bytes;
        let outcome = (|| -> Result<(), Error> {
            let candidate = store
                .iter()
                .find(|candidate| {
                    candidate.id == assessment.session_id
                        && candidate.source.as_str() == assessment.source
                })
                .ok_or_else(|| {
                    Error::Proof(format!(
                        "session not found: {}:{}",
                        assessment.source, assessment.session_id
                    ))
                })?;
            if needs_compact {
                let record = compact_and_attest(root, candidate, &events_with_text)?;
                // The compaction just journaled its nodes: fold the journal
                // tail into the in-memory events so the purge-time assessment
                // sees the fresh attestation.
                let current_len = fs::metadata(&journal_path).map(|m| m.len()).unwrap_or(0);
                if current_len > journal_offset {
                    let tail = support::read_journal_tail(root, journal_offset)?;
                    events_with_text.extend(tail);
                    journal_offset = current_len;
                }
                compact_bytes = Some(record.bytes);
                native_bytes = record.source_bytes;
            }
            purge_candidate(
                root,
                candidate,
                &store,
                source_root,
                true,
                &events_with_text,
            )
            .map(|_| ())
        })();
        if let Some(bytes) = compact_bytes {
            receipt.compacted += 1;
            receipt.compact_bytes_written = receipt.compact_bytes_written.saturating_add(bytes);
        }
        let (status, detail) = match outcome {
            Ok(()) => {
                receipt.removed += 1;
                receipt.native_bytes_removed =
                    receipt.native_bytes_removed.saturating_add(native_bytes);
                ("removed", link_note)
            }
            Err(error) => {
                receipt.failed += 1;
                ("failed", Some(error.to_string()))
            }
        };
        receipt.items.push(SweepItem {
            session_id: assessment.session_id,
            source: assessment.source,
            status: status.into(),
            source_bytes: native_bytes,
            compact_bytes,
            detail,
        });
    }

    // The dreaming promote step: after the sweep, re-curate the injected
    // layer from the active checkpoints (owner contract 2026-12-05, #1).
    // Best effort — a failed curation never fails the sweep.
    if let Err(error) = crate::session_retention::injected::write_injected_context(root) {
        eprintln!("warning: injected-context curation failed: {error}");
    }
    Ok(receipt)
}
