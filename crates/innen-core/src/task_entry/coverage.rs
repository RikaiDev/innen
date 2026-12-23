//! How much of a request a node's identity fields cover.

use serde_json::Value;

use super::node_identity::node_anchor_text;

/// Score literal identity matches by how much of the meaningful request they
/// cover.  The old fixed 0.85 score made every node containing one generic
/// phrase indistinguishable across projects.
pub(super) fn identity_coverage_score(node: &Value, terms: &[&str], entity_terms: &[&str]) -> f64 {
    let fields = [
        "label",
        "name",
        "aliases",
        "alias",
        "path",
        "document_id",
        "revision_id",
    ];
    let mut matched = 0usize;
    let mut weighted = 0.0;
    for term in terms {
        let t = term.to_lowercase();
        let mut best: f64 = 0.0;
        for key in fields {
            let hit = match node.get(key) {
                Some(Value::String(s)) => s.to_lowercase().contains(&t),
                Some(Value::Array(a)) => a
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|s| s.to_lowercase().contains(&t)),
                _ => false,
            };
            if hit {
                best = best.max(if key == "label" || key == "name" {
                    1.0
                } else {
                    0.8
                });
            }
        }
        if best > 0.0 {
            matched += 1;
            weighted += best;
        }
    }
    if terms.is_empty() {
        return 0.0;
    }
    let coverage = weighted / terms.len() as f64;
    let anchor = if entity_terms
        .iter()
        .any(|t| node_anchor_text(node).to_lowercase().contains(t))
    {
        0.2
    } else {
        0.0
    };
    (0.5 + 0.5 * coverage + anchor).min(1.0) * (matched as f64 / terms.len() as f64).sqrt()
}

/// `identity_coverage_score` over the sidecar: the same per-field weights
/// (label/name 1.0, others 0.8), the same anchor bonus, with array fields
/// split back into elements so per-element matching is preserved exactly.
pub(super) fn identity_coverage_score_line(
    line: &crate::index::IdentityLine,
    terms: &[&str],
    entity_terms: &[&str],
) -> f64 {
    let mut matched = 0usize;
    let mut weighted = 0.0;
    for term in terms {
        let t = term.to_lowercase();
        let mut best: f64 = 0.0;
        for (key, hit) in [
            ("label", line.label.contains(&t)),
            ("name", line.name.contains(&t)),
            (
                "aliases",
                line.aliases.iter().any(|element| element.contains(&t)),
            ),
            ("alias", line.alias.contains(&t)),
            ("path", line.path.contains(&t)),
            ("document_id", line.document_id.contains(&t)),
            ("revision_id", line.revision_id.contains(&t)),
        ] {
            if hit {
                best = best.max(if key == "label" || key == "name" {
                    1.0
                } else {
                    0.8
                });
            }
        }
        if best > 0.0 {
            matched += 1;
            weighted += best;
        }
    }
    if terms.is_empty() {
        return 0.0;
    }
    let coverage = weighted / terms.len() as f64;
    let anchor = if entity_terms.iter().any(|t| line.anchor.contains(t)) {
        0.2
    } else {
        0.0
    };
    (0.5 + 0.5 * coverage + anchor).min(1.0) * (matched as f64 / terms.len() as f64).sqrt()
}
