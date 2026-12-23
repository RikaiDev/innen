//! Resume a conversation whose native transcript was purged.
//!
//! The journal's exchange nodes are what survives a purge. This rebuilds a
//! bounded working context from them, so a session stays resumable after its
//! native bytes are gone. No model call and no second archive.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use super::super::ReadError;
use crate::harvest::exchanges::{is_noise_intent, CLOSING_EXCHANGES};

/// Characters of dialogue one resume may return. Reading it back is a cost
/// every new session pays, so it is bounded however long the original was.
const CONTEXT_BUDGET_CHARS: usize = 24_000;
/// An earlier turn contributes what the user said, and how the answer opened.
const EARLIER_USER_CHARS: usize = 300;
const EARLIER_ASSISTANT_CHARS: usize = 200;
const PROJECT_CANDIDATES: usize = 5;

#[derive(Debug, Serialize)]
pub struct ArchivedTurn {
    pub line: i64,
    pub user: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub assistant: String,
}

#[derive(Debug, Serialize)]
pub struct ArchivedBrief {
    pub status: &'static str,
    pub session_id: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    pub turns_total: usize,
    /// Turns between the opening and the kept ones that the budget left out.
    pub turns_omitted: usize,
    pub turns: Vec<ArchivedTurn>,
}

#[derive(Debug, Serialize)]
pub struct ArchivedCandidate {
    pub id: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    pub turns: usize,
    pub last_user: String,
}

fn journal_lines(
    root: &Path,
    mut visit: impl FnMut(&[u8]) -> Result<(), ReadError>,
) -> Result<(), ReadError> {
    let path = root.join(".innen").join("journal.jsonl");
    let fail = |error: std::io::Error| ReadError(format!("{}: {error}", path.display()));
    let mut reader = BufReader::with_capacity(1 << 20, File::open(&path).map_err(fail)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).map_err(fail)? == 0 {
            return Ok(());
        }
        visit(&line)?;
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    memchr::memmem::find(haystack, needle).is_some()
}

/// The node payload of a journal line, when it is a node write.
fn node(line: &[u8]) -> Option<Value> {
    let mut event: Value = serde_json::from_slice(line).ok()?;
    (event["op"] == "node.upsert").then(|| event["payload"].take())
}

fn text<'a>(node: &'a Value, key: &str) -> &'a str {
    node[key].as_str().unwrap_or("").trim()
}

/// `exchange:<source>:<session>:<line>`; session ids carry no colon.
fn exchange_key(id: &str) -> Option<(&str, &str, i64)> {
    let mut parts = id.strip_prefix("exchange:")?.splitn(3, ':');
    let (source, session, line) = (parts.next()?, parts.next()?, parts.next()?);
    Some((source, session, line.parse().ok()?))
}

fn clip(s: &str, cap: usize) -> String {
    if s.chars().count() <= cap {
        return s.to_string();
    }
    let mut out: String = s.chars().take(cap).collect();
    out.push('…');
    out
}

/// Rebuild the working context of a purged session. `None` means the journal
/// holds no usable turn for it.
pub fn archived_brief(
    root: &Path,
    source: &str,
    id: &str,
) -> Result<Option<ArchivedBrief>, ReadError> {
    let mut turns: BTreeMap<i64, ArchivedTurn> = BTreeMap::new();
    // Turns kept although they read as harness text: nothing else was said.
    let mut openings = std::collections::BTreeSet::new();
    let mut found_source = String::new();
    let (mut project, mut modified) = (None, None);
    let needle = id.as_bytes();
    journal_lines(root, |line| {
        if !contains(line, needle) {
            return Ok(());
        }
        let Some(node) = node(line) else {
            return Ok(());
        };
        let node_id = text(&node, "id");
        if let Some((node_source, session, at)) = exchange_key(node_id) {
            if session != id || (source != "auto" && source != node_source) {
                return Ok(());
            }
            if text(&node, "label") == "[noise]" {
                turns.remove(&at);
                return Ok(());
            }
            if !found_source.is_empty() && found_source != node_source {
                return Err(ReadError(format!(
                    "ambiguous conversation: {id}; select --source from: {found_source}, {node_source}"
                )));
            }
            found_source = node_source.to_string();
            let turn = turns.entry(at).or_insert_with(|| ArchivedTurn {
                line: at,
                user: String::new(),
                assistant: String::new(),
            });
            // Older journals hold two writes per turn: one with the answer
            // under `body`, one with only its first line under `response`.
            // Keep the fuller value of each.
            openings.extend((node["opening"] == true).then_some(at));
            let user = text(&node, "intent");
            if user.len() > turn.user.len() {
                turn.user = user.to_string();
            }
            for key in ["body", "response"] {
                let answer = text(&node, key);
                if answer.len() > turn.assistant.len() {
                    turn.assistant = answer.to_string();
                }
            }
        } else if node["type"] == "Conversation" && node_id.ends_with(id) {
            project = node["project"]
                .as_str()
                .map(str::to_string)
                .or(project.take());
            modified = node["modified"]
                .as_str()
                .map(str::to_string)
                .or(modified.take());
        }
        Ok(())
    })?;
    // Journals written before a noise rule existed still hold those turns.
    turns.retain(|at, turn| {
        !turn.user.is_empty() && (openings.contains(at) || !is_noise_intent(&turn.user))
    });
    if turns.is_empty() {
        return Ok(None);
    }
    let turns_total = turns.len();
    let turns = bounded(turns.into_values().collect());
    Ok(Some(ArchivedBrief {
        status: "archived",
        session_id: id.to_string(),
        source: found_source,
        project,
        modified,
        turns_total,
        turns_omitted: turns_total - turns.len(),
        turns,
    }))
}

/// Closing turns whole, the opening request, then earlier turns newest first
/// until the budget is spent.
fn bounded(turns: Vec<ArchivedTurn>) -> Vec<ArchivedTurn> {
    let size = |turn: &ArchivedTurn| turn.user.chars().count() + turn.assistant.chars().count();
    let closing_from = turns.len().saturating_sub(CLOSING_EXCHANGES);
    let mut earlier = turns;
    let mut kept = earlier.split_off(closing_from);
    let mut used: usize = kept.iter().map(size).sum();
    let mut earlier: Vec<ArchivedTurn> = earlier
        .into_iter()
        .map(|turn| ArchivedTurn {
            line: turn.line,
            user: clip(&turn.user, EARLIER_USER_CHARS),
            assistant: clip(&turn.assistant, EARLIER_ASSISTANT_CHARS),
        })
        .collect();
    if !earlier.is_empty() {
        let opening = earlier.remove(0);
        used += size(&opening);
        kept.push(opening);
    }
    for turn in earlier.into_iter().rev() {
        used += size(&turn);
        if used > CONTEXT_BUDGET_CHARS {
            break;
        }
        kept.push(turn);
    }
    kept.sort_by_key(|turn| turn.line);
    kept
}

/// Dash-encoded project directories cannot tell `-` from `/`, and older
/// journals recorded the wrong guess, so the two compare as equal.
fn project_key(project: &str) -> String {
    project
        .strip_prefix("/private")
        .unwrap_or(project)
        .trim_end_matches('/')
        .replace('/', "-")
}

/// Purged conversations of one project, newest first. Single-turn sessions are
/// left out: they are dispatched runs, not work to pick up again.
pub fn archived_candidates(
    root: &Path,
    project: &Path,
) -> Result<Vec<ArchivedCandidate>, ReadError> {
    let canonical: PathBuf = project
        .canonicalize()
        .unwrap_or_else(|_| project.to_path_buf());
    let wanted = project_key(&canonical.to_string_lossy());
    let mut sessions: HashMap<String, Option<String>> = HashMap::new();
    let mut seen: HashMap<String, BTreeMap<i64, String>> = HashMap::new();
    journal_lines(root, |line| {
        let head = &line[..line.len().min(400)];
        if contains(head, b"\"exchange:") || contains(line, b"\"id\":\"exchange:") {
            let Some(node) = node(line) else {
                return Ok(());
            };
            if let Some((source, session, at)) = exchange_key(text(&node, "id")) {
                let user = text(&node, "intent");
                if !user.is_empty() && !is_noise_intent(user) {
                    seen.entry(format!("{source}:{session}"))
                        .or_default()
                        .insert(at, clip(user, 160));
                }
            }
        } else if contains(line, b"\"id\":\"conversation:") {
            let Some(node) = node(line) else {
                return Ok(());
            };
            let matches = node["project"]
                .as_str()
                .is_some_and(|project| project_key(project) == wanted);
            if matches {
                if let Some(key) = text(&node, "id").strip_prefix("conversation:") {
                    sessions.insert(
                        key.to_string(),
                        node["modified"].as_str().map(|at| at.replacen(' ', "T", 1)),
                    );
                }
            }
        }
        Ok(())
    })?;
    let mut candidates: Vec<ArchivedCandidate> = sessions
        .into_iter()
        .filter_map(|(key, modified)| {
            let turns = seen.remove(&key).filter(|turns| turns.len() > 1)?;
            let (source, id) = key.split_once(':')?;
            Some(ArchivedCandidate {
                id: id.to_string(),
                source: source.to_string(),
                modified,
                turns: turns.len(),
                last_user: turns.into_values().next_back()?,
            })
        })
        .collect();
    candidates.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.id.cmp(&b.id)));
    candidates.truncate(PROJECT_CANDIDATES);
    Ok(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Journal;
    use serde_json::json;

    fn journal(turns: usize, project: &str) -> tempfile::TempDir {
        let kb = tempfile::tempdir().unwrap();
        let journal = Journal::open(kb.path()).unwrap();
        journal
            .append(
                "node.upsert",
                &json!({"id":"conversation:claude:abc-1","type":"Conversation","label":"s",
                        "project":project,"modified":"2030-01-01T00:00:00Z"}),
            )
            .unwrap();
        for turn in 1..=turns {
            journal
                .append(
                    "node.upsert",
                    &json!({"id":format!("exchange:claude:abc-1:{turn}"),"type":"exchange","label":"q",
                            "intent":format!("request {turn}"),
                            "body":format!("{}end {turn}", "z".repeat(3000)),"session_id":"abc-1"}),
                )
                .unwrap();
        }
        kb
    }

    #[test]
    fn a_purged_session_resumes_with_its_goal_and_closing_turns_within_budget() {
        let kb = journal(200, "/work/app");
        let brief = archived_brief(kb.path(), "auto", "abc-1").unwrap().unwrap();
        assert_eq!(brief.source, "claude");
        assert_eq!(brief.turns_total, 200);
        assert_eq!(brief.turns.first().unwrap().user, "request 1");
        let last = brief.turns.last().unwrap();
        assert_eq!(last.user, "request 200");
        assert!(
            last.assistant.ends_with("end 200"),
            "closing answers stay whole"
        );
        let size: usize = brief
            .turns
            .iter()
            .map(|turn| turn.user.chars().count() + turn.assistant.chars().count())
            .sum();
        assert!(size <= CONTEXT_BUDGET_CHARS, "{size}");
        assert_eq!(brief.turns_omitted, 200 - brief.turns.len());
        assert!(brief.turns_omitted > 0);
    }

    #[test]
    fn a_first_line_rewrite_does_not_replace_the_fuller_answer() {
        let kb = journal(1, "/work/app");
        Journal::open(kb.path())
            .unwrap()
            .append(
                "node.upsert",
                &json!({"id":"exchange:claude:abc-1:1","type":"Exchange","label":"x",
                        "intent":"request 1","response":"zzz"}),
            )
            .unwrap();
        let brief = archived_brief(kb.path(), "claude", "abc-1")
            .unwrap()
            .unwrap();
        assert!(brief.turns[0].assistant.ends_with("end 1"));
    }

    #[test]
    fn an_unknown_session_is_none() {
        let kb = journal(1, "/work/app");
        assert!(archived_brief(kb.path(), "auto", "missing")
            .unwrap()
            .is_none());
        assert!(archived_brief(kb.path(), "codex", "abc-1")
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_project_lists_its_purged_conversations_despite_dash_ambiguity() {
        let kb = journal(3, "/work/my/app");
        let found = archived_candidates(kb.path(), Path::new("/work/my-app")).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "abc-1");
        assert_eq!(found[0].last_user, "request 3");
        assert!(archived_candidates(kb.path(), Path::new("/work/other"))
            .unwrap()
            .is_empty());
    }
}
