//! The retrieval entry point: journal replay, an in-RAM search index, candidate
//! ranking, baseline/authority resolution, and the JSON payload both views
//! render from.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Value};
use tantivy::collector::TopDocs;
use tantivy::query::QueryParser;
use tantivy::schema::Value as _;
use tantivy::{doc, Index, TantivyDocument};

use crate::graph::materialize;
use crate::index::{ensure_tokenizer, schema};
use crate::journal::observed_utc_now;

use super::admission::{
    has_entity_anchor, literal_candidate_scores_map, literal_candidate_scores_scan,
};
use super::budget::fit_to_budget;
use super::compress::{
    clip_label, constraint_ids, drop_accounted_terms, fold_ranked, prune_candidates,
    term_weights_map, weights_from_df,
};
use super::expansion::evidence_argv;
use super::fallback::{
    per_term_candidates_map, per_term_candidates_scan, FALLBACK_CANDIDATE_LIMIT,
};
use super::node_identity::{node_kind, node_searchable_text, node_text, NodeSource};
use super::query_terms::{
    extract_constraint_cues, extract_operation_cue, extract_query_terms, has_asset_edit_intent,
    sanitize_for_tantivy,
};
use super::traversal::{best_scored_focus, traverse_candidates};
use super::types::TaskEntryOptions;

/// Phase timing for the retrieval pipeline, printed when INNEN_TIMING is
/// set: the receipt behind the 500 ms acceptance.
fn timed<R>(label: &str, run: impl FnOnce() -> R) -> R {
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
        // The parsed journal events are cached against the journal's own
        // state: the expensive read-and-parse runs only when the journal
        // changes, and the materialize keeps its own as_of semantics.
        let events: Vec<Value> = crate::session_retention::load_journal_events_cached(root)
            .map_err(|e| e.to_string())?;
        Some(materialize(&events, Some(&as_of), options.include_expired))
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
    // exists, otherwise the legacy in-RAM build with the CJK tokenizer.
    let index_schema = schema();
    let body_field = index_schema.get_field("body").expect("schema defines body");
    let id_field = index_schema.get_field("id").expect("schema defines id");
    let index: Index = match (&persistent, &legacy) {
        (Some(pg), _) => pg.fts.clone(),
        (None, Some(graph)) => {
            let ram = Index::create_in_ram(index_schema);
            ensure_tokenizer(&ram);
            {
                let mut writer = ram.writer(15_000_000).map_err(|e| e.to_string())?;
                let mut ids: Vec<&String> = graph.nodes.keys().collect();
                ids.sort();
                for id in ids {
                    let node = &graph.nodes[id];
                    let text = node_searchable_text(node);
                    writer
                        .add_document(doc!(
                            body_field => text,
                            id_field => id.clone(),
                        ))
                        .map_err(|e| e.to_string())?;
                }
                writer.commit().map_err(|e| e.to_string())?;
            }
            ram
        }
        (None, None) => unreachable!("one of the two query paths always supplies the graph"),
    };

    let reader = index.reader().map_err(|e| e.to_string())?;
    let searcher = timed("reader+searcher", || reader.searcher());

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
    let mut fts_scores: BTreeMap<String, f64> = BTreeMap::new();

    if !options.q.trim().is_empty() {
        let mut parser = QueryParser::for_index(&index, vec![body_field]);
        // Conjunction by default: every query term must match the document's
        // TOKENS (the jieba segmentation), not its raw bytes. This is what
        // makes an agent's paraphrase recallable - '白畫面' vs the archived
        // '畫面變全白' share their tokens even though the substring gate
        // rejected the rewording.
        parser.set_conjunction_by_default();
        let sanitized = sanitize_for_tantivy(&options.q);
        let query_text = if !terms.is_empty() {
            terms.join(" ")
        } else {
            sanitized
        };
        // Tokenize the query with the index's own analyzer BEFORE parsing:
        // jieba splits a CJK term into words (白畫面 → 白 + 畫面), and the
        // tokens are searched as separate conjunctive terms. Fed to the
        // parser whole, a multi-word CJK term becomes a PHRASE query that
        // demands the words adjacent - the paraphrase (畫面變全白) fails it
        // even though every word is present. Word-level conjunction is the
        // paraphrase tolerance.
        let mut tokenizer = index
            .tokenizer_for_field(body_field)
            .map_err(|e| e.to_string())?;
        let mut query_tokens: Vec<String> = Vec::new();
        {
            let mut token_stream = tokenizer.token_stream(&query_text);
            while token_stream.advance() {
                let text = token_stream.token().text.clone();
                if !text.trim().is_empty() {
                    query_tokens.push(text);
                }
            }
        }
        // CJK tokens jieba does not know stay whole (白畫面), and as a
        // phrase they demand the words ADJACENT - the archived rewording
        // (畫面變全白) shares the window 畫面 but not the adjacency. Each
        // multi-char CJK token expands to an OR group over its 2-char
        // windows: the group matches when ANY window appears, the groups
        // AND together (conjunction default). The embedder is the
        // concept-level answer beyond this; this keeps the surface-form
        // recall working without one.
        let mut query_parts: Vec<String> = Vec::new();
        for token in &query_tokens {
            let cjk = token
                .chars()
                .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
                .count();
            if cjk >= 2 && token.chars().count() >= 3 {
                let chars: Vec<char> = token.chars().collect();
                let mut alternatives: std::collections::BTreeSet<String> =
                    std::collections::BTreeSet::new();
                alternatives.insert(token.clone());
                for window in chars.windows(2) {
                    alternatives.insert(window.iter().collect::<String>());
                }
                query_parts.push(format!(
                    "({})",
                    alternatives.into_iter().collect::<Vec<_>>().join(" OR ")
                ));
            } else {
                query_parts.push(token.clone());
            }
        }
        let query_text = query_parts.join(" ");

        if std::env::var("INNEN_TIMING").is_ok() {
            eprintln!("timing: fts query_text = {query_text:?}");
        }
        if let Ok(parsed) = timed("fts parse", || parser.parse_query(&query_text)) {
            if let Ok(top) = timed("fts search", || {
                searcher.search(&parsed, &TopDocs::with_limit(100).order_by_score())
            }) {
                let mut scored: Vec<(String, f32)> = Vec::new();
                for (bm25, addr) in top {
                    if let Ok(doc) = searcher.doc::<TantivyDocument>(addr) {
                        if let Some(id) = doc.get_first(id_field).and_then(|v| v.as_str()) {
                            scored.push((id.to_string(), bm25));
                        }
                    }
                }
                let max = scored.iter().map(|(_, s)| *s).fold(0.0_f32, f32::max);
                for (id, bm25) in scored {
                    let norm = if max == 0.0 {
                        0.0
                    } else {
                        (f64::from(bm25) / f64::from(max)).clamp(0.0, 1.0)
                    };
                    fts_scores.insert(id, norm);
                }
            }
        }
    }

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
            // The AND-token search already required every query term to
            // match this document's tokens - a paraphrase-tolerant form of
            // the old all-terms substring gate (which rejected rewordings).
            // The named-entity anchor still guards cross-entity pollution.
            let admitted = entity_terms.is_empty() || has_entity_anchor(node, &entity_terms);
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

    let resolution: &'static str = if ranked_candidates.is_empty() {
        missing_evidence
            .push("No matching entities or assets found in knowledge base for query".to_string());
        "missing"
    } else if partial {
        missing_evidence.push(format!(
            "The whole request matched nothing; showing per-term matches{}{}",
            if fallback_truncated {
                format!(" (best {FALLBACK_CANDIDATE_LIMIT} only)")
            } else {
                String::new()
            },
            if unmatched_terms.is_empty() {
                String::new()
            } else {
                format!(". No match for: {}", unmatched_terms.join(", "))
            }
        ));
        "partial"
    } else if is_asset_edit {
        // Asset-edit intent: require editable vector baseline and authority
        if approved_candidates.len() > 1 {
            missing_evidence.push(
                "Multiple approved baseline candidates found; selection is ambiguous".to_string(),
            );
            "ambiguous"
        } else if baseline.is_none() {
            missing_evidence
                .push("No approved editable baseline found for candidate asset(s)".to_string());
            missing_evidence
                .push("No vector master or approval source recorded in knowledge base".to_string());
            if linked_projects.is_empty() {
                missing_evidence.push("No authoritative project or brand ownership link recorded for candidate asset(s)".to_string());
            }
            "missing"
        } else if linked_projects.len() > 1 {
            "ambiguous"
        } else {
            "ready"
        }
    } else {
        // General knowledge query: retrieved context is useful, but it does
        // not establish task completeness or authorization.
        if linked_projects.len() > 1 {
            "ambiguous"
        } else {
            "retrieved"
        }
    };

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

    if is_evidence_view {
        // The evidence view shows raw journal history (the source of truth),
        // loaded on demand: a context query on the persistent path never
        // pays for it, and the loader caches against the journal's state.
        let events: Vec<Value> = crate::session_retention::load_journal_events_cached(root)
            .map_err(|e| e.to_string())?;
        let items: Vec<Value> = selected
            .into_iter()
            .map(|(id, score, why)| {
                let node = &nodes_src
                    .get(&id)
                    .expect("selected id missing from its own graph");
                let label = shown_label
                    .get(&id)
                    .map(String::as_str)
                    .unwrap_or_else(|| node_text(node, "label"));
                let kind = node_kind(node);
                let status = candidate_status_map
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| "unknown".to_string());
                let history: Vec<Value> = events
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| {
                        (e["op"] == "node.upsert" && node_text(&e["payload"], "id") == id)
                            || (matches!(
                                e["op"].as_str(),
                                Some("edge.assert") | Some("edge.retract")
                            ) && (node_text(&e["payload"], "from") == id
                                || node_text(&e["payload"], "to") == id))
                    })
                    .map(|(i, e)| {
                        json!({
                            "line": i + 1,
                            "event": e["id"],
                            "at": e["observed_utc"],
                            "op": e["op"],
                            "payload": e["payload"],
                        })
                    })
                    .collect();

                json!({
                    "id": id,
                    "kind": kind,
                    "label": label,
                    "score": score,
                    "status": status,
                    "why": why,
                    "node": node,
                    "node_sha256": crate::ids::sha256_hex(node.to_string().as_bytes()),
                    "history": history,
                })
            })
            .collect();
        out["candidates"] = Value::Array(items);
    } else {
        out["fields"] = json!(["id", "kind", "label", "score", "status", "why"]);
        let rows: Vec<Value> = selected
            .into_iter()
            .map(|(id, score, why)| {
                let node = &nodes_src
                    .get(&id)
                    .expect("selected id missing from its own graph");
                let label = shown_label
                    .get(&id)
                    .map(String::as_str)
                    .unwrap_or_else(|| node_text(node, "label"));
                let kind = node_kind(node);
                let status = candidate_status_map
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| "unknown".to_string());
                json!([id, kind, clip_label(label), score, status, why])
            })
            .collect();
        out["rows"] = Value::Array(rows);
    }

    if let Some(budget) = options.budget {
        fit_to_budget(&mut out, budget, options.offset);
    }
    Ok(out)
}
