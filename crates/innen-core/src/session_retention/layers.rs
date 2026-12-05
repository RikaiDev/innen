//! Meaning-preserving layered compaction (owner contract 2026-12-05, #1).
//!
//! The archive's object is the session's meaning, not its bytes. Native
//! conversations are large and mostly noise: tool output bodies, echoed file
//! contents, repeated build logs. What must survive is the session's meaning
//! — the user's intent verbatim, the assistant's reasoning verbatim, and the
//! tool actions as verifiable evidence digests. Giant sessions additionally
//! carry an AI-distilled brief produced by a configurable external command
//! (the engine holds no keys and no client; the owner's AI stack plugs in).
//!
//! Layers:
//! - L1 intent: every user message, verbatim.
//! - L2 reasoning: every assistant text message, verbatim.
//! - L3 action: every tool call as a digest — tool, exit, output sha256,
//!   head and tail bytes. The dropped body is either ephemeral noise or
//!   derivable from the repository; the hash keeps it auditable.
//! - L0 meaning: the distilled brief for giant sessions (native bytes at or
//!   above [`DISTILL_NATIVE_THRESHOLD_BYTES`]), citing the source lines it
//!   distilled from so it can be audited against this archive.
//!
//! The page is packed with the reversible grammar factoring
//! (`innen.rows.v1` / `innen.strings.v1` + the embedded decode guide), so an
//! AI reads the archive losslessly and no occurrence is dropped silently.

use super::*;
use crate::conversation::compact::{encode, with_guide};
use crate::conversation::{Page, Record};
use std::io::Write;
use std::time::Duration;

/// Native bytes at or above this threshold make a session eligible for the
/// distilled brief. Smaller sessions keep every word verbatim, which is both
/// cheap and loss-free, so the AI spend concentrates where the noise is.
pub(super) const DISTILL_NATIVE_THRESHOLD_BYTES: u64 = 5_000_000;
/// The environment variable holding the distillation command. The command
/// receives the distillation input on stdin and writes the brief to stdout.
pub(super) const DISTILL_COMMAND_ENV: &str = "INNEN_DISTILL_COMMAND";
/// The distillation command must finish within this budget; a hung command
/// must not hang the sweep. On timeout the session is archived without a
/// brief — layered evidence still covers every message.
const DISTILL_TIMEOUT: Duration = Duration::from_secs(300);
const DIGEST_HEAD_BYTES: usize = 240;
const DIGEST_TAIL_BYTES: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Layer {
    Intent,
    Reasoning,
    Action,
}

impl Layer {
    fn as_str(self) -> &'static str {
        match self {
            Layer::Intent => "intent",
            Layer::Reasoning => "reasoning",
            Layer::Action => "action",
        }
    }
}

#[derive(Debug)]
pub(super) struct LayeredRecord {
    pub line: usize,
    pub layer: Layer,
    pub event: Value,
}

/// Per-line accounting: every covered source line and the layer that covers
/// it. The coverage gate reconciles this against the native store so a
/// message can only be dropped by an explicit, accounted decision.
#[derive(Debug, Default)]
pub(super) struct Accounting {
    pub covered: Vec<(usize, &'static str)>,
    pub user_lines: usize,
}

#[derive(Debug, Default)]
pub(super) struct Layered {
    pub records: Vec<LayeredRecord>,
    pub accounting: Accounting,
}

/// Classify one streamed dialogue event and fold it into the layers. Returns
/// the covered line, or None for events that carry no content at all.
pub(super) fn fold(
    layered: &mut Layered,
    line: usize,
    role: &str,
    content: &str,
    tool: Option<&str>,
) {
    if content.trim().is_empty() {
        return;
    }
    let (layer, event) = match role {
        "user" => (Layer::Intent, json!({"role": "user", "content": content})),
        "assistant" => (
            Layer::Reasoning,
            json!({"role": "assistant", "content": content}),
        ),
        _ => {
            let digest = action_digest(content);
            let mut event = json!({
                "role": "action-digest",
                "sha256": digest.0,
                "bytes": digest.1,
                "head": digest.2,
            });
            if let Some(tail) = digest.3 {
                event["tail"] = json!(tail);
            }
            if let Some(tool) = tool {
                event["tool"] = json!(tool);
            }
            (Layer::Action, event)
        }
    };
    layered.accounting.covered.push((line, layer.as_str()));
    if role == "user" {
        layered.accounting.user_lines += 1;
    }
    layered.records.push(LayeredRecord { line, layer, event });
}

/// The evidence digest of a dropped tool-output body: sha256 of the full
/// content plus head and tail excerpts, so the dropped bytes stay auditable.
fn action_digest(content: &str) -> (String, usize, String, Option<String>) {
    let bytes = content.len();
    let sha256 = crate::ids::sha256_hex(content.as_bytes());
    let head: String = content.chars().take(DIGEST_HEAD_BYTES).collect();
    let tail: Option<String> = if bytes > DIGEST_HEAD_BYTES + DIGEST_TAIL_BYTES {
        Some(
            content
                .chars()
                .rev()
                .take(DIGEST_TAIL_BYTES)
                .collect::<String>()
                .chars()
                .rev()
                .collect(),
        )
    } else {
        None
    };
    (sha256, bytes, head, tail)
}

/// The distillation input document: everything the brief is allowed to know,
/// with source-line citations baked in so the brief can cite audibly.
pub(super) fn build_distill_input(
    session_id: &str,
    source: &str,
    records: &[LayeredRecord],
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Session {session_id} ({source}) — distillation input\n\n\
         Distill this session's MEANING: intent, decisions made (with reasons), \
         outcomes, and open threads. Cite the source line of every claim as \
         [line N]; N must be a line present below. Be concise: the brief is \
         the first thing a future agent reads.\n\n"
    ));
    let mut current: Option<Layer> = None;
    for record in records {
        if current != Some(record.layer) {
            current = Some(record.layer);
            out.push_str(match record.layer {
                Layer::Intent => "\n## User messages (verbatim)\n",
                Layer::Reasoning => "\n## Assistant reasoning (verbatim)\n",
                Layer::Action => "\n## Tool actions (digests)\n",
            });
        }
        match record.layer {
            Layer::Action => {
                out.push_str(&format!(
                    "[line {}] {}\n",
                    record.line,
                    record.event["head"].as_str().unwrap_or("")
                ));
            }
            _ => {
                let content = record.event["content"].as_str().unwrap_or("");
                out.push_str(&format!("[line {}] {}\n", record.line, first_line(content)));
            }
        }
    }
    out
}

fn first_line(content: &str) -> &str {
    content.lines().next().unwrap_or("")
}

/// Run the configured distillation command: stdin carries the input document,
/// stdout must carry the brief. Bounded by [`DISTILL_TIMEOUT`]; on timeout or
/// failure the session is archived without a brief, never left unarchived.
pub(super) fn run_distill(input: &str) -> Result<String, String> {
    let command = std::env::var(DISTILL_COMMAND_ENV).unwrap_or_default();
    let command = command.trim();
    if command.is_empty() {
        return Err(format!("{DISTILL_COMMAND_ENV} is not set"));
    }
    let mut child = Command::new(command)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("distill command spawn: {error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let started = std::time::Instant::now();
    loop {
        match child
            .try_wait()
            .map_err(|error| format!("distill wait: {error}"))?
        {
            Some(status) => {
                let output = child
                    .wait_with_output()
                    .map_err(|error| format!("distill output: {error}"))?;
                if !status.success() {
                    return Err(format!(
                        "distill command exited {status}: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    ));
                }
                return Ok(String::from_utf8_lossy(&output.stdout).trim().to_string());
            }
            None => {
                if started.elapsed() > DISTILL_TIMEOUT {
                    let _ = child.kill();
                    return Err(format!(
                        "distill command exceeded {}s and was killed",
                        DISTILL_TIMEOUT.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// Citations in the brief must point at lines this archive actually covers;
/// a brief citing absent lines is warned about, not trusted.
pub(super) fn citation_warnings(brief: &str, covered: &[(usize, &str)]) -> Vec<String> {
    let known: std::collections::BTreeSet<usize> = covered.iter().map(|(line, _)| *line).collect();
    let mut warnings = Vec::new();
    for (offset, _) in brief.match_indices("[line ") {
        let rest = &brief[offset + "[line ".len()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(line) = digits.parse::<usize>() {
            if !known.contains(&line) {
                warnings.push(format!("brief cites absent line {line}"));
            }
        }
    }
    if !warnings.is_empty() {
        warnings.truncate(5);
    }
    warnings
}

/// Pack the layered records (plus the optional brief as the leading record)
/// into the reversible grammar page with its embedded decode guide.
pub(super) fn pack(
    session_id: &str,
    source: Source,
    source_path: &Path,
    brief: Option<&str>,
    records: &[LayeredRecord],
    warnings: &[String],
) -> Value {
    let mut page_records: Vec<Record> = Vec::new();
    if let Some(brief) = brief {
        page_records.push(Record {
            line: 0,
            event: json!({"role": "session-brief", "content": brief}),
        });
    }
    for record in records {
        page_records.push(Record {
            line: record.line,
            event: record.event.clone(),
        });
    }
    let page = Page {
        session_id: session_id.to_string(),
        source,
        source_path: source_path.to_path_buf(),
        view: "archive".into(),
        offset: 0,
        next_offset: None,
        records: page_records,
        warnings: warnings.to_vec(),
    };
    with_guide(encode(&page))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layered_with(records: &[(usize, &str, &str)]) -> Layered {
        let mut layered = Layered::default();
        for (line, role, content) in records {
            fold(&mut layered, *line, role, content, None);
        }
        layered
    }

    #[test]
    fn layers_keep_intent_and_reasoning_verbatim_and_digest_actions() {
        let tool_body = "cargo test full output ... 20000 bytes of logs";
        let layered = layered_with(&[
            (1, "user", "請看一下這個群組"),
            (2, "assistant", "找到了，雲端硬碟在這裡"),
            (3, "tool", tool_body),
        ]);
        assert_eq!(layered.records.len(), 3);
        assert_eq!(layered.records[0].layer, Layer::Intent);
        assert_eq!(layered.records[0].event["content"], "請看一下這個群組");
        assert_eq!(layered.records[1].layer, Layer::Reasoning);
        assert_eq!(layered.records[2].layer, Layer::Action);
        assert_eq!(
            layered.records[2].event["bytes"],
            tool_body.len(),
            "the tool body is digested, not kept"
        );
        assert_eq!(layered.accounting.user_lines, 1);
        assert_eq!(
            layered.accounting.covered.len(),
            3,
            "every message accounted"
        );
    }

    #[test]
    fn empty_events_are_not_accounted() {
        let layered = layered_with(&[(1, "assistant", ""), (2, "user", "real")]);
        assert_eq!(layered.accounting.covered.len(), 1);
        assert_eq!(layered.accounting.covered[0].0, 2);
    }

    #[test]
    fn the_digest_hashes_the_dropped_body() {
        let body = "x".repeat(10_000);
        let layered = layered_with(&[(1, "tool", &body)]);
        let event = &layered.records[0].event;
        let expected = crate::ids::sha256_hex(body.as_bytes());
        assert_eq!(
            event["sha256"], expected,
            "the hash identifies the dropped bytes"
        );
        assert!(event["head"].as_str().unwrap().starts_with("xxx"));
        assert!(event.get("tail").is_some());
    }

    #[test]
    fn distill_input_carries_line_citations() {
        let layered = layered_with(&[(7, "user", "決策是什麼？"), (9, "assistant", "結論如下")]);
        let input = build_distill_input("ses_x", "opencode", &layered.records);
        assert!(input.contains("[line 7] 決策是什麼？"), "{input}");
        assert!(input.contains("[line 9]"), "{input}");
        assert!(input.contains("Cite the source line"), "{input}");
    }

    #[test]
    fn citations_to_absent_lines_are_warned() {
        let layered = layered_with(&[(7, "user", "real")]);
        let warnings = citation_warnings(
            "decided [line 7] then [line 999]",
            &layered.accounting.covered,
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("999"));
    }

    #[test]
    fn the_packed_page_factors_repetitive_sessions_and_embeds_the_guide() {
        // A giant session's shape: many near-identical tool events. The
        // grammar factoring must collapse the repetition and embed the decode
        // guide; tiny heterogeneous pages correctly stay plain JSON.
        let body = "B".repeat(400);
        let mut layered = Layered::default();
        for line in 1..=60 {
            fold(&mut layered, line, "tool", &body, Some("bash"));
        }
        let brief = "brief: this session ran the same check 60 times [line 3]";
        let page = pack(
            "ses_x",
            Source::Opencode,
            Path::new("/tmp/x.db"),
            Some(brief),
            &layered.records,
            &[],
        );
        let text = serde_json::to_string(&page).expect("page serializes");
        assert!(
            text.contains("innen.strings.v1") || text.contains("innen.rows.v1"),
            "repetitive sessions must factor: {text}"
        );
        assert!(
            text.contains("guide"),
            "the decode guide is embedded: {text}"
        );
        assert!(text.contains("session-brief"), "{text}");
        let raw_equivalent = 60 * (body.len() + 24);
        assert!(
            text.len() * 4 < raw_equivalent,
            "factoring must compress: {} vs {raw_equivalent}",
            text.len()
        );
    }

    #[test]
    fn an_unset_distill_command_is_a_clean_skip() {
        // The owner has not configured a distiller: giant sessions archive
        // layered without a brief instead of failing.
        let result = run_distill("input");
        assert!(
            result.is_err(),
            "unset command is an error the caller skips"
        );
    }
}
