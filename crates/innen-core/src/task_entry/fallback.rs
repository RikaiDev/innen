//! Per-term retry for a request that matched no node as a whole.

use std::collections::HashMap;
use std::path::Path;

use super::compress::term_weights_map;
use super::node_identity::node_identity_text;

use serde_json::Value;

/// Per-term fallback keeps only the best-covered candidates: one generic term
/// can match dozens of nodes, and a long tail is noise, not context.
pub(super) const FALLBACK_CANDIDATE_LIMIT: usize = 10;

/// Candidates ranked by term coverage, the terms no node contained, and
/// whether the list was cut at `FALLBACK_CANDIDATE_LIMIT`.
pub(super) struct TermFallback {
    pub candidates: Vec<(String, f64, String)>,
    pub unmatched: Vec<String>,
    pub truncated: bool,
}

/// Rank nodes by how many identity terms their identity fields contain.
///
/// Streams the identity sidecar (the replay path's map version walked the
/// full node map and re-ran a second full pass inside `term_weights`; the
/// sidecar carries the same pre-lowercased identity text, and the node
/// count comes from `meta.json`). Two passes over plain text: document
/// frequencies first, then the scored candidates.
pub(super) fn per_term_candidates_scan(
    root: &Path,
    identity_terms: &[&str],
    weights: &[f64],
) -> std::io::Result<TermFallback> {
    let lowered: Vec<String> = identity_terms.iter().map(|t| t.to_lowercase()).collect();
    let total_weight: f64 = weights.iter().sum();
    let mut covered = vec![false; lowered.len()];
    let mut candidates: Vec<(String, f64, String)> = Vec::new();
    crate::index::for_each_identity_line(root, &mut |line| {
        let hits: Vec<usize> = (0..lowered.len())
            .filter(|i| line.identity.contains(lowered[*i].as_str()))
            .collect();
        for i in &hits {
            covered[*i] = true;
        }
        if !hits.is_empty() {
            candidates.push((
                line.id.clone(),
                hits.iter().map(|i| weights[*i]).sum::<f64>() / total_weight,
                format!("term_coverage:{}/{}", hits.len(), lowered.len()),
            ));
        }
    })?;
    candidates.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let truncated = candidates.len() > FALLBACK_CANDIDATE_LIMIT;
    candidates.truncate(FALLBACK_CANDIDATE_LIMIT);
    let unmatched = if candidates.is_empty() {
        Vec::new()
    } else {
        identity_terms
            .iter()
            .zip(covered)
            .filter(|(_, hit)| !hit)
            .map(|(t, _)| (*t).to_string())
            .collect()
    };
    Ok(TermFallback {
        candidates,
        unmatched,
        truncated,
    })
}

/// Rank nodes by how many identity terms their identity fields contain.
pub(super) fn per_term_candidates_map(
    nodes: &HashMap<String, Value>,
    identity_terms: &[&str],
) -> TermFallback {
    let lowered: Vec<String> = identity_terms.iter().map(|t| t.to_lowercase()).collect();
    let owned: Vec<String> = identity_terms.iter().map(|t| (*t).to_string()).collect();
    let weights = term_weights_map(nodes, &owned);
    let total_weight: f64 = weights.iter().sum();
    let mut covered = vec![false; lowered.len()];
    let mut candidates: Vec<(String, f64, String)> = Vec::new();
    for (id, node) in nodes {
        let hay = node_identity_text(node).to_lowercase();
        let hits: Vec<usize> = (0..lowered.len())
            .filter(|i| hay.contains(&lowered[*i]))
            .collect();
        for i in &hits {
            covered[*i] = true;
        }
        if !hits.is_empty() {
            candidates.push((
                id.clone(),
                hits.iter().map(|i| weights[*i]).sum::<f64>() / total_weight,
                format!("term_coverage:{}/{}", hits.len(), lowered.len()),
            ));
        }
    }
    candidates.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let truncated = candidates.len() > FALLBACK_CANDIDATE_LIMIT;
    candidates.truncate(FALLBACK_CANDIDATE_LIMIT);
    let unmatched = if candidates.is_empty() {
        Vec::new()
    } else {
        identity_terms
            .iter()
            .zip(covered)
            .filter(|(_, hit)| !hit)
            .map(|(t, _)| (*t).to_string())
            .collect()
    };
    TermFallback {
        candidates,
        unmatched,
        truncated,
    }
}
