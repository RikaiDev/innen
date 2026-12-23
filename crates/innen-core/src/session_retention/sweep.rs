//! The sweep: plan every session, purge what the plan says, settle up.

use super::plan::{key, Action, Key, Memory, Plan, KEEP_CLEANED, KEEP_IN_PROGRESS};
use super::*;
use std::collections::HashSet;

mod conversations;
mod dispatch;
mod receipt;
mod slice;

use conversations::ConversationRun;
use dispatch::{batched_shared_store, DispatchRun};
pub use receipt::{SweepItem, SweepReceipt};
#[cfg(test)]
pub(super) use slice::split_budget;
use slice::{load_progress, save_progress, PhaseClock, SWEEP_SECONDS_PER_SESSION};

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
    let store = find_all_candidates(source, source_root)
        .map_err(|error| Error::Conversation(error.to_string()))?;
    clock.lap("enumerate");
    // One bulk read per shared store: the per-session shape was 5,000 × 3
    // statements against a cold multi-gigabyte page cache (state U, minutes).
    let mut facts = SharedFacts::build(&store);
    clock.lap("store-facts");
    // The journal loads ONCE: the quarantine scan, the read and the graph
    // share a single pass over the file. Reading it twice (once to validate,
    // once to parse) cost 7m19s per sweep on the owner's 1.3 GB journal
    // (measured 2026-12-16). `append` is &self and O_APPEND-atomic, so the
    // shared handle is also the parallel-safe single writer for the scoped
    // threads below.
    let (journal, events) =
        Journal::open_with_events(root).map_err(|error| Error::Journal(error.to_string()))?;
    clock.lap("journal");
    // The events are indexed by session once, here: the sweep used to scope
    // a session's graph by scanning all 1.33 GB of journal text for the
    // session id, twice per session (42-111 s each, measured 2026-12-16).
    let session_ids: Vec<String> = store.iter().map(|candidate| candidate.id.clone()).collect();
    let session_index = SessionEventIndex::build(&events, &session_ids);
    clock.lap("index");
    let graph = crate::graph::materialize_stream(events.iter(), None, false);
    let memory = Memory::from_events(&events);
    facts.remember_templates(&memory.templates);
    let facts = facts;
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
    let plan = Plan::build(&candidate_index, &assessments, &facts, &memory);
    clock.lap("triage");
    let mut dispatch_list: Vec<(&Candidate, u64)> = Vec::new();
    let mut kept: BTreeMap<&'static str, usize> = BTreeMap::new();
    let (mut eligible_count, mut compactable_count) = (0usize, 0usize);
    // The receipt's categories are disjoint: a session is in exactly one of
    // them, so the counts add up to the total.
    for item in &assessments {
        match plan.action(item) {
            Action::Keep(reason) => *kept.entry(reason).or_default() += 1,
            Action::Drop => dispatch_list.extend(
                candidate_index
                    .get(&(item.session_id.clone(), item.source.clone()))
                    .map(|candidate| (*candidate, item.source_bytes)),
            ),
            Action::Store if item.eligible => eligible_count += 1,
            Action::Store => compactable_count += 1,
        }
    }
    let depth = |source: &str, id: &str| plan.depth(source, id);
    dispatch_list.sort_by_key(|(candidate, _)| {
        std::cmp::Reverse(depth(candidate.source.as_str(), &candidate.id))
    });
    let in_progress_count = kept.get(KEEP_IN_PROGRESS).copied().unwrap_or(0);
    let already_cleaned_count = kept.get(KEEP_CLEANED).copied().unwrap_or(0);
    let dispatch_count = dispatch_list.len();
    let eligible = eligible_count;
    let compactable = compactable_count;
    let dispatch_noise = dispatch_count;
    let dispatch_noise_bytes: u64 = dispatch_list.iter().map(|(_, bytes)| bytes).sum();
    let mut receipt = SweepReceipt {
        schema: "innen.session-retention-sweep.v5",
        total: assessments.len(),
        eligible,
        in_progress: in_progress_count,
        already_cleaned: already_cleaned_count,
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
        phase_ms: BTreeMap::new(),
        kept,
        unplanned_gone: Vec::new(),
        upkeep: Vec::new(),
        index: None,
        items: Vec::new(),
    };
    // Children first: a parent's delete can take its children with it, so each
    // child is stored and purged before its parent is reached.
    let mut work: Vec<Assessment> = assessments
        .into_iter()
        .filter(|item| plan.action(item) == Action::Store)
        .collect();
    work.sort_by_key(|item| std::cmp::Reverse(depth(&item.source, &item.session_id)));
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
    let (dispatch_take, regular_take) =
        slice::split_budget(budget, dispatch_list.len(), work.len());
    work.truncate(regular_take);
    let mut scheduled: HashSet<Key> = dispatch_list
        .iter()
        .take(dispatch_take)
        .map(|(candidate, _)| key(candidate.source.as_str(), &candidate.id))
        .chain(work.iter().map(|item| key(&item.source, &item.session_id)))
        .collect();
    plan.defer_parents(&mut scheduled);
    work.retain(|item| scheduled.contains(&key(&item.source, &item.session_id)));
    let dispatch_now: Vec<(&Candidate, u64)> = dispatch_list
        .iter()
        .filter(|(candidate, _)| scheduled.contains(&key(candidate.source.as_str(), &candidate.id)))
        .copied()
        .collect();
    let dispatch_later = dispatch_list.len().saturating_sub(dispatch_now.len());
    // How many sessions this invocation may touch. The deadline can stop it
    // earlier, and the difference is what the next slice still owes.
    let planned = dispatch_now.len() + work.len();
    receipt.remaining = remaining_before.saturating_sub(work.len()) + dispatch_later;
    receipt.sliced = receipt.remaining > 0;
    // The wall-time bound: the budget is a session count, but the contract is
    // a bounded background job (40 sessions in <= 600 s, measured). A session
    // that runs long must not push the slice past that, so the deadline stops
    // scheduling NEW work; the rest stays in `remaining` for the next slice.
    let deadline = budget.filter(|limit| *limit > 0).map(|limit| {
        started + std::time::Duration::from_secs(limit as u64 * SWEEP_SECONDS_PER_SESSION)
    });
    let work: Vec<(Assessment, usize)> = work
        .into_iter()
        .map(|item| {
            let d = depth(&item.source, &item.session_id);
            (item, d)
        })
        .collect();

    if execute {
        let run = DispatchRun {
            journal: &journal,
            source_root,
            deadline,
            background_demoted,
            parents: dispatch_now
                .iter()
                .filter_map(|(candidate, _)| {
                    plan.parent(candidate.source.as_str(), &candidate.id)
                        .map(str::to_owned)
                })
                .collect(),
            templates: dispatch_now
                .iter()
                .filter_map(|(candidate, _)| facts.template(candidate).map(str::to_owned))
                .collect(),
        };
        receipt.items = run.purge(&dispatch_now)?;
    } else {
        receipt.items = dispatch_now
            .iter()
            .map(|(candidate, bytes)| SweepItem::new(candidate, "dispatch-noise", *bytes))
            .collect();
    }
    clock.lap("aggregate");

    // Conversations go after the dispatches: a session that dispatched others
    // can only be purged once they are gone.
    let run = ConversationRun {
        journal: &journal,
        root,
        source_root,
        store: &store,
        candidates: &candidate_index,
        index: &session_index,
        events: &events,
        deadline,
        background_demoted,
        execute,
    };
    for (item, (links, linked_bytes)) in run.run(&work) {
        if links > 0 {
            receipt.hard_linked += 1;
            receipt.hard_linked_bytes += linked_bytes;
        }
        receipt.items.push(item);
    }
    clock.lap("execute");
    receipt.count_items();

    // What is still owed after this slice: the work the budget deferred, the
    // work the deadline skipped, and the work that failed or was kept. A
    // receipt that says "remaining 0" while five sessions failed was wrong:
    // the next invocation retries them.
    let outstanding = receipt
        .items
        .iter()
        .filter(|item| item.status == "failed" || item.status == "dispatch-noise-kept")
        .count();
    let deferred = receipt.remaining + (planned - receipt.items.len());
    receipt.remaining = deferred + outstanding;
    receipt.sliced = receipt.remaining > 0;
    // Checkpoint this slice: the next invocation resumes where this one
    // stopped, keeping every run short enough to stay below thermal and I/O
    // limits under concurrent work. The checkpoint is written AFTER the
    // aggregate purge, so a bulk-purged session is not re-triaged by the
    // next slice.
    if execute {
        for item in &receipt.items {
            if item.is_purged() {
                done.insert(item.session_id.clone());
            }
        }
        save_progress(root, &done)?;
    }
    clock.lap("checkpoint");

    // The dreaming promote step: after the sweep, re-curate the injected
    // layer from the active checkpoints (owner contract 2026-12-05, #1).
    // Best effort — a failed curation never fails the sweep.
    if let Err(error) = crate::session_retention::injected::write_injected_context(root) {
        eprintln!("warning: injected-context curation failed: {error}");
    }
    clock.lap("injected");

    let removed: HashSet<Key> = receipt
        .items
        .iter()
        .filter(|item| item.is_purged())
        .map(|item| key(&item.source, &item.session_id))
        .collect();
    if execute && !receipt.items.is_empty() {
        // The run is only correct if exactly the planned sessions are gone.
        let after: HashSet<Key> = find_all_candidates(source, source_root)
            .map_err(|error| Error::Conversation(error.to_string()))?
            .iter()
            .map(|candidate| key(candidate.source.as_str(), &candidate.id))
            .collect();
        receipt.unplanned_gone = store
            .iter()
            .map(|candidate| key(candidate.source.as_str(), &candidate.id))
            .filter(|id| !after.contains(id) && !removed.contains(id))
            .map(|(source, id)| format!("{source}:{id}"))
            .collect();
        clock.lap("verify");
    }
    if !removed.is_empty() {
        let stores: BTreeSet<PathBuf> = store
            .iter()
            .filter(|candidate| removed.contains(&key(candidate.source.as_str(), &candidate.id)))
            .filter_map(batched_shared_store)
            .collect();
        receipt.upkeep = stores.iter().map(|db| upkeep::compact_store(db)).collect();
        clock.lap("upkeep");
        // A query would otherwise miss what this run just stored. Building
        // covers the whole journal, so a sliced sweep does it once, at the end.
        receipt.index = Some(if deferred > 0 {
            "deferred to the last slice".into()
        } else {
            drop(events);
            drop(session_index);
            match crate::index::build(root) {
                Ok(()) => "rebuilt".into(),
                Err(error) => format!("failed: {error}"),
            }
        });
        clock.lap("query-index");
    }
    receipt.phase_ms = clock.marks;
    Ok(receipt)
}
