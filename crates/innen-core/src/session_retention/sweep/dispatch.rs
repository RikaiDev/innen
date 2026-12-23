//! Dispatch noise purges in bulk under one aggregate journal record: the 80/20
//! contract removes it outright — individual compaction would re-enter
//! conversations with no re-entry value — and accountability lives in the
//! single record (ids, bytes, provenance), not per session.

use super::super::delete_adapter::sqlite;
use super::super::plan::{key, Key};
use super::super::*;
use super::receipt::SweepItem;
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

const PURGED: &str = "80/20 triage: bulk-purged under the aggregate record";
const WORKERS: usize = 4;

/// One shared-store session queued for the store's batched delete.
struct SharedPurge<'a> {
    candidate: &'a Candidate,
    bytes: u64,
    /// Children the store listed right before the delete.
    children: Vec<String>,
}

enum Step<'a> {
    Done(SweepItem),
    Batched(PathBuf, SharedPurge<'a>),
}

/// The stores whose sessions are rows in one file, and can therefore be
/// deleted per store in one transaction.
///
/// mcode is NOT one of them: its session also owns a transcript directory, so
/// its delete removes files as well as rows and stays on the per-session path.
pub(super) fn batched_shared_store(candidate: &Candidate) -> Option<PathBuf> {
    match candidate.source {
        Source::Opencode | Source::Kilo => super::activity::shared_store_db(candidate),
        _ => None,
    }
}

pub(super) struct DispatchRun<'a> {
    pub journal: &'a Journal,
    pub source_root: Option<&'a Path>,
    pub deadline: Option<Instant>,
    pub background_demoted: bool,
    /// What the removed sessions say about the ones left, for later sweeps.
    pub parents: BTreeSet<String>,
    pub templates: BTreeSet<String>,
}

impl DispatchRun<'_> {
    /// One item per session that was reached before the deadline.
    pub(super) fn purge(&self, sessions: &[(&Candidate, u64)]) -> Result<Vec<SweepItem>, Error> {
        if sessions.is_empty() {
            return Ok(Vec::new());
        }
        let batched: HashSet<Key> = sessions
            .iter()
            .filter(|(candidate, _)| batched_shared_store(candidate).is_some())
            .map(|(candidate, _)| key(candidate.source.as_str(), &candidate.id))
            .collect();
        let next = AtomicUsize::new(0);
        let items = Mutex::new(Vec::new());
        // Shared-store sessions are deleted per STORE, not per session: one
        // `BEGIN IMMEDIATE … COMMIT` per store means one connection and one
        // fsync for the whole slice. The per-session shape meant 40
        // connections and 40 fsyncs for a 40-session slice (measured
        // 2026-12-17).
        let stores = Mutex::new(BTreeMap::<PathBuf, Vec<SharedPurge>>::new());
        std::thread::scope(|scope| {
            for _ in 0..WORKERS {
                scope.spawn(|| {
                    while let Some((candidate, bytes)) =
                        sessions.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        // The same wall-time bound as the regular work, and
                        // the same host courtesy: the deletes are a burst of
                        // unlinks and SQL commits.
                        if self.deadline.is_some_and(|at| Instant::now() >= at) {
                            break;
                        }
                        idle::yield_to_pressure();
                        idle::cooperative_yield(self.background_demoted);
                        match self.step(candidate, *bytes, &batched) {
                            Step::Done(item) => items.lock().unwrap().push(item),
                            Step::Batched(store, purge) => {
                                stores.lock().unwrap().entry(store).or_default().push(purge)
                            }
                        }
                    }
                });
            }
        });
        let mut items = items.into_inner().unwrap();
        for (store, purges) in stores.into_inner().unwrap() {
            items.extend(purge_store(&store, purges));
        }
        self.record(&items)?;
        Ok(items)
    }

    fn step<'a>(&self, candidate: &'a Candidate, bytes: u64, batched: &HashSet<Key>) -> Step<'a> {
        let kept = |why: String| {
            Step::Done(SweepItem::new(candidate, "dispatch-noise-kept", bytes).because(why))
        };
        let failed =
            |why: String| Step::Done(SweepItem::new(candidate, "failed", bytes).because(why));
        // A live handle beats the triage: anything that became active between
        // assessment and purge is kept, never purged. The check re-reads the
        // store's own last-write stamp, so a session written since the triage
        // reads as active here.
        let targets = candidate_targets(candidate);
        if !matches!(assess_activity(candidate, &targets, None), Activity::Idle) {
            return kept("active at purge time; kept".into());
        }
        // Deleting a parent can take its children with it, so the store is
        // asked again right before the delete — the answer can change. An
        // unverifiable session is never swept.
        let Some(adapter) = adapter_for(candidate.source) else {
            return failed("no store adapter for the source".into());
        };
        let children = match adapter.child_sessions(candidate) {
            Ok(children) => children,
            Err(error) => return failed(error.to_string()),
        };
        // Children in the same batch go in the same transaction.
        if !children
            .iter()
            .all(|child| batched.contains(&key(candidate.source.as_str(), child)))
        {
            return kept(format!("has child sessions ({}); kept", children.join(",")));
        }
        // The assessment must carry the SAME bundle basis the delete adapter
        // compares against: `bundle` is the source adapter's own digest — a
        // shared store's session rows, not the whole database file.
        let bundle = match bundle(candidate) {
            Ok(bundle) => bundle,
            Err(error) => return failed(error.to_string()),
        };
        let bytes = bundle.bytes;
        // The stores that keep every session as rows in one file are deleted
        // per store, in one transaction. Their sessions own no files, so the
        // rows ARE the session.
        if let Some(store) = batched_shared_store(candidate) {
            return Step::Batched(
                store,
                SharedPurge {
                    candidate,
                    bytes,
                    children,
                },
            );
        }
        let assessment = Assessment {
            session_id: candidate.id.clone(),
            source: candidate.source.as_str().into(),
            modified: candidate.modified.clone(),
            source_bytes: bytes,
            source_sha256: bundle.sha256,
            eligible: true,
            in_progress: false,
            already_cleaned: false,
            blockers: vec![],
            blocker_codes: vec![],
            targets: bundle.targets,
        };
        match delete_candidate(candidate, &assessment, self.source_root) {
            Ok(_) => {
                Step::Done(SweepItem::new(candidate, "aggregate-purged", bytes).because(PURGED))
            }
            Err(error) => failed(error.to_string()),
        }
    }

    /// The sweep's own handle appends the record: opening a second one would
    /// re-read and re-parse the whole journal for its quarantine scan.
    fn record(&self, items: &[SweepItem]) -> Result<(), Error> {
        let purged: Vec<&SweepItem> = items.iter().filter(|item| item.is_purged()).collect();
        let mut sources = BTreeMap::<&str, (usize, u64)>::new();
        for item in &purged {
            let entry = sources.entry(&item.source).or_default();
            entry.0 += 1;
            entry.1 += item.source_bytes;
        }
        let sources: Vec<Value> = sources
            .into_iter()
            .map(|(source, (count, bytes))| json!({"source": source, "count": count, "bytes": bytes}))
            .collect();
        self.journal
            .append(
                "retention.aggregate_purge",
                &json!({
                    "schema": "innen.retention.aggregate-purge.v1",
                    "count": purged.len(),
                    "bytes": purged.iter().map(|item| item.source_bytes).sum::<u64>(),
                    "sources": sources,
                    "session_ids": purged.iter().map(|item| &item.session_id).collect::<Vec<_>>(),
                    "parents": self.parents,
                    "templates": self.templates,
                    "failed": items.iter().filter(|item| item.status == "failed").count(),
                    "observed_utc": observed_utc_now(),
                    "provenance": "innen retention sweep 80/20",
                }),
            )
            .map(|_| ())
            .map_err(|error| Error::Journal(error.to_string()))
    }
}

/// One transaction for every session of one store. The batch fails as a unit:
/// no session in it is then claimed as purged, and the next slice retries.
fn purge_store(store: &Path, mut purges: Vec<SharedPurge>) -> Vec<SweepItem> {
    let mut items = Vec::new();
    // A child that dropped out of the batch (it became active, or it could not
    // be read) keeps every ancestor in it.
    loop {
        let ids: HashSet<&str> = purges
            .iter()
            .map(|purge| purge.candidate.id.as_str())
            .collect();
        let (ready, waiting): (Vec<_>, Vec<_>) = purges.into_iter().partition(|purge| {
            purge
                .children
                .iter()
                .all(|child| ids.contains(child.as_str()))
        });
        purges = ready;
        if waiting.is_empty() {
            break;
        }
        items.extend(waiting.iter().map(|purge| {
            SweepItem::new(purge.candidate, "dispatch-noise-kept", purge.bytes)
                .because("a child session is kept")
        }));
    }
    let Some(first) = purges.first() else {
        return items;
    };
    let ids: Vec<String> = purges
        .iter()
        .map(|purge| purge.candidate.id.clone())
        .collect();
    // Without the store's own owner tables the batch is refused: running it
    // anyway would leave the session rows behind.
    let outcome = sqlite::owner_tables(first.candidate.source, store)
        .and_then(|tables| sqlite::delete_shared_db_sessions(store, &tables, &ids));
    let (status, detail) = match outcome {
        Ok(()) => ("aggregate-purged", PURGED.to_string()),
        Err(error) => ("failed", error.to_string()),
    };
    items.extend(
        purges.iter().map(|purge| {
            SweepItem::new(purge.candidate, status, purge.bytes).because(detail.clone())
        }),
    );
    items
}
