//! What one sweep reports: the outcome of every session and the totals that
//! follow from them.

use super::super::*;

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
    /// Why sessions stay, counted per reason.
    pub kept: std::collections::BTreeMap<&'static str, usize>,
    /// Sessions that left the store during the run without this sweep having
    /// removed them. Never expected.
    pub unplanned_gone: Vec<String>,
    /// Shared stores whose freed pages were returned to the disk, or why not.
    pub upkeep: Vec<StoreUpkeep>,
    /// What happened to the query index after new knowledge was stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    pub items: Vec<SweepItem>,
}

impl SweepItem {
    pub(super) fn new(candidate: &Candidate, status: &str, source_bytes: u64) -> Self {
        Self {
            session_id: candidate.id.clone(),
            source: candidate.source.as_str().into(),
            status: status.into(),
            source_bytes,
            compact_bytes: None,
            detail: None,
        }
    }

    pub(super) fn because(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub(super) fn is_purged(&self) -> bool {
        self.status == "removed" || self.status == "aggregate-purged"
    }
}

impl SweepReceipt {
    /// The counters are the item list's own counts: one source of truth, so a
    /// receipt can never claim something its items do not show.
    pub(super) fn count_items(&mut self) {
        let with = |status: &str| {
            self.items
                .iter()
                .filter(|item| item.status == status)
                .count()
        };
        self.aggregate_purged = with("aggregate-purged");
        self.removed = with("removed");
        self.failed = with("failed");
        self.compacted = self
            .items
            .iter()
            .filter(|item| item.compact_bytes.is_some())
            .count();
        self.native_bytes_removed = self
            .items
            .iter()
            .filter(|item| item.is_purged())
            .map(|item| item.source_bytes)
            .sum();
        self.compact_bytes_written = self
            .items
            .iter()
            .filter_map(|item| item.compact_bytes)
            .sum();
    }
}
