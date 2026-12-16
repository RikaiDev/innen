//! Store-wide inventory: enumerate every native session once, assess each one,
//! and aggregate the result into a summary safe to print.

use super::*;

pub fn inventory(
    root: &Path,
    source: Option<Source>,
    source_root: Option<&Path>,
) -> Result<Vec<Assessment>, Error> {
    let candidates = find_all_candidates(source, source_root)
        .map_err(|error| Error::Conversation(error.to_string()))?;
    let facts = SharedFacts::build(&candidates);
    inventory_of(root, &candidates, &facts)
}

/// Assess an already enumerated store. Enumerating reads the tail of every
/// native session, so callers that touch many sessions enumerate once and
/// reuse the list.
pub(super) fn inventory_of(
    root: &Path,
    candidates: &[Candidate],
    facts: &SharedFacts,
) -> Result<Vec<Assessment>, Error> {
    let graph = load_graph(root)?;
    inventory_with_graph(&graph, candidates, facts)
}

/// Assess an already enumerated store against a graph the caller loaded. The
/// sweep loads the journal once for both the graph and the per-session event
/// pairs; asking it to load the graph again would re-read 1.3 GB.
pub(super) fn inventory_with_graph(
    graph: &crate::graph::Materialized,
    candidates: &[Candidate],
    facts: &SharedFacts,
) -> Result<Vec<Assessment>, Error> {
    let hash_index = build_hash_index(graph);
    let assessment_index = AssessmentIndex::build(graph);
    Ok(candidates
        .iter()
        .map(|candidate| {
            assess_candidate_with_graph(
                graph,
                candidate,
                &hash_index,
                &assessment_index,
                Some(facts),
            )
            .unwrap_or_else(|error| Assessment {
                session_id: candidate.id.clone(),
                source: candidate.source.as_str().into(),
                modified: candidate.modified.clone(),
                source_bytes: 0,
                source_sha256: String::new(),
                eligible: false,
                in_progress: false,
                already_cleaned: false,
                blockers: vec![format!("assessment failed: {error}")],
                blocker_codes: vec![BLOCKER_ASSESSMENT_ERROR.into()],
                targets: candidate_targets(candidate),
            })
        })
        .collect())
}

pub fn summarize_inventory(assessments: &[Assessment]) -> InventorySummary {
    let mut summary = InventorySummary {
        schema: "innen.session-retention-summary.v3",
        total: assessments.len(),
        eligible: 0,
        eligible_bytes: 0,
        in_progress: 0,
        already_cleaned: 0,
        by_source: BTreeMap::new(),
        blocker_codes: BTreeMap::new(),
    };
    // Byte attribution sums each session's OWN bundle bytes. For
    // shared-database stores (kilo) the bundle is the session's expanded
    // export — the store compresses it on disk, so the sum measures the
    // LOGICAL content mass the archive must compress, which is the number
    // the compression contract is about. (An earlier dedup-by-path here
    // broke per-session stores: opencode's honest per-session bytes were
    // collapsed to a single entry.)
    for assessment in assessments {
        let source = summary
            .by_source
            .entry(assessment.source.clone())
            .or_default();
        source.total += 1;
        source.bytes = source.bytes.saturating_add(assessment.source_bytes);
        if assessment.eligible {
            source.eligible += 1;
            summary.eligible += 1;
            summary.eligible_bytes = summary
                .eligible_bytes
                .saturating_add(assessment.source_bytes);
        }
        if assessment.in_progress {
            summary.in_progress += 1;
        }
        if assessment.already_cleaned {
            summary.already_cleaned += 1;
        }
        for code in &assessment.blocker_codes {
            *summary.blocker_codes.entry(code.clone()).or_default() += 1;
        }
    }
    summary
}
