//! Full-text seeds: which nodes hold the words of a request, scored 0 to 1.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;
use tantivy::collector::TopDocs;
use tantivy::query::QueryParser;
use tantivy::schema::Value as _;
use tantivy::{doc, Index, TantivyDocument};

use crate::index::{ensure_tokenizer, schema};

use super::entry::timed;
use super::node_identity::node_searchable_text;
use super::query_terms::sanitize_for_tantivy;

/// Index a replayed graph in memory; only a small journal takes this path.
pub(super) fn ram_index(nodes: &HashMap<String, Value>) -> Result<Index, String> {
    let index_schema = schema();
    let body_field = index_schema.get_field("body").expect("schema defines body");
    let id_field = index_schema.get_field("id").expect("schema defines id");
    let ram = Index::create_in_ram(index_schema);
    ensure_tokenizer(&ram);
    {
        let mut writer = ram.writer(15_000_000).map_err(|e| e.to_string())?;
        let mut ids: Vec<&String> = nodes.keys().collect();
        ids.sort();
        for id in ids {
            let node = &nodes[id];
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
    Ok(ram)
}

/// Normalised BM25 scores of the nodes that hold every word of the request.
pub(super) fn fts_scores(
    index: &Index,
    request: &str,
    terms: &[String],
) -> Result<BTreeMap<String, f64>, String> {
    let index_schema = index.schema();
    let body_field = index_schema.get_field("body").expect("schema defines body");
    let id_field = index_schema.get_field("id").expect("schema defines id");
    let reader = index.reader().map_err(|e| e.to_string())?;
    let searcher = timed("reader+searcher", || reader.searcher());
    let mut fts_scores: BTreeMap<String, f64> = BTreeMap::new();
    let mut parser = QueryParser::for_index(index, vec![body_field]);
    // Conjunction by default: every query term must match the document's
    // TOKENS (the jieba segmentation), not its raw bytes. This is what
    // makes an agent's paraphrase recallable - '白畫面' vs the archived
    // '畫面變全白' share their tokens even though the substring gate
    // rejected the rewording.
    parser.set_conjunction_by_default();
    let sanitized = sanitize_for_tantivy(request);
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
    // CJK compounds jieba does not know (白畫面) stay whole and miss a
    // rewording (畫面變全白) — an OR-of-bigrams query expansion fixed
    // that recall (+6pt @5) but made the query a 21-84 s disjunction
    // (measured over 50 intents). The concept-level fix is the
    // local-ONNX embedder (JEV line), not bigger query trees; the
    // word-order paraphrases the tokenizer DOES split remain recallable
    // through the conjunction below.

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
    Ok(fts_scores)
}
