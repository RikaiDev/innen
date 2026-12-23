//! Exchange-node backfill: the recall bridge from an agent's question to the
//! archived conversation.
//!
//! The layered archive preserves every user intent (the L1 pages carry them
//! verbatim, with line numbers), but the graph nodes for a session carried
//! only its id — so an agent asking "那個 PWA 白畫面的問題" could not recall
//! the session at all (measured 2026-12-08: the real intent returned 1/7
//! term matches on unrelated nodes). The exchange node is the bridge: one
//! node per user intent, carrying the intent verbatim, the assistant's
//! conclusion, and a pointer to the L1 page — `node_searchable_text`
//! already indexes `intent`, so the retrieval side needs no change.

use serde_json::{json, Value};

mod backfill;

pub use backfill::{backfill, ExchangeReport};

/// The intent is the recall key; 2,000 chars is far beyond any phrasing an
/// agent would query with, and caps the pasted-payload user messages (one
/// archived session had 5 MB "user" records).
const INTENT_CAP_CHARS: usize = 2000;
/// The node is what a later session resumes from, so it must stand on its own:
/// the native transcript is purged and nothing else is promised to survive.
/// Earlier answers are bounded; the closing ones carry the state and the next
/// step, so they keep far more.
const RESPONSE_CAP_CHARS: usize = 1500;
const CLOSING_RESPONSE_CAP_CHARS: usize = 6000;
/// How many final exchanges count as closing.
pub(crate) const CLOSING_EXCHANGES: usize = 5;
const LABEL_CAP_CHARS: usize = 80;

struct Exchange {
    /// The only prompt of a session that otherwise reads as harness text.
    opening: bool,
    intent: String,
    intent_line: i64,
    /// Every answer text of the turn, in order; the last is its conclusion.
    answers: Vec<String>,
    line_start: i64,
    line_end: i64,
    records: usize,
}

/// Harness/system boilerplate that lands in the transcript as a "user"
/// record but is not a human intent. Journaling these as exchange nodes
/// polluted the recall index (measured: 8 of 16 recall failures were such
/// records - local-command caveats, codex internal context, subagent
/// system prompts, background-task notifications, bare continuation
/// commands).
pub(crate) fn is_noise_intent(content: &str) -> bool {
    let trimmed = content.trim();
    let lower_prefix = trimmed.get(..80).unwrap_or(trimmed).to_lowercase();
    const HARNESS_TAGS: [&str; 10] = [
        "<local-command-caveat>",
        "<local-command-stdout>",
        "<command-name>",
        "<command-message>",
        "<bash-stdout>",
        "<codex_internal_context",
        "<background-task-finished>",
        "<system-reminder>",
        "<task-notification>",
        "<user-memory-input>",
    ];
    if HARNESS_TAGS.iter().any(|tag| lower_prefix.starts_with(tag)) {
        return true;
    }
    // Subagent/system prompts open with an identity assignment.
    if lower_prefix.starts_with("you are a ") || lower_prefix.starts_with("you are an ") {
        return true;
    }
    // Turns the harness injects to keep a run going, or relays from a peer.
    if lower_prefix.starts_with("[compaction]")
        || lower_prefix.starts_with("continue the objective. report real progress")
        || lower_prefix.starts_with("another claude session sent a message")
        || lower_prefix.starts_with("[image: original ")
    {
        return true;
    }
    // Bare continuation commands: no recallable content.
    let bare = trimmed.to_lowercase();
    matches!(
        bare.as_str(),
        "go on"
            | "繼續"
            | "continue"
            | "keep going"
            | "next"
            | "ok"
            | "ok continue"
            | "繼續吧"
            | "請繼續"
            | "continue if you have next steps, or stop"
            | "tool loaded."
            | "[request interrupted by user]"
            | "[request interrupted by user for tool use]"
    )
}

fn cap(s: &str, cap: usize) -> String {
    if s.chars().count() <= cap {
        s.to_string()
    } else {
        s.chars().take(cap).collect()
    }
}

/// Bound a text by dropping its middle. An answer opens with the verdict and
/// closes with the state and the next step; a head-only cut loses exactly the
/// part a resuming session needs.
fn cap_middle(s: &str, cap: usize) -> String {
    let total = s.chars().count();
    if total <= cap {
        return s.to_string();
    }
    let head = cap / 2;
    let tail = cap - head;
    let start: String = s.chars().take(head).collect();
    let end: String = s.chars().skip(total - tail).collect();
    format!("{start}\n[… {} chars omitted …]\n{end}", total - cap)
}

/// Drop the part wrappers some stores project into assistant text. Each is one
/// physical line (`[step-start] {…}`, `[reasoning sha256=…] {…}`), and left in
/// place they consume the whole budget before the answer begins.
fn strip_part_wrappers(content: &str) -> String {
    const PARTS: [&str; 5] = [
        "step-start",
        "step-finish",
        "reasoning",
        "tool",
        "compaction",
    ];
    let is_wrapper = |line: &str| {
        line.strip_prefix('[').is_some_and(|rest| {
            PARTS.iter().any(|part| {
                rest.strip_prefix(part).is_some_and(|after| {
                    after.starts_with("] {")
                        || (after.starts_with(" sha256=") && after.contains("] {"))
                })
            })
        })
    };
    content
        .lines()
        .filter(|line| !is_wrapper(line))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// Fold a page's records into exchanges: a user record opens one, the
/// following assistant/tool records belong to it.
///
/// A session whose every prompt reads as harness text still has to resume, so
/// its opening prompt then counts as the one intent.
fn exchanges_from_records(records: Vec<(i64, String, String)>) -> Vec<Exchange> {
    let mut ordered = records;
    ordered.sort_by_key(|(line, _, _)| *line);
    let exchanges = fold_exchanges(&ordered, None);
    if !exchanges.is_empty() {
        return exchanges;
    }
    let opening = ordered
        .iter()
        .find(|(_, role, content)| role == "user" && !content.trim().is_empty())
        .map(|(line, _, _)| *line);
    match opening {
        Some(line) => fold_exchanges(&ordered, Some(line)),
        None => Vec::new(),
    }
}

/// Whether anything of these records would survive as a resumable turn.
pub(crate) fn has_exchange(records: &[(i64, String, String)]) -> bool {
    !exchanges_from_records(records.to_vec()).is_empty()
}

fn fold_exchanges(records: &[(i64, String, String)], opening: Option<i64>) -> Vec<Exchange> {
    let mut exchanges: Vec<Exchange> = Vec::new();
    for (line, role, content) in records {
        let line = *line;
        if role == "user" {
            if is_noise_intent(content) && opening != Some(line) {
                // A harness record is a boundary, not an intent: it closes
                // the current exchange and swallows its own answer.
                continue;
            }
            if let Some(open) = exchanges.last_mut() {
                if open.intent.is_empty() {
                    exchanges.pop(); // never opened with an intent: drop
                }
            }
            exchanges.push(Exchange {
                opening: opening == Some(line),
                intent: content.clone(),
                intent_line: line,
                answers: Vec::new(),
                line_start: line,
                line_end: line,
                records: 1,
            });
            continue;
        }
        let Some(open) = exchanges.last_mut() else {
            continue; // assistant/tool records before any user intent
        };
        open.records += 1;
        open.line_end = line;
        if role == "assistant" {
            let answer = strip_part_wrappers(content);
            // Some transcripts repeat a text on every part of one message.
            if !answer.is_empty() && open.answers.last() != Some(&answer) {
                open.answers.push(answer);
            }
        }
    }
    exchanges.retain(|exchange| !exchange.intent.trim().is_empty());
    exchanges
}

/// The shared journaling core: one exchange node per user intent, plus a
/// `belongs_to` edge back to the session's conversation node. The sweep
/// calls it with the in-memory layered records at compaction time (new
/// sessions get their recall bridge immediately); the backfill reads the
/// existing L1 pages into the same shape. Deterministic payloads (no
/// timestamps) make re-runs converge to the same event ids.
pub fn journal_exchanges(
    append: &mut dyn FnMut(&str, &Value) -> Result<(), String>,
    source: &str,
    session_id: &str,
    records: &[(i64, String, String)],
    page_pointer: &str,
) -> Result<(u64, u64), String> {
    let conversation_id = format!("conversation:{source}:{session_id}");
    let mut exchanges_journaled = 0u64;
    let mut edges_journaled = 0u64;
    let exchanges = exchanges_from_records(records.to_vec());
    let closing_from = exchanges.len().saturating_sub(CLOSING_EXCHANGES);
    for (position, exchange) in exchanges.into_iter().enumerate() {
        let intent = cap_middle(&exchange.intent, INTENT_CAP_CHARS);
        // A closing turn may be a long autonomous run whose findings sit in the
        // notes before the last one, so it keeps all of them.
        let response = if position >= closing_from {
            cap_middle(&exchange.answers.join("\n\n"), CLOSING_RESPONSE_CAP_CHARS)
        } else {
            let conclusion = exchange.answers.last().map_or("", String::as_str);
            cap_middle(conclusion, RESPONSE_CAP_CHARS)
        };
        let node_id = format!("exchange:{source}:{session_id}:{}", exchange.intent_line);
        let mut payload = json!({
            "id": node_id,
            "type": "exchange",
            "label": cap(&intent, LABEL_CAP_CHARS),
            "intent": intent,
            "body": response,
            "path": page_pointer,
            "session_id": session_id,
            "source": source,
            "line_start": exchange.line_start,
            "line_end": exchange.line_end,
            "records": exchange.records,
        });
        if exchange.opening {
            payload["opening"] = json!(true);
        }
        append("node.upsert", &payload)?;
        exchanges_journaled += 1;
        let edge = json!({
            "from": node_id,
            "type": "belongs_to",
            "to": conversation_id,
        });
        append("edge.assert", &edge)?;
        edges_journaled += 1;
    }
    Ok((exchanges_journaled, edges_journaled))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn journaled(records: &[(i64, &str, &str)]) -> Vec<Value> {
        let records: Vec<(i64, String, String)> = records
            .iter()
            .map(|(line, role, content)| (*line, role.to_string(), content.to_string()))
            .collect();
        let mut nodes = Vec::new();
        journal_exchanges(
            &mut |op, payload| {
                if op == "node.upsert" {
                    nodes.push(payload.clone());
                }
                Ok(())
            },
            "opencode",
            "ses_test",
            &records,
            "page.jsonl",
        )
        .unwrap();
        nodes
    }

    #[test]
    fn a_long_closing_answer_keeps_its_next_step() {
        let answer = format!("VERDICT {} NEXT STEP: run the check", "x".repeat(20_000));
        let nodes = journaled(&[(1, "user", "fix it"), (2, "assistant", &answer)]);
        let body = nodes[0]["body"].as_str().unwrap();
        assert!(body.starts_with("VERDICT"));
        assert!(body.ends_with("NEXT STEP: run the check"));
        assert!(body.chars().count() < CLOSING_RESPONSE_CAP_CHARS + 60);
    }

    #[test]
    fn earlier_answers_are_bounded_tighter_than_closing_ones() {
        let answer = "y".repeat(20_000);
        let mut records = Vec::new();
        for turn in 0..7i64 {
            records.push((turn * 2 + 1, "user", "question"));
            records.push((turn * 2 + 2, "assistant", answer.as_str()));
        }
        let nodes = journaled(&records);
        let size = |index: usize| nodes[index]["body"].as_str().unwrap().chars().count();
        assert!(size(1) < 1_600);
        assert!(size(2) > 5_900);
        assert!(size(6) > 5_900);
    }

    #[test]
    fn part_wrappers_do_not_displace_the_answer() {
        let answer = "[step-start] {\"type\":\"step-start\"}\n[reasoning sha256=ab bytes=9] {\"text\":\"t\"}\nDone: a.rs\n[step-finish] {\"cost\":0}";
        let nodes = journaled(&[
            (1, "user", "do it"),
            (2, "assistant", answer),
            (3, "assistant", "[tool] {\"tool\":\"bash\"}"),
        ]);
        assert_eq!(nodes[0]["body"], "Done: a.rs");
    }

    #[test]
    fn a_closing_turn_keeps_its_findings_and_harness_turns_do_not_split_it() {
        let nodes = journaled(&[
            (0, "user", "<command-name>/login</command-name>"),
            (
                0,
                "user",
                "<local-command-stdout>Login successful</local-command-stdout>",
            ),
            (1, "user", "publish it"),
            (2, "assistant", "Cause: two tests share a lock"),
            (2, "assistant", "Cause: two tests share a lock"),
            (3, "user", "Tool loaded."),
            (4, "assistant", "Next: release again"),
        ]);
        assert_eq!(nodes.len(), 1);
        assert_eq!(
            nodes[0]["body"],
            "Cause: two tests share a lock\n\nNext: release again"
        );
    }

    #[test]
    fn ordinary_bracketed_text_is_kept() {
        let nodes = journaled(&[
            (1, "user", "q"),
            (2, "assistant", "[tool] is a label\n[reasoning]"),
        ]);
        assert_eq!(nodes[0]["body"], "[tool] is a label\n[reasoning]");
    }
}
