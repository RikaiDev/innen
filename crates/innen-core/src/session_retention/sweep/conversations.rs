//! Conversations are stored in the journal one by one, then purged.

use super::super::*;
use super::receipt::SweepItem;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// Bounded fan-out: four workers keep every disk queue deep enough to
/// saturate without starving the host (owner ruling 2026-12-05).
const WORKERS: usize = 4;

pub(super) struct ConversationRun<'a> {
    pub journal: &'a Journal,
    pub root: &'a Path,
    pub source_root: Option<&'a Path>,
    pub store: &'a [Candidate],
    pub candidates: &'a BTreeMap<(String, String), &'a Candidate>,
    pub index: &'a SessionEventIndex,
    pub events: &'a [Value],
    pub deadline: Option<Instant>,
    pub background_demoted: bool,
    pub execute: bool,
}

/// One session's outcome, and the other hard links to its native files with
/// the bytes those keep on disk.
type Outcome = (SweepItem, (u64, u64));

impl ConversationRun<'_> {
    /// Depth groups run sequentially, deepest first (a parent's purge may
    /// cascade into its children, so every child finishes first); the sessions
    /// inside one group are independent and run in parallel.
    pub(super) fn run(&self, work: &[(Assessment, usize)]) -> Vec<Outcome> {
        let outcomes = Mutex::new(Vec::new());
        let depths: BTreeSet<usize> = work.iter().map(|(_, depth)| *depth).collect();
        for depth in depths.into_iter().rev() {
            let group: Vec<&Assessment> = work
                .iter()
                .filter(|(_, at)| *at == depth)
                .map(|(item, _)| item)
                .collect();
            let next = AtomicUsize::new(0);
            std::thread::scope(|scope| {
                for _ in 0..WORKERS {
                    scope.spawn(|| {
                        while let Some(assessment) = group.get(next.fetch_add(1, Ordering::Relaxed))
                        {
                            // The slice's wall-time bound: no new session
                            // starts once the deadline is reached. The rest
                            // stays in `remaining` for the next invocation.
                            if self.deadline.is_some_and(|at| Instant::now() >= at) {
                                break;
                            }
                            let outcome = self.settle(assessment);
                            outcomes.lock().unwrap().push(outcome);
                        }
                    });
                }
            });
        }
        outcomes.into_inner().unwrap()
    }

    fn settle(&self, assessment: &Assessment) -> Outcome {
        let mut item = SweepItem {
            session_id: assessment.session_id.clone(),
            source: assessment.source.clone(),
            status: "failed".into(),
            source_bytes: assessment.source_bytes,
            compact_bytes: None,
            detail: None,
        };
        // Measured before anything is deleted; reported in dry runs too.
        let links = hard_links(&assessment.targets);
        match self.store_and_purge(assessment, &mut item) {
            Ok(status) => {
                item.status = status.into();
                item.detail = (links.0 > 0).then(|| {
                    format!(
                        "{} other hard link(s) keep {} bytes on disk; removing this path frees no space",
                        links.0, links.1
                    )
                });
            }
            Err(error) => item.detail = Some(error.to_string()),
        }
        (item, links)
    }

    fn store_and_purge(
        &self,
        assessment: &Assessment,
        item: &mut SweepItem,
    ) -> Result<&'static str, Error> {
        let candidate = self
            .candidates
            .get(&(assessment.session_id.clone(), assessment.source.clone()))
            .ok_or_else(|| {
                Error::Proof(format!(
                    "session not found: {}:{}",
                    assessment.source, assessment.session_id
                ))
            })?;
        idle::yield_to_pressure();
        idle::cooperative_yield(self.background_demoted);
        if !self.execute {
            return Ok(if assessment.eligible {
                "eligible"
            } else {
                "compactable"
            });
        }
        let mut appended: Vec<(String, Value)> = Vec::new();
        if !assessment.eligible {
            let started = Instant::now();
            let (record, fresh) =
                compact_and_attest(self.journal, self.root, candidate, self.index, self.events)?;
            appended = fresh;
            item.compact_bytes = Some(record.bytes);
            item.source_bytes = record.source_bytes;
            // Per-session timing: the sweep's wall time is the sum of these,
            // and a background job that cannot say where its minutes go
            // cannot be made cheap.
            eprintln!(
                "{}",
                json!({
                    "session": item.session_id,
                    "source": item.source,
                    "step": "compact",
                    "ms": started.elapsed().as_millis() as u64,
                    "bundle_before_ms": record.timings.bundle_before_ms,
                    "dialogue_ms": record.timings.dialogue_ms,
                    "bundle_after_ms": record.timings.bundle_after_ms,
                    "coverage_gate_ms": record.timings.coverage_gate_ms,
                    "compress_ms": record.timings.compress_ms,
                    "graph_ms": record.timings.graph_ms,
                })
            );
        }
        // The purge assessment sees the indexed journal plus this session's
        // own fresh compaction events — no journal re-read, no rescan, no
        // per-session copy.
        let started = Instant::now();
        purge_candidate(
            self.journal,
            candidate,
            self.store,
            self.source_root,
            true,
            &JournalScope {
                index: self.index,
                events: self.events,
                appended: &appended,
            },
        )?;
        eprintln!(
            "{}",
            json!({
                "session": item.session_id,
                "source": item.source,
                "step": "purge",
                "ms": started.elapsed().as_millis() as u64,
            })
        );
        Ok("removed")
    }
}
