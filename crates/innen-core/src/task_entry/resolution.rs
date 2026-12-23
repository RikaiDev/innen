//! What the findings amount to: the resolution, and what is still missing.

use super::fallback::FALLBACK_CANDIDATE_LIMIT;

pub(super) struct Findings<'a> {
    pub matched: bool,
    /// Only per-term matches: the whole request matched nothing.
    pub partial: bool,
    pub fallback_truncated: bool,
    pub unmatched_terms: &'a [String],
    pub is_asset_edit: bool,
    /// Approved baseline candidates; exactly one is a baseline.
    pub approved: usize,
    pub projects: usize,
}

impl Findings<'_> {
    pub(super) fn resolve(&self, missing_evidence: &mut Vec<String>) -> &'static str {
        if !self.matched {
            missing_evidence.push(
                "No matching entities or assets found in knowledge base for query".to_string(),
            );
            "missing"
        } else if self.partial {
            missing_evidence.push(format!(
                "The whole request matched nothing; showing per-term matches{}{}",
                if self.fallback_truncated {
                    format!(" (best {FALLBACK_CANDIDATE_LIMIT} only)")
                } else {
                    String::new()
                },
                if self.unmatched_terms.is_empty() {
                    String::new()
                } else {
                    format!(". No match for: {}", self.unmatched_terms.join(", "))
                }
            ));
            "partial"
        } else if self.is_asset_edit {
            // Asset-edit intent: require editable vector baseline and authority
            if self.approved > 1 {
                missing_evidence.push(
                    "Multiple approved baseline candidates found; selection is ambiguous"
                        .to_string(),
                );
                "ambiguous"
            } else if self.approved == 0 {
                missing_evidence
                    .push("No approved editable baseline found for candidate asset(s)".to_string());
                missing_evidence.push(
                    "No vector master or approval source recorded in knowledge base".to_string(),
                );
                if self.projects == 0 {
                    missing_evidence.push("No authoritative project or brand ownership link recorded for candidate asset(s)".to_string());
                }
                "missing"
            } else if self.projects > 1 {
                "ambiguous"
            } else {
                "ready"
            }
        } else {
            // General knowledge query: retrieved context is useful, but it does
            // not establish task completeness or authorization.
            if self.projects > 1 {
                "ambiguous"
            } else {
                "retrieved"
            }
        }
    }
}
