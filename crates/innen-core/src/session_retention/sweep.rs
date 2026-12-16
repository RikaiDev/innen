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
    /// Wall time per phase. A sweep's cost is dominated by one phase at a
    /// time and guessing which one wastes a whole run: the receipt states it.
    pub phase_ms: std::collections::BTreeMap<String, u64>,
    pub items: Vec<SweepItem>,
}

/// The wall-time a slice may spend per session in its budget.
///
/// The acceptance is 40 sessions in 600 s (measured: 101 s), so 15 s per
/// session is the slice's contract. The budget is a session COUNT; this is
/// what turns it into a bounded background job: a session that runs long
/// stops the slice from scheduling more work instead of stretching it.
const SWEEP_SECONDS_PER_SESSION: u64 = 15;

/// One shared-store session queued for the store's batched delete.
#[derive(Debug, Clone)]
struct SharedPurge {
    id: String,
    source: String,
    bytes: u64,
}

/// The stores whose sessions are rows in one file, and can therefore be
/// deleted per store in one transaction.
///
/// mcode is NOT one of them: its session also owns a transcript directory, so
/// its delete removes files as well as rows and stays on the per-session path.
fn batched_shared_store(candidate: &Candidate) -> Option<PathBuf> {
    match candidate.source {
        Source::Opencode | Source::Kilo => super::activity::shared_store_db(candidate),
        _ => None,
    }
}

/// Split one slice budget between the two queues.
///
/// `--budget N` is the slice's TOTAL work, not each queue's: the two queues
/// used to take a budget each, so `--budget 40` processed 80 sessions (the
/// receipt's own item list showed 40 aggregate-purged plus 40 regular). The
/// dispatch queue is the cheap one (an unlink or one batched SQL delete), the
/// regular queue the expensive one (a compaction), so the first half of the
/// budget goes to dispatch and the rest to the regular work. Whatever one
/// queue cannot use goes to the other.
pub(super) fn split_budget(
    budget: Option<usize>,
    dispatch_len: usize,
    regular_len: usize,
) -> (usize, usize) {
    let Some(limit) = budget else {
        return (dispatch_len, regular_len);
    };
    if dispatch_len + regular_len <= limit {
        return (dispatch_len, regular_len);
    }
    let mut dispatch_take = (limit / 2).min(dispatch_len);
    let mut regular_take = limit.saturating_sub(dispatch_take).min(regular_len);
    let spare = limit - dispatch_take - regular_take;
    if spare > 0 {
        let extra = spare.min(dispatch_len - dispatch_take);
        dispatch_take += extra;
        regular_take += spare - extra;
    }
    (dispatch_take, regular_take)
}

/// Lap timer for the receipt's phase breakdown.
#[derive(Default)]
struct PhaseClock {
    last: Option<std::time::Instant>,
    marks: std::collections::BTreeMap<String, u64>,
}

impl PhaseClock {
    fn lap(&mut self, name: &str) {
        let now = std::time::Instant::now();
        let elapsed = self
            .last
            .map(|previous| now.duration_since(previous).as_millis() as u64)
            .unwrap_or(0);
        *self.marks.entry(name.to_string()).or_default() += elapsed;
        self.last = Some(now);
        // A background sweep that prints nothing for fifteen minutes is
        // indistinguishable from a hang. One line per phase makes the run
        // observable while it happens, and the receipt still carries the map.
        eprintln!("{{\"phase\":\"{name}\",\"ms\":{elapsed}}}");
    }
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
    // A unique temporary file: two sweeps running at once wrote the same
    // `.partial` path, and one could rename it while the other still held it
    // open — the checkpoint then described a half-written slice.
    let tmp = dir.join(format!(
        "sweep-progress.json.partial.{}",
        std::process::id()
    ));
    let body =
        json!({"schema": "innen.sweep-progress.v1", "done": done.iter().collect::<Vec<_>>()});
    let bytes = serde_json::to_vec(&body).map_err(|e| Error::Journal(e.to_string()))?;
    {
        let mut file = std::fs::File::create(&tmp).map_err(|e| Error::Journal(e.to_string()))?;
        std::io::Write::write_all(&mut file, &bytes).map_err(|e| Error::Journal(e.to_string()))?;
        file.sync_all().map_err(|e| Error::Journal(e.to_string()))?;
    }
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
    let started = std::time::Instant::now();
    let mut clock = PhaseClock::default();
    let background_demoted = idle::demote_self();
    clock.lap("demote");
    let store = Arc::new(
        find_all_candidates(source, source_root)
            .map_err(|error| Error::Conversation(error.to_string()))?,
    );
    clock.lap("enumerate");
    // One bulk read per shared store: the per-session shape was 5,000 × 3
    // statements against a cold multi-gigabyte page cache (state U, minutes).
    let facts = SharedFacts::build(&store);
    clock.lap("store-facts");
    // The journal loads ONCE: the quarantine scan, the read and the graph
    // share a single pass over the file. Reading it twice (once to validate,
    // once to parse) cost 7m19s per sweep on the owner's 1.3 GB journal
    // (measured 2026-12-16). `append` is &self and O_APPEND-atomic, so the
    // shared handle is also the parallel-safe single writer for the scoped
    // threads below.
    let (journal, events) =
        Journal::open_with_events(root).map_err(|error| Error::Journal(error.to_string()))?;
    let journal = Arc::new(journal);
    clock.lap("journal");
    // The events are indexed by session once, here: the sweep used to scope
    // a session's graph by scanning all 1.33 GB of journal text for the
    // session id, twice per session (42-111 s each, measured 2026-12-16).
    let session_ids: Vec<String> = store.iter().map(|candidate| candidate.id.clone()).collect();
    let session_index = Arc::new(SessionEventIndex::build(&events, &session_ids));
    clock.lap("index");
    let graph = crate::graph::materialize_stream(events.iter(), None, false);
    let assessments = inventory_with_graph(&graph, &store, &facts)?;
    clock.lap("assess");
    drop(graph);
    // 80/20 value triage (owner contract 2026-12-14): dispatch/worker runs
    // carry ~no re-entry value — in execute mode they purge in bulk under one
    // aggregate journal record (no individual compaction); in dry runs they
    // are reported. The triage runs over EVERY session, including the ones
    // that are already eligible: dispatch noise is deleted under the one
    // aggregate record, so an eligible dispatch run must not take the
    // per-session path.
    let candidate_index: BTreeMap<(String, String), &Candidate> = store
        .iter()
        .map(|c| ((c.id.clone(), c.source.as_str().to_string()), c))
        .collect();
    let mut dispatch_list: Vec<(&Candidate, u64)> = Vec::new();
    for assessment in &assessments {
        if assessment.in_progress || assessment.already_cleaned {
            continue;
        }
        if let Some(candidate) =
            candidate_index.get(&(assessment.session_id.clone(), assessment.source.clone()))
        {
            let db = super::activity::shared_store_db(candidate);
            if value::is_bulk_dispatch_noise(candidate, db.as_deref(), Some(&facts)) {
                dispatch_list.push((candidate, assessment.source_bytes));
            }
        }
    }
    let dispatch_ids: BTreeSet<(String, String)> = dispatch_list
        .iter()
        .map(|(c, _)| (c.id.clone(), c.source.as_str().to_string()))
        .collect();
    clock.lap("triage");
    let is_dispatch =
        |item: &Assessment| dispatch_ids.contains(&(item.session_id.clone(), item.source.clone()));
    // The receipt's categories are disjoint: a session is in exactly one of
    // them, so the counts add up to the total.
    let mut in_progress_count = 0usize;
    let mut already_cleaned_count = 0usize;
    let mut dispatch_count = 0usize;
    let mut eligible_count = 0usize;
    let mut compactable_count = 0usize;
    for item in &assessments {
        if item.in_progress {
            in_progress_count += 1;
            continue;
        }
        if item.already_cleaned {
            already_cleaned_count += 1;
            continue;
        }
        if is_dispatch(item) {
            dispatch_count += 1;
            continue;
        }
        if item.eligible {
            eligible_count += 1;
            continue;
        }
        if only_missing_extraction(item) {
            compactable_count += 1;
        }
    }
    let eligible = eligible_count;
    let compactable = compactable_count;
    let dispatch_noise = dispatch_count;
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
            - in_progress_count
            - already_cleaned_count
            - compactable
            - dispatch_noise
            - eligible,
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
        phase_ms: std::collections::BTreeMap::new(),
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
    let mut work: Vec<Assessment> = assessments
        .into_iter()
        .filter(|item| !is_dispatch(item) && (item.eligible || only_missing_extraction(item)))
        .collect();
    work.sort_by_key(|item| std::cmp::Reverse(depth(&item.session_id)));
    // Time slicing: skip sessions finished by earlier invocations, then take
    // at most this slice's budget (deepest-first order preserved).
    let mut done = load_progress(root);
    work.retain(|item| !done.contains(&item.session_id));
    let remaining_before = work.len();
    // ONE budget for the whole slice. The dispatch purges and the regular
    // compaction work used to take a budget each, so `--budget 40` processed
    // 80 sessions — the receipt's own item list showed it (40 aggregate-purged
    // plus 40 regular). Half the slice goes to the cheap dispatch deletes and
    // half to the compaction work, so both queues keep making progress.
    let (dispatch_take, regular_take) = split_budget(budget, dispatch_list.len(), work.len());
    let dispatch_now: Vec<(&Candidate, u64)> =
        dispatch_list.iter().take(dispatch_take).copied().collect();
    let dispatch_later = dispatch_list.len().saturating_sub(dispatch_now.len());
    work.truncate(regular_take);
    // The slice's regular work: how many sessions this invocation may touch.
    // The deadline can stop it earlier, and the difference is what the next
    // slice still owes.
    let regular_total = work.len();
    receipt.remaining = remaining_before.saturating_sub(work.len()) + dispatch_later;
    receipt.sliced = receipt.remaining > 0;
    // The wall-time bound: the budget is a session count, but the contract is
    // a bounded background job (40 sessions in <= 600 s, measured). A session
    // that runs long must not push the slice past that, so the deadline stops
    // scheduling NEW work; the rest stays in `remaining` for the next slice.
    let deadline = budget.filter(|limit| *limit > 0).map(|limit| {
        started + std::time::Duration::from_secs(limit as u64 * SWEEP_SECONDS_PER_SESSION)
    });
    // Depth groups run sequentially (a parent's purge may cascade into its
    // children, so every child finishes first); the sessions inside one group
    // are independent and run in parallel on scoped threads.
    let max_depth = work
        .iter()
        .map(|item| depth(&item.session_id))
        .max()
        .unwrap_or(0);
    let work: Vec<(Assessment, usize)> = work
        .into_iter()
        .map(|item| {
            let d = depth(&item.session_id);
            (item, d)
        })
        .collect();
    let work = Arc::new(work);
    let events = Arc::new(events);
    let candidate_index = Arc::new(candidate_index);

    // The receipt's counters are derived from the item list at the end: one
    // source of truth, so a counter cannot disagree with the items it
    // describes. (The counters used to be atomics read once per depth group
    // and added up: a second group added the running total again, and the
    // native-bytes counter was never incremented at all.)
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
                let events = events.clone();
                let session_index = session_index.clone();
                let candidate_index = candidate_index.clone();
                let store = store.clone();
                let group = group.clone();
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
                        // The slice's wall-time bound: stop scheduling new
                        // sessions once the deadline is reached. The rest
                        // stays in `remaining` for the next invocation.
                        if let Some(deadline) = deadline {
                            if std::time::Instant::now() >= deadline {
                                break;
                            }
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
                                let started = std::time::Instant::now();
                                let (record, fresh) = compact_and_attest(
                                    &journal,
                                    root,
                                    candidate,
                                    &session_index,
                                    events.as_slice(),
                                )?;
                                let compact_ms = started.elapsed().as_millis() as u64;
                                appended = fresh;
                                new_compact_bytes = Some(record.bytes);
                                native_bytes = record.source_bytes;
                                // Per-session timing: the sweep's wall time is
                                // the sum of these, and a background job that
                                // cannot say where its minutes go cannot be
                                // made cheap.
                                eprintln!(
                                    "{{\"session\":\"{}\",\"source\":\"{}\",\"step\":\"compact\",\"ms\":{compact_ms},\"bundle_before_ms\":{},\"dialogue_ms\":{},\"bundle_after_ms\":{},\"coverage_gate_ms\":{},\"compress_ms\":{},\"graph_ms\":{}}}",
                                    assessment.session_id,
                                    assessment.source,
                                    record.timings.bundle_before_ms,
                                    record.timings.dialogue_ms,
                                    record.timings.bundle_after_ms,
                                    record.timings.coverage_gate_ms,
                                    record.timings.compress_ms,
                                    record.timings.graph_ms
                                );
                            }
                            // The purge assessment sees the indexed journal plus
                            // this session's own fresh compaction events — no
                            // journal re-read, no rescan, no per-session copy.
                            let started = std::time::Instant::now();
                            match purge_candidate(
                                &journal,
                                candidate,
                                &store,
                                source_root,
                                true,
                                &JournalScope {
                                    index: &session_index,
                                    events: events.as_slice(),
                                    appended: appended.as_slice(),
                                },
                            ) {
                                Ok(_) => {}
                                Err(error) => {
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
                            eprintln!(
                                "{{\"session\":\"{}\",\"source\":\"{}\",\"step\":\"purge\",\"ms\":{}}}",
                                assessment.session_id,
                                assessment.source,
                                started.elapsed().as_millis()
                            );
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
                            Err(error) => {
                                // The session failed before the purge step
                                // could count it (a refused compaction is the
                                // usual shape): the receipt's counter must
                                // agree with the items it carries.
                                SweepItem {
                                    session_id: assessment.session_id.clone(),
                                    source: assessment.source.clone(),
                                    status: "failed".into(),
                                    source_bytes: assessment.source_bytes,
                                    compact_bytes: None,
                                    detail: Some(error.to_string()),
                                }
                            }
                        };
                        items.lock().unwrap().push(item);
                    }
                });
            }
        });

        receipt.hard_linked += hard_linked.load(Ordering::Relaxed);
        receipt.hard_linked_bytes += hard_linked_bytes.load(Ordering::Relaxed);
        receipt.items.extend(items.lock().unwrap().drain(..));
    }
    // Every processed session produced exactly one item, so the item list
    // says how much of the slice's regular work actually ran. The rest was
    // left to the next slice by the deadline.
    let processed_regular = receipt.items.len();
    clock.lap("execute");

    // Dispatch noise purges in bulk under one aggregate journal record: the
    // 80/20 contract removes it outright — individual compaction would
    // re-enter conversations with no re-entry value — and accountability
    // lives in the single record (ids, bytes, provenance), not per session.
    let mut processed_aggregate = 0usize;
    let dispatch_total = dispatch_now.len();
    if execute && !dispatch_now.is_empty() {
        let purged_sources = Arc::new(Mutex::new(BTreeMap::<String, (usize, u64)>::new()));
        let purged_ids = Arc::new(Mutex::new(Vec::new()));
        let aggregate_failed = Arc::new(AtomicUsize::new(0));
        let aggregate_items = Arc::new(Mutex::new(Vec::new()));
        // Shared-store sessions are deleted per STORE, not per session: one
        // `BEGIN IMMEDIATE … COMMIT` per store means one connection and one
        // fsync for the whole slice. The per-session shape meant 40
        // connections and 40 fsyncs for a 40-session slice (measured
        // 2026-12-17).
        let shared_plans = Arc::new(Mutex::new(BTreeMap::<PathBuf, Vec<SharedPurge>>::new()));
        const WORKERS: usize = 4;
        let next = Arc::new(AtomicUsize::new(0));
        let dispatch_list = Arc::new(dispatch_now);
        std::thread::scope(|scope| {
            for _ in 0..WORKERS {
                let dispatch_list = dispatch_list.clone();
                let purged_sources = purged_sources.clone();
                let purged_ids = purged_ids.clone();
                let aggregate_failed = aggregate_failed.clone();
                let aggregate_items = aggregate_items.clone();
                let shared_plans = shared_plans.clone();
                let next = next.clone();
                scope.spawn(move || loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= dispatch_list.len() {
                        break;
                    }
                    // The same wall-time bound as the regular work, and the
                    // same host courtesy: the aggregate deletes are a burst of
                    // unlinks and SQL commits, which is exactly what the
                    // background class and the pressure yield are for.
                    if let Some(deadline) = deadline {
                        if std::time::Instant::now() >= deadline {
                            break;
                        }
                    }
                    idle::yield_to_pressure();
                    idle::cooperative_yield(background_demoted);
                    let (candidate, bytes) = dispatch_list[index];
                    let targets = archive::candidate_targets(candidate);
                    // A live handle beats the triage: anything that became active
                    // between assessment and purge is kept, never purged. The
                    // check re-reads the store's own last-write stamp, so a
                    // session written since the triage reads as active here.
                    if !matches!(assess_activity(candidate, &targets, None), Activity::Idle) {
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
                    // A session with children is a parent: deleting it takes
                    // its children with it (the policy's blocker). The bulk
                    // facts said it had none, so the store is asked again
                    // right before the delete — the answer can change.
                    match super::adapter_for(candidate.source) {
                        Some(adapter) => match adapter.child_sessions(candidate) {
                            Ok(children) if !children.is_empty() => {
                                aggregate_items.lock().unwrap().push(SweepItem {
                                    session_id: candidate.id.clone(),
                                    source: candidate.source.as_str().into(),
                                    status: "dispatch-noise-kept".into(),
                                    source_bytes: bytes,
                                    compact_bytes: None,
                                    detail: Some(format!(
                                        "has child sessions ({}); kept",
                                        children.join(",")
                                    )),
                                });
                                continue;
                            }
                            Ok(_) => {}
                            // The store could not answer: an unverifiable
                            // session is never swept.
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
                                continue;
                            }
                        },
                        None => {
                            aggregate_failed.fetch_add(1, Ordering::Relaxed);
                            aggregate_items.lock().unwrap().push(SweepItem {
                                session_id: candidate.id.clone(),
                                source: candidate.source.as_str().into(),
                                status: "failed".into(),
                                source_bytes: bytes,
                                compact_bytes: None,
                                detail: Some("no store adapter for the source".into()),
                            });
                            continue;
                        }
                    }
                    // The assessment must carry the SAME bundle basis the
                    // delete adapter compares against: `bundle` is the
                    // source adapter's own digest — a shared store's session
                    // rows, not the whole multi-gigabyte database file.
                    // Hashing the file here made every shared-store dispatch
                    // purge fail with "source changed after eligibility
                    // check" (the two digests can never match) and cost
                    // 2.3 GB of reads per session.
                    let session_bundle = match archive::bundle(candidate) {
                        Ok(session_bundle) => session_bundle,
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
                            continue;
                        }
                    };
                    // The stores that keep every session as rows in one file
                    // are deleted per store, in one transaction. Their
                    // sessions own no files, so the rows ARE the session.
                    if let Some(store) = batched_shared_store(candidate) {
                        shared_plans
                            .lock()
                            .unwrap()
                            .entry(store)
                            .or_default()
                            .push(SharedPurge {
                                id: candidate.id.clone(),
                                source: candidate.source.as_str().to_string(),
                                bytes: session_bundle.bytes,
                            });
                        continue;
                    }
                    let assessment = Assessment {
                        session_id: candidate.id.clone(),
                        source: candidate.source.as_str().into(),
                        modified: candidate.modified.clone(),
                        source_bytes: session_bundle.bytes,
                        source_sha256: session_bundle.sha256,
                        eligible: true,
                        in_progress: false,
                        already_cleaned: false,
                        blockers: vec![],
                        blocker_codes: vec![],
                        targets: session_bundle.targets,
                    };
                    match delete_candidate(candidate, &assessment, source_root) {
                        Ok(_) => {
                            let mut sources = purged_sources.lock().unwrap();
                            let entry = sources
                                .entry(candidate.source.as_str().to_string())
                                .or_insert((0, 0));
                            entry.0 += 1;
                            entry.1 += session_bundle.bytes;
                            purged_ids.lock().unwrap().push(candidate.id.clone());
                            aggregate_items.lock().unwrap().push(SweepItem {
                                session_id: candidate.id.clone(),
                                source: candidate.source.as_str().into(),
                                status: "aggregate-purged".into(),
                                source_bytes: session_bundle.bytes,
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
        // One transaction per store: the shared stores' sessions are deleted
        // together, so the slice pays one connection and one fsync per store
        // instead of one per session.
        let plans_by_store: Vec<(PathBuf, Vec<SharedPurge>)> = {
            let mut guard = shared_plans.lock().unwrap();
            std::mem::take(&mut *guard).into_iter().collect()
        };
        for (store, plans) in plans_by_store {
            let ids: Vec<String> = plans.iter().map(|plan| plan.id.clone()).collect();
            let source = plans
                .first()
                .map(|plan| plan.source.clone())
                .unwrap_or_default();
            let owner_tables = match Source::parse(&source) {
                Ok(source) => match super::delete_adapter::sqlite::owner_tables(source, &store) {
                    Ok(tables) => tables,
                    // The store's own generation list could not be read: the
                    // batch is refused rather than run without the owner
                    // table, which would leave the session rows behind.
                    Err(error) => {
                        aggregate_failed.fetch_add(plans.len(), Ordering::Relaxed);
                        let mut items = aggregate_items.lock().unwrap();
                        for plan in plans {
                            items.push(SweepItem {
                                session_id: plan.id.clone(),
                                source: plan.source.clone(),
                                status: "failed".into(),
                                source_bytes: plan.bytes,
                                compact_bytes: None,
                                detail: Some(error.to_string()),
                            });
                        }
                        continue;
                    }
                },
                Err(error) => {
                    aggregate_failed.fetch_add(plans.len(), Ordering::Relaxed);
                    let mut items = aggregate_items.lock().unwrap();
                    for plan in plans {
                        items.push(SweepItem {
                            session_id: plan.id.clone(),
                            source: plan.source.clone(),
                            status: "failed".into(),
                            source_bytes: plan.bytes,
                            compact_bytes: None,
                            detail: Some(error.to_string()),
                        });
                    }
                    continue;
                }
            };
            match super::delete_adapter::sqlite::delete_shared_db_sessions(
                &store,
                &owner_tables,
                &ids,
            ) {
                Ok(()) => {
                    let mut sources = purged_sources.lock().unwrap();
                    let mut purged = purged_ids.lock().unwrap();
                    let mut items = aggregate_items.lock().unwrap();
                    for plan in plans {
                        let source = plan.source.clone();
                        let entry = sources.entry(source.clone()).or_insert((0, 0));
                        entry.0 += 1;
                        entry.1 += plan.bytes;
                        purged.push(plan.id.clone());
                        items.push(SweepItem {
                            session_id: plan.id.clone(),
                            source,
                            status: "aggregate-purged".into(),
                            source_bytes: plan.bytes,
                            compact_bytes: None,
                            detail: Some(
                                "80/20 triage: bulk-purged under the aggregate record".into(),
                            ),
                        });
                    }
                }
                Err(error) => {
                    // The batch failed as a unit: no session in it is
                    // claimed as purged, and the next slice retries them.
                    aggregate_failed.fetch_add(plans.len(), Ordering::Relaxed);
                    let mut items = aggregate_items.lock().unwrap();
                    for plan in plans {
                        items.push(SweepItem {
                            session_id: plan.id.clone(),
                            source: plan.source.clone(),
                            status: "failed".into(),
                            source_bytes: plan.bytes,
                            compact_bytes: None,
                            detail: Some(error.to_string()),
                        });
                    }
                }
            }
        }
        let aggregate_items = aggregate_items
            .lock()
            .unwrap()
            .drain(..)
            .collect::<Vec<_>>();
        // Every processed candidate produced exactly one item, so the item
        // list says how much of the slice's dispatch queue actually ran.
        processed_aggregate = aggregate_items.len();
        receipt.items.extend(aggregate_items);

        // The sweep's own handle appends the aggregate record: opening a
        // second one would re-read and re-parse the whole journal for its
        // quarantine scan.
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
    // The counters are the item list's own counts: one source of truth, so a
    // receipt can never claim something its items do not show.
    receipt.compacted = receipt
        .items
        .iter()
        .filter(|item| item.compact_bytes.is_some())
        .count();
    receipt.removed = receipt
        .items
        .iter()
        .filter(|item| item.status == "removed")
        .count();
    receipt.failed = receipt
        .items
        .iter()
        .filter(|item| item.status == "failed")
        .count();
    receipt.native_bytes_removed = receipt
        .items
        .iter()
        .filter(|item| item.status == "removed" || item.status == "aggregate-purged")
        .map(|item| item.source_bytes)
        .sum();
    receipt.compact_bytes_written = receipt
        .items
        .iter()
        .filter_map(|item| item.compact_bytes)
        .sum();
    // What is still owed after this slice: the work the budget deferred, the
    // work the deadline skipped, and the work that failed or was kept. A
    // receipt that says "remaining 0" while five sessions failed was wrong:
    // the next invocation retries them.
    let outstanding = receipt
        .items
        .iter()
        .filter(|item| item.status == "failed" || item.status == "dispatch-noise-kept")
        .count();
    let skipped_regular = regular_total.saturating_sub(processed_regular);
    let skipped_aggregate = dispatch_total.saturating_sub(processed_aggregate);
    receipt.remaining += skipped_regular + skipped_aggregate + outstanding;
    receipt.sliced = receipt.remaining > 0;
    // Checkpoint this slice: the next invocation resumes where this one
    // stopped, keeping every run short enough to stay below thermal and I/O
    // limits under concurrent work. The checkpoint is written AFTER the
    // aggregate purge, so a bulk-purged session is not re-triaged by the
    // next slice.
    if execute {
        for item in &receipt.items {
            if item.status == "removed" || item.status == "aggregate-purged" {
                done.insert(item.session_id.clone());
            }
        }
        save_progress(root, &done)?;
    }
    clock.lap("aggregate");

    // The dreaming promote step: after the sweep, re-curate the injected
    // layer from the active checkpoints (owner contract 2026-12-05, #1).
    // Best effort — a failed curation never fails the sweep.
    if let Err(error) = crate::session_retention::injected::write_injected_context(root) {
        eprintln!("warning: injected-context curation failed: {error}");
    }
    clock.lap("injected");
    receipt.phase_ms = clock.marks;
    Ok(receipt)
}
