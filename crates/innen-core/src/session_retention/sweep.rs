use super::*;
use crate::conversation::resume::Candidate;
use crate::journal::Journal;
use crate::session_retention::types::BLOCKER_NEEDS_COMPRESSION;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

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
    /// 80/20 value triage (owner contract 2026-12-14): dispatch/worker runs
    /// bulk-purged under one aggregate journal record. See value.rs.
    pub dispatch_noise: usize,
    pub dispatch_noise_bytes: u64,
    pub aggregate_purged: usize,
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
    /// OS background-class demotion succeeded (taskpolicy -b / renice 19).
    pub background_demoted: bool,
    /// This slice was capped and more work remains for the next invocation.
    pub sliced: bool,
    pub remaining: usize,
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

/// Sessions already finished by earlier slices. The checkpoint lives next
/// to the journal and is written atomically: a background sweep makes small
/// bounded progress instead of monopolising the machine for a whole batch.
fn load_progress(root: &Path) -> BTreeSet<String> {
    let path = root.join(".innen").join("sweep-progress.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|json| json.get("done").cloned())
        .and_then(|done| serde_json::from_value::<Vec<String>>(done).ok())
        .map(|ids| ids.into_iter().collect())
        .unwrap_or_default()
}

fn save_progress(root: &Path, done: &BTreeSet<String>) -> Result<(), Error> {
    let dir = root.join(".innen");
    let path = dir.join("sweep-progress.json");
    let tmp = dir.join("sweep-progress.json.partial");
    let body = json!({"schema": "innen.sweep-progress.v1", "done": done.iter().collect::<Vec<_>>()});
    std::fs::write(&tmp, serde_json::to_vec(&body).map_err(|e| Error::Journal(e.to_string()))?)
        .map_err(|e| Error::Journal(e.to_string()))?;
    std::fs::rename(&tmp, &path).map_err(|e| Error::Journal(e.to_string()))
}

pub fn sweep(
    root: &Path,
    source: Option<Source>,
    source_root: Option<&Path>,
    execute: bool,
    budget: Option<usize>,
) -> Result<SweepReceipt, Error> {
    // One enumeration for the whole sweep: it reads the tail of every session.
    // The sweep runs for hours and owns only spare capacity (owner ruling
    // 2026-12-05): demote before touching anything, then keep yielding to the
    // host between batches so a running program is never stalled.
    let background_demoted = idle::demote_self();
    let store = Arc::new(find_all_candidates(source, source_root)
        .map_err(|error| Error::Conversation(error.to_string()))?);
    let assessments = inventory_of(root, &store)?;
    // 80/20 value triage (owner contract 2026-12-14): dispatch/worker runs
    // carry ~no re-entry value — in execute mode they purge in bulk under one
    // aggregate journal record (no individual compaction); in dry runs they
    // are reported. Only the compaction path is triaged; eligible sessions
    // purge on their own evidence regardless.
    let candidate_index: BTreeMap<(String, String), &Candidate> = store
        .iter()
        .map(|c| ((c.id.clone(), c.source.as_str().to_string()), c))
        .collect();
    let mut dispatch_list: Vec<(&Candidate, u64)> = Vec::new();
    for assessment in &assessments {
        if assessment.in_progress || assessment.already_cleaned || assessment.eligible {
            continue;
        }
        if let Some(candidate) = candidate_index
            .get(&(assessment.session_id.clone(), assessment.source.clone()))
        {
            let db = super::activity::shared_store_db(candidate);
            if value::is_dispatch_noise(candidate, db.as_deref()) {
                dispatch_list.push((candidate, assessment.source_bytes));
            }
        }
    }
    let dispatch_ids: BTreeSet<(String, String)> = dispatch_list
        .iter()
        .map(|(c, _)| (c.id.clone(), c.source.as_str().to_string()))
        .collect();
    let is_dispatch =
        |item: &Assessment| dispatch_ids.contains(&(item.session_id.clone(), item.source.clone()));
    let eligible = assessments.iter().filter(|item| item.eligible).count();
    let compactable = assessments
        .iter()
        .filter(|item| !is_dispatch(item) && only_missing_extraction(item))
        .count();
    let dispatch_noise = assessments
        .iter()
        .filter(|item| !item.in_progress && !item.already_cleaned && !item.eligible && is_dispatch(item))
        .count();
    let dispatch_noise_bytes: u64 = dispatch_list.iter().map(|(_, bytes)| bytes).sum();
    let mut receipt = SweepReceipt {
        schema: "innen.session-retention-sweep.v4",
        total: assessments.len(),
        eligible,
        in_progress: assessments.iter().filter(|item| item.in_progress).count(),
        already_cleaned: assessments
            .iter()
            .filter(|item| item.already_cleaned)
            .count(),
        compactable,
        dispatch_noise,
        dispatch_noise_bytes,
        aggregate_purged: 0,
        blocked: assessments.len()
            - eligible
            - assessments.iter().filter(|item| item.in_progress).count()
            - assessments
                .iter()
                .filter(|item| item.already_cleaned)
                .count()
            - compactable
            - dispatch_noise,
        compacted: 0,
        removed: 0,
        failed: 0,
        native_bytes_removed: 0,
        compact_bytes_written: 0,
        hard_linked: 0,
        hard_linked_bytes: 0,
        executed: execute,
        background_demoted,
        sliced: false,
        remaining: 0,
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
    // re-streaming the 1.3 GB journal per candidate (the O(N×size) storm).
    let mut events_with_text =
        crate::session_retention::support::load_journal_events_with_text(root)?;

    // One journal handle for the entire sweep. Journal::open runs a quarantine
    // scan that reads the whole journal; opening it per compaction re-read the
    // 1.3 GB file 533 times (~700 GB of redundant reads, measured 2026-12-14).
    // `append` is &self and O_APPEND-atomic, so the shared handle is also the
    // parallel-safe single writer for the scoped threads below.
    let journal = Arc::new(
        Journal::open(root).map_err(|error| Error::Journal(error.to_string()))?);

    let mut work: Vec<Assessment> = assessments
        .into_iter()
        .filter(|item| (item.eligible || (only_missing_extraction(item) && !is_dispatch(item))))
        .collect();
    work.sort_by_key(|item| std::cmp::Reverse(depth(&item.session_id)));
    // Time slicing: skip sessions finished by earlier invocations, then take
    // at most this slice's budget (deepest-first order preserved).
    let mut done = load_progress(root);
    work.retain(|item| !done.contains(&item.session_id));
    let remaining_before = work.len();
    if let Some(limit) = budget {
        if work.len() > limit {
            work.truncate(limit);
        }
    }
    receipt.remaining = remaining_before.saturating_sub(work.len());
    receipt.sliced = receipt.remaining > 0;
    // Depth groups run sequentially (a parent's purge may cascade into its
    // children, so every child finishes first); the sessions inside one group
    // are independent and run in parallel on scoped threads.
    let max_depth = work.iter().map(|item| depth(&item.session_id)).max().unwrap_or(0);
    let work: Vec<(Assessment, usize)> = work
        .into_iter()
        .map(|item| {
            let d = depth(&item.session_id);
            (item, d)
        })
        .collect();
    let work = Arc::new(work);
    let events_with_text = Arc::new(events_with_text);
    let candidate_index = Arc::new(candidate_index);

    let compacted = Arc::new(AtomicUsize::new(0));
    let removed = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));
    let native_bytes = Arc::new(AtomicU64::new(0));
    let compact_bytes = Arc::new(AtomicU64::new(0));
    let hard_linked = Arc::new(AtomicUsize::new(0));
    let hard_linked_bytes = Arc::new(AtomicU64::new(0));
    let items = Arc::new(Mutex::new(Vec::new()));

    for depth_group in 0..=max_depth {
        let group: Vec<Assessment> = work
            .iter()
            .filter(|(_, d)| *d == depth_group)
            .map(|(item, _)| item.clone())
            .collect();
        if group.is_empty() {
            continue;
        }
        let group = Arc::new(group);
        // Bounded fan-out: four workers keep every disk queue deep enough to
        // saturate without starving the host (owner ruling 2026-12-05).
        const WORKERS: usize = 4;
        let next = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..WORKERS {
                let journal = journal.clone();
                let events_with_text = events_with_text.clone();
                let candidate_index = candidate_index.clone();
                let store = store.clone();
                let group = group.clone();
                let compacted = compacted.clone();
                let removed = removed.clone();
                let failed = failed.clone();
                let native_bytes = native_bytes.clone();
                let compact_bytes = compact_bytes.clone();
                let hard_linked = hard_linked.clone();
                let hard_linked_bytes = hard_linked_bytes.clone();
                let items = items.clone();
                let next = next.clone();
                scope.spawn(move || {
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= group.len() {
                            break;
                        }
                        let assessment = &group[index];
                        let outcome = (|| -> Result<SweepItem, Error> {
                            let candidate = candidate_index
                                .get(&(
                                    assessment.session_id.clone(),
                                    assessment.source.clone(),
                                ))
                                .ok_or_else(|| {
                                    Error::Proof(format!(
                                        "session not found: {}:{}",
                                        assessment.source, assessment.session_id
                                    ))
                                })?;
                            idle::yield_to_pressure();
                            idle::cooperative_yield(background_demoted);
                            let needs_compact = !assessment.eligible;
                            // Measured before anything is deleted; reported in dry runs too.
                            let (other_links, linked_bytes) =
                                hard_links(&assessment.targets);
                            let link_note = (other_links > 0).then(|| {
                                format!(
                                    "{other_links} other hard link(s) keep {linked_bytes} bytes on disk; removing this path frees no space"
                                )
                            });
                            if other_links > 0 {
                                hard_linked.fetch_add(1, Ordering::Relaxed);
                                hard_linked_bytes.fetch_add(linked_bytes, Ordering::Relaxed);
                            }
                            let mut new_compact_bytes = None;
                            let mut native_bytes = assessment.source_bytes;
                            let mut appended: Vec<(String, Value)> = Vec::new();
                            if !execute {
                                return Ok(SweepItem {
                                    session_id: assessment.session_id.clone(),
                                    source: assessment.source.clone(),
                                    status: if needs_compact {
                                        "compactable"
                                    } else {
                                        "eligible"
                                    }
                                    .into(),
                                    source_bytes: native_bytes,
                                    compact_bytes: None,
                                    detail: link_note,
                                });
                            }
                            if needs_compact {
                                let (record, events) = compact_and_attest(
                                    &journal,
                                    root,
                                    candidate,
                                    events_with_text.as_slice(),
                                )?;
                                appended = events;
                                new_compact_bytes = Some(record.bytes);
                                native_bytes = record.source_bytes;
                                compact_bytes.fetch_add(record.bytes, Ordering::Relaxed);
                                compacted.fetch_add(1, Ordering::Relaxed);
                            }
                            // The purge assessment sees the shared snapshot plus
                            // this session's own fresh compaction events — no
                            // journal re-read.
                            let merged: Vec<(String, Value)> = events_with_text
                                .iter()
                                .chain(appended.iter())
                                .cloned()
                                .collect();
                            match purge_candidate(
                                &journal,
                                root,
                                candidate,
                                &store,
                                source_root,
                                true,
                                &merged,
                            ) {
                                Ok(_) => {
                                    removed.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(error) => {
                                    failed.fetch_add(1, Ordering::Relaxed);
                                    return Ok(SweepItem {
                                        session_id: assessment.session_id.clone(),
                                        source: assessment.source.clone(),
                                        status: "failed".into(),
                                        source_bytes: native_bytes,
                                        compact_bytes: new_compact_bytes,
                                        detail: Some(error.to_string()),
                                    });
                                }
                            }
                            Ok(SweepItem {
                                session_id: assessment.session_id.clone(),
                                source: assessment.source.clone(),
                                status: "removed".into(),
                                source_bytes: native_bytes,
                                compact_bytes: new_compact_bytes,
                                detail: link_note,
                            })
                        })();
                        let item = match outcome {
                            Ok(item) => item,
                            Err(error) => SweepItem {
                                session_id: assessment.session_id.clone(),
                                source: assessment.source.clone(),
                                status: "failed".into(),
                                source_bytes: assessment.source_bytes,
                                compact_bytes: None,
                                detail: Some(error.to_string()),
                            },
                        };
                        items.lock().unwrap().push(item);
                    }
                });
            }
        });

        receipt.compacted += compacted.load(Ordering::Relaxed);
        receipt.removed += removed.load(Ordering::Relaxed);
        receipt.failed += failed.load(Ordering::Relaxed);
        receipt.native_bytes_removed += native_bytes.load(Ordering::Relaxed);
        receipt.compact_bytes_written += compact_bytes.load(Ordering::Relaxed);
        receipt.hard_linked += hard_linked.load(Ordering::Relaxed);
        receipt.hard_linked_bytes += hard_linked_bytes.load(Ordering::Relaxed);
        receipt
            .items
            .extend(items.lock().unwrap().drain(..));
    }

    // Checkpoint this slice: the next invocation resumes where this one
    // stopped, keeping every run short enough to stay below thermal and I/O
    // limits under concurrent work.
    if execute {
        for item in &receipt.items {
            if item.status == "removed" || item.status == "aggregate-purged" {
                done.insert(item.session_id.clone());
            }
        }
        save_progress(root, &done)?;
    }

    // Dispatch noise purges in bulk under one aggregate journal record: the
    // 80/20 contract removes it outright — individual compaction would
    // re-enter conversations with no re-entry value — and accountability
    // lives in the single record (ids, bytes, provenance), not per session.
    if execute && !dispatch_list.is_empty() {
        let purged_sources = Arc::new(Mutex::new(BTreeMap::<String, (usize, u64)>::new()));
        let purged_ids = Arc::new(Mutex::new(Vec::new()));
        let aggregate_failed = Arc::new(AtomicUsize::new(0));
        let aggregate_items = Arc::new(Mutex::new(Vec::new()));
        const WORKERS: usize = 4;
        let next = Arc::new(AtomicUsize::new(0));
        let dispatch_list = Arc::new(dispatch_list);
        std::thread::scope(|scope| {
            for _ in 0..WORKERS {
                let dispatch_list = dispatch_list.clone();
                let purged_sources = purged_sources.clone();
                let purged_ids = purged_ids.clone();
                let aggregate_failed = aggregate_failed.clone();
                let aggregate_items = aggregate_items.clone();
                let next = next.clone();
                scope.spawn(move || loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= dispatch_list.len() {
                        break;
                    }
                    let (candidate, bytes) = dispatch_list[index];
                    let targets = archive::candidate_targets(candidate);
                    // A live handle beats the triage: anything that became active
                    // between assessment and purge is kept, never purged.
                    if !matches!(assess_activity(candidate, &targets), Activity::Idle) {
                        aggregate_items.lock().unwrap().push(SweepItem {
                            session_id: candidate.id.clone(),
                            source: candidate.source.as_str().into(),
                            status: "dispatch-noise-kept".into(),
                            source_bytes: bytes,
                            compact_bytes: None,
                            detail: Some("active at purge time; kept".into()),
                        });
                        continue;
                    }
                    let (sha256, measured) =
                        archive::hash_file(&candidate.path).unwrap_or((String::new(), bytes));
                    let assessment = Assessment {
                        session_id: candidate.id.clone(),
                        source: candidate.source.as_str().into(),
                        modified: candidate.modified.clone(),
                        source_bytes: measured,
                        source_sha256: sha256,
                        eligible: true,
                        in_progress: false,
                        already_cleaned: false,
                        blockers: vec![],
                        blocker_codes: vec![],
                        targets,
                    };
                    match delete_candidate(candidate, &assessment, source_root) {
                        Ok(_) => {
                            let mut sources = purged_sources.lock().unwrap();
                            let entry = sources
                                .entry(candidate.source.as_str().to_string())
                                .or_insert((0, 0));
                            entry.0 += 1;
                            entry.1 += measured;
                            purged_ids.lock().unwrap().push(candidate.id.clone());
                            aggregate_items.lock().unwrap().push(SweepItem {
                                session_id: candidate.id.clone(),
                                source: candidate.source.as_str().into(),
                                status: "aggregate-purged".into(),
                                source_bytes: measured,
                                compact_bytes: None,
                                detail: Some(
                                    "80/20 triage: bulk-purged under the aggregate record".into(),
                                ),
                            });
                        }
                        Err(error) => {
                            aggregate_failed.fetch_add(1, Ordering::Relaxed);
                            aggregate_items.lock().unwrap().push(SweepItem {
                                session_id: candidate.id.clone(),
                                source: candidate.source.as_str().into(),
                                status: "failed".into(),
                                source_bytes: bytes,
                                compact_bytes: None,
                                detail: Some(error.to_string()),
                            });
                        }
                    }
                });
            }
        });
        receipt.failed += aggregate_failed.load(Ordering::Relaxed);
        let aggregate_items = aggregate_items.lock().unwrap().drain(..).collect::<Vec<_>>();
        receipt.aggregate_purged = aggregate_items
            .iter()
            .filter(|item| item.status == "aggregate-purged")
            .count();
        receipt.items.extend(aggregate_items);

        let journal = Journal::open(root)
            .map_err(|error| Error::Journal(error.to_string()))?;
        let append = |payload: Value| {
            journal
                .append("retention.aggregate_purge", &payload)
                .map_err(|error| Error::Journal(error.to_string()))
        };
        let observed = observed_utc_now();
        let (count, bytes) = {
            let sources = purged_sources.lock().unwrap();
            (
                purged_ids.lock().unwrap().len(),
                sources.values().map(|(_, b)| b).sum::<u64>(),
            )
        };
        let sources_snapshot: Vec<Value> = purged_sources
            .lock()
            .unwrap()
            .iter()
            .map(|(source, (count, bytes))| {
                json!({"source": source, "count": count, "bytes": bytes})
            })
            .collect();
        let ids = purged_ids.lock().unwrap().clone();
        append(json!({
            "schema": "innen.retention.aggregate-purge.v1",
            "count": count,
            "bytes": bytes,
            "sources": sources_snapshot,
            "session_ids": ids,
            "failed": aggregate_failed.load(Ordering::Relaxed),
            "observed_utc": observed,
            "provenance": "innen retention sweep 80/20",
        }))?;
    }
    receipt.aggregate_purged = receipt
        .items
        .iter()
        .filter(|item| item.status == "aggregate-purged")
        .count();

    // The dreaming promote step: after the sweep, re-curate the injected
    // layer from the active checkpoints (owner contract 2026-12-05, #1).
    // Best effort — a failed curation never fails the sweep.
    if let Err(error) = crate::session_retention::injected::write_injected_context(root) {
        eprintln!("warning: injected-context curation failed: {error}");
    }
    Ok(receipt)
}
