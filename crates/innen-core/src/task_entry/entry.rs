//! The retrieval entry point: journal replay, an in-RAM search index, candidate
//! ranking, baseline/authority resolution, and the JSON payload both views
//! render from.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Value};

use crate::graph::{replay, Fields};
use crate::journal::observed_utc_now;

use super::admission::{
    has_all_search_terms, has_entity_anchor, literal_candidate_scores_map,
    literal_candidate_scores_scan,
};
use super::budget::fit_to_budget;
use super::compress::{
    constraint_ids, drop_accounted_terms, fold_ranked, prune_candidates, term_weights_map,
    weights_from_df,
};
use super::expansion::evidence_argv;
use super::fallback::{per_term_candidates_map, per_term_candidates_scan};
use super::fts::{fts_scores, ram_index};
use super::node_identity::NodeSource;
use super::output::Selected;
use super::query_terms::{
    extract_constraint_cues, extract_operation_cue, extract_query_terms, has_asset_edit_intent,
};
use super::resolution::Findings;
use super::traversal::{best_scored_focus, traverse_candidates};
use super::types::TaskEntryOptions;

/// Phase timing for the retrieval pipeline, printed when INNEN_TIMING is
/// set: the receipt behind the 500 ms acceptance.
pub(super) fn timed<R>(label: &str, run: impl FnOnce() -> R) -> R {
    let started = std::time::Instant::now();
    let out = run();
    if std::env::var("INNEN_TIMING").is_ok() {
        eprintln!("timing: {label} = {:?}", started.elapsed());
    }
    out
}

/// Main entry point for task-context retrieval.
pub fn task_entry(root: &Path, options: &TaskEntryOptions) -> Result<Value, String> {
    // 1. Check journal presence without creating cwd/.innen
    let journal_file = root.join(".innen").join("journal.jsonl");
    if !journal_file.is_file() {
        return Err("knowledge journal unavailable; supply --root <knowledge-base>".into());
    }

    let as_of = options.as_of.clone().unwrap_or_else(observed_utc_now);

    // 2. The query graph. The persistent derived index (`index.redb` +
    //    `fts/` + sidecars, built by `innen index rebuild`) serves the
    //    default path: replaying the journal and rebuilding an in-RAM
    //    tantivy index cost every query multi-second latency (145 s measured
    //    on the innen-wiki knowledge base) for state that rarely changes
    //    between builds. Nodes are never validity-filtered (so the stored
    //    snapshot matches any as_of), and the stored edge rows filter per
    //    query with the same rule replay applies. Missing or corrupt derived
    //    files fall back to the replay path — the journal remains the source
    //    of truth, and `innen index rebuild` restores the derived bytes.
    let persistent = crate::index::query_graph_cached(root);
    let legacy: Option<crate::graph::Materialized> = if persistent.is_some() {
        None
    } else {
        crate::index::check_replay_size(root)?;
        let graph = replay(root, Fields::All, Some(&as_of), options.include_expired)
            .map_err(|e| e.to_string())?;
        Some(graph)
    };
    // Node payloads by id: the replay path reads its materialized map; the
    // persistent path point-reads redb through a memoized view.
    let nodes_src = match (&persistent, &legacy) {
        (Some(pg), _) => NodeSource::Lazy(&pg.nodes),
        (None, Some(graph)) => NodeSource::Full(&graph.nodes),
        (None, None) => unreachable!("one of the two query paths always supplies the graph"),
    };
    // Edges, filtered per query by the same validity rule the replay path
    // applies: the persistent path parses the sidecar (milliseconds); the
    // replay path's materialize already filtered its rows.
    let edges: Vec<crate::graph::StoredEdge> = match (&persistent, &legacy) {
        (Some(_), _) => crate::graph::filter_edges(
            crate::index::load_edges(root).map_err(|e| e.to_string())?,
            Some(&as_of),
            options.include_expired,
        ),
        (None, Some(graph)) => graph.edges.clone(),
        (None, None) => unreachable!("one of the two query paths always supplies the graph"),
    };

    // Tantivy over the query graph: the persistent on-disk index when it
    // exists, otherwise an in-RAM build with the CJK tokenizer.
    let index = match (&persistent, &legacy) {
        (Some(pg), _) => pg.fts.clone(),
        (None, Some(graph)) => ram_index(&graph.nodes)?,
        (None, None) => unreachable!("one of the two query paths always supplies the graph"),
    };

    // 3. Search seeds: Tantivy FTS + literal substring
    let terms = extract_query_terms(&options.q);
    let identity_terms: Vec<&str> = terms
        .iter()
        .map(String::as_str)
        .filter(|term| {
            let ascii_word = term.chars().all(|c| c.is_ascii_alphanumeric());
            let chars = term.chars().count();
            (ascii_word && chars >= 3) || (!ascii_word && chars >= 2)
        })
        .collect();
    // ASCII words of at least three characters are useful entity anchors
    // (e.g. `weemed`). When one is present, generic intent terms such as
    // `標準字` must never admit a different named entity.
    let entity_terms: Vec<&str> = identity_terms
        .iter()
        .copied()
        .filter(|term| term.chars().all(|c| c.is_ascii_alphanumeric()))
        .collect();
    let fts_scores = if options.q.trim().is_empty() {
        BTreeMap::new()
    } else {
        fts_scores(&index, &options.q, &terms)?
    };

    // 4. Literal substring matching on identity fields. FTS is broad by
    // design: a single generic identity term is noise, while a conjunctive
    // match for the complete request is a useful topic candidate.
    let q_lower = options.q.trim().to_lowercase();
    let allow_partial_identity = has_asset_edit_intent(&options.q);
    let mut candidate_scores: BTreeMap<String, (f64, String)> = BTreeMap::new(); // id -> (score, why)

    timed("fts admission", || {
        // One batched point-read for the whole hit set (per-id transactions
        // cost ~7 ms each on this store).
        let hit_ids: Vec<String> = fts_scores.keys().cloned().collect();
        let hit_nodes: std::collections::HashMap<String, Value> = nodes_src.get_many(&hit_ids);
        for (id, fts_score) in &fts_scores {
            let Some(node) = hit_nodes.get(id) else {
                continue;
            };
            // The AND-token search already required every query term to match
            // this document's tokens, which tolerates a paraphrase. A named
            // entity must also be the node's own identity, unless the node's
            // text literally holds the complete request.
            let admitted = entity_terms.is_empty()
                || has_entity_anchor(node, &entity_terms)
                || has_all_search_terms(node, &identity_terms);
            if admitted {
                candidate_scores.insert(id.clone(), (*fts_score, "fts_identity_match".to_string()));
            }
        }
    });

    // The literal seed scan, per path: the persistent path streams the
    // identity sidecar (accumulating document frequencies for this query's
    // weighting consumers in the same pass); the replay path walks its
    // materialized map. Both produce the same candidates and scores — the
    // equivalence tests hold them together.
    // The literal seed scan, per path: the persistent path streams the
    // identity sidecar (returning the document frequencies its pass
    // accumulated for this query's weighting consumers); the replay path
    // walks its materialized map. Both produce the same candidates and
    // scores — the equivalence tests hold them together.
    let weights_terms: Vec<f64>;
    let weights_identity: Vec<f64>;
    match (&persistent, &legacy) {
        (Some(pg), _) => {
            let query = super::admission::LiteralQuery {
                terms: &terms,
                identity_terms: &identity_terms,
                entity_terms: &entity_terms,
                q_lower: &q_lower,
                allow_partial_identity,
            };
            let scan_started = std::time::Instant::now();
            let (df_terms, df) =
                literal_candidate_scores_scan(root, &nodes_src, &query, &mut candidate_scores)
                    .map_err(|e| e.to_string())?;
            if std::env::var("INNEN_TIMING").is_ok() {
                eprintln!("timing: identity scan = {:?}", scan_started.elapsed());
            }
            let n = pg.meta.node_count;
            let weights_for = |list: &[String]| -> Vec<f64> {
                let frequencies: Vec<usize> = list
                    .iter()
                    .map(|term| {
                        let lowered = term.to_lowercase();
                        df_terms
                            .iter()
                            .position(|candidate| *candidate == lowered)
                            .and_then(|index| df.get(index).copied())
                            .unwrap_or(0)
                    })
                    .collect();
                weights_from_df(&frequencies, n)
            };
            let identity_owned: Vec<String> =
                identity_terms.iter().map(|s| s.to_string()).collect();
            weights_terms = weights_for(&terms);
            weights_identity = weights_for(&identity_owned);
        }
        (None, Some(graph)) => {
            literal_candidate_scores_map(
                &graph.nodes,
                &terms,
                &identity_terms,
                &entity_terms,
                &q_lower,
                allow_partial_identity,
                &mut candidate_scores,
            );
            weights_terms = term_weights_map(&graph.nodes, &terms);
            weights_identity = term_weights_map(
                &graph.nodes,
                &identity_terms
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>(),
            );
        }
        (None, None) => unreachable!("one of the two query paths always supplies the graph"),
    };

    // 5. Rank candidate seeds (preserving BM25 / literal relevance)
    let mut ranked_candidates: Vec<(String, f64, String)> = candidate_scores
        .into_iter()
        .map(|(id, (score, why))| (id, score, why))
        .collect();
    ranked_candidates.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    // 5b. A request that matches nothing as a whole is not an empty answer:
    // retry per identity term and say which terms found nothing.
    let mut unmatched_terms: Vec<String> = Vec::new();
    let mut fallback_truncated = false;
    if ranked_candidates.is_empty() && identity_terms.len() >= 2 {
        let found = match (&persistent, &legacy) {
            (Some(_), _) => per_term_candidates_scan(root, &identity_terms, &weights_identity)
                .map_err(|e| e.to_string())?,
            (None, Some(graph)) => per_term_candidates_map(&graph.nodes, &identity_terms),
            (None, None) => unreachable!("one of the two query paths always supplies the graph"),
        };
        ranked_candidates = found.candidates;
        unmatched_terms = found.unmatched;
        fallback_truncated = found.truncated;
    }
    let (ranked_candidates, shown_label, folded_ids) =
        timed("fold", || fold_ranked(ranked_candidates, &nodes_src));
    let partial = !unmatched_terms.is_empty()
        || ranked_candidates
            .iter()
            .any(|c| c.2.starts_with("term_coverage:"));

    // 6. Bounded, typed relationship traversal from candidates
    let (linked_projects, connected_decisions, candidate_status_map, approved_candidates) =
        timed("traverse", || {
            traverse_candidates(&ranked_candidates, &nodes_src, &edges)
        });

    let focus = timed("focus", || {
        best_scored_focus(
            &ranked_candidates,
            &nodes_src,
            &edges,
            &terms,
            &weights_terms,
        )
    });
    drop_accounted_terms(&mut unmatched_terms, &focus.constraints);
    // Per-term matches are weak evidence of ownership; claim only the
    // projects of the best-covered candidates.
    let linked_projects = if partial {
        focus.projects
    } else {
        linked_projects
    };

    // 7. Baseline & Authority Analysis (Intent-specific)
    let is_asset_edit = has_asset_edit_intent(&options.q);
    let mut missing_evidence: Vec<String> = Vec::new();

    let baseline = if approved_candidates.len() == 1 {
        let (id, label, status) = &approved_candidates[0];
        Some(json!({
            "id": id,
            "label": label,
            "status": status,
        }))
    } else {
        None
    };

    let resolution = Findings {
        matched: !ranked_candidates.is_empty(),
        partial,
        fallback_truncated,
        unmatched_terms: &unmatched_terms,
        is_asset_edit,
        approved: approved_candidates.len(),
        projects: linked_projects.len(),
    }
    .resolve(&mut missing_evidence);

    let operation = extract_operation_cue(&options.q);
    let constraints_cues = extract_constraint_cues(&options.q);

    let shown_ids = constraint_ids(&focus.constraints);
    let ranked_candidates = prune_candidates(ranked_candidates, &shown_ids, partial);
    let total = ranked_candidates.len();
    let selected: Vec<(String, f64, String)> = ranked_candidates
        .into_iter()
        .skip(options.offset)
        .take(options.limit)
        .collect();

    let next = options.offset.saturating_add(selected.len());
    let next_offset = if next < total { Some(next) } else { None };

    let is_evidence_view = options.view == "evidence";

    let argv = evidence_argv(root, options);

    let mut out = json!({
        "scope": "task_context_entry",
        "resolution": resolution,
        "user_request": options.q,
        "operation_cue": operation,
        "constraints_cue": {
            "extracted": constraints_cues,
            "authoritative_request": options.q,
            "note": "Extracted cues are heuristic hypotheses only; original user_request is authoritative",
        },
        "baseline": baseline,
        "linked_projects": linked_projects.into_iter().collect::<Vec<_>>(),
        "neighborhood": focus.neighborhood,
        "neighborhood_total": focus.neighborhood_total,
        "constraints": focus.constraints,
        "constraints_total": focus.constraints_total,
        "decisions": connected_decisions,
        "missing_evidence": missing_evidence,
        "total": total,
        "next_offset": next_offset,
        "evidence_expansion": {
            "argv": argv,
            "hint": "Run with --view evidence for complete node payloads and physical journal event history",
        },
    });

    if !folded_ids.is_empty() {
        out["folded"] = json!(folded_ids);
    }

    // Freshness report for the persistent path: the derived index may predate
    // recent journal events (a rebuild is an explicit offline step). Silently
    // serving stale results is not acceptable; silently rebuilding in the
    // query's latency budget is the old disaster. The payload says where it
    // stands and the agent decides.
    if let Some(pg) = &persistent {
        let current_len = journal_file.metadata().map(|m| m.len()).unwrap_or(0);
        if current_len > pg.meta.journal_len {
            out["index_stale"] = json!({
                "journal_bytes_ahead": current_len - pg.meta.journal_len,
                "hint": "run `innen index rebuild` to refresh the derived index",
            });
        }
    }

    let view = Selected {
        nodes: &nodes_src,
        shown_label: &shown_label,
        status: &candidate_status_map,
    };
    if is_evidence_view {
        out["candidates"] = view.evidence(root, selected)?;
    } else {
        out["fields"] = json!(["id", "kind", "label", "score", "status", "why"]);
        out["rows"] = view.rows(selected);
    }

    if let Some(budget) = options.budget {
        fit_to_budget(&mut out, budget, options.offset);
    }
    Ok(out)
}
