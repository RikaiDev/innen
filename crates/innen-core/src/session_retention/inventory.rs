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
    inventory_of(root, &candidates)
}

/// Assess an already enumerated store. Enumerating reads the tail of every
/// native session, so callers that touch many sessions enumerate once and
/// reuse the list.
pub(super) fn inventory_of(
    root: &Path,
    candidates: &[Candidate],
) -> Result<Vec<Assessment>, Error> {
    let graph = load_graph(root)?;
    candidates
        .iter()
        .map(|candidate| {
            Ok(
                assess_candidate_with_graph(&graph, candidate).unwrap_or_else(|error| Assessment {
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
                }),
            )
        })
        .collect()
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
    // Byte attribution by DISTINCT store path: sources whose sessions share
    // one database file (kilo's kilo.db, antigravity's summaries db) had
    // that file's size attributed to EVERY session - 117 kilo sessions
    // reported 281 GB for a 4 GB store. The per-assessment source_bytes
    // stays the real file size (the purge-time integrity check depends on
    // it); the summary counts each store file once.
    let mut seen_store_paths: BTreeMap<String, std::collections::BTreeSet<PathBuf>> =
        BTreeMap::new();
    for assessment in assessments {
        let source = summary
            .by_source
            .entry(assessment.source.clone())
            .or_default();
        source.total += 1;
        let store_path = assessment
            .targets
            .first()
            .cloned()
            .unwrap_or_else(|| format!("session:{}", assessment.session_id).into());
        let first_seen = seen_store_paths
            .entry(assessment.source.clone())
            .or_default()
            .insert(store_path.clone());
        if first_seen {
            source.bytes = source.bytes.saturating_add(assessment.source_bytes);
        }
        if assessment.eligible {
            source.eligible += 1;
            summary.eligible += 1;
            if first_seen {
                summary.eligible_bytes = summary
                    .eligible_bytes
                    .saturating_add(assessment.source_bytes);
            }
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
