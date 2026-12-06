//! The injected-context layer: the top of the memory hierarchy (owner
//! contract 2026-12-05, #1).
//!
//! The market pattern (Anthropic, components-of-agent-memory): the top layer
//! is loaded into every session preemptively, so it must stay small —
//! Claude Code keeps its injected layer to 200 lines / 25 KB because longer
//! files reduce adherence, and an incorrect note gets carried into every
//! session. The sweep (dreaming) maintains this layer: it curates the
//! active work into an index and enforces the size discipline, demoting
//! details back down the hierarchy and leaving links.
//!
//! The injection point is the existing protocol: agents already run
//! `innen unfinished` at session start (the 無縫交接 contract), so the
//! curated layer rides on that command's output — no new protocol
//! obligation for any agent or tool.

use super::*;
use std::io::Write;

/// The injected layer's size discipline (Claude Code's auto-memory budget).
const MAX_LINES: usize = 200;
const MAX_BYTES: usize = 25_000;

pub(crate) const INJECTED_CONTEXT_FILE: &str = "injected-context.md";

/// Curate the injected layer from the active checkpoints, enforcing the size
/// discipline. Sorted by most-recent activity; overflow is demoted with a
/// pointer, never silently dropped.
pub(crate) fn write_injected_context(root: &Path) -> Result<Option<PathBuf>, Error> {
    let checkpoints_path = root.join(".innen").join("checkpoints.jsonl");
    let Ok(text) = fs::read_to_string(&checkpoints_path) else {
        return Ok(None);
    };
    // The checkpoint history is append-only: the LATEST record per session is
    // its current state. Reading raw lines would resurrect stale active
    // records that a later completion already superseded.
    let mut latest: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
    for line in text.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(session) = record.get("session").and_then(Value::as_str) else {
            continue;
        };
        latest.insert(session.to_string(), record);
    }
    let mut active: Vec<(String, Value)> = latest
        .into_iter()
        .filter(|(_, record)| record.get("status").and_then(Value::as_str) == Some("active"))
        .map(|(_session, record)| {
            (
                record
                    .get("updated_at")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                record,
            )
        })
        .collect();
    active.sort_by(|a, b| b.0.cmp(&a.0));
    if active.is_empty() {
        return Ok(None);
    }

    let mut body = String::new();
    body.push_str(
        "# Injected context\n\n<!-- curated by the last idle sweep; details live down the hierarchy -->\n\n## Active work\n\n",
    );
    let mut listed = 0usize;
    let mut demoted = 0usize;
    for (_, record) in &active {
        if listed >= MAX_LINES - 8 || body.len() > MAX_BYTES - 2_000 {
            demoted += 1;
            continue;
        }
        let project = record
            .get("project")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let objective = record
            .get("objective")
            .and_then(Value::as_str)
            .unwrap_or("(no objective)");
        let next = record
            .get("next_action")
            .and_then(Value::as_str)
            .unwrap_or("");
        let updated = record
            .get("updated_at")
            .and_then(Value::as_str)
            .unwrap_or("");
        body.push_str(&format!(
            "- **{objective}**（{project}，updated {updated}）→ next: {next}\n"
        ));
        listed += 1;
    }
    if demoted > 0 {
        body.push_str(&format!(
            "\n…{demoted} older active checkpoint(s) demoted — run `innen checkpoint list` for the full list.\n"
        ));
    }
    body.push_str(&format!(
        "\n<!-- {listed} active checkpoint(s) listed; budget {MAX_LINES} lines / {MAX_BYTES} bytes -->\n"
    ));

    let path = root.join(".innen").join(INJECTED_CONTEXT_FILE);
    if body.len() > MAX_BYTES {
        // Hard cap: truncate at the last line boundary under the budget.
        let mut cut = MAX_BYTES;
        while cut > 0 && !body.is_char_boundary(cut) {
            cut -= 1;
        }
        body.truncate(cut);
        body.push_str("\n<!-- truncated at the injected-layer budget -->\n");
    }
    let mut file = fs::File::create(&path).map_err(|error| io(&path, error))?;
    file.write_all(body.as_bytes())
        .map_err(|error| io(&path, error))?;
    Ok(Some(path))
}

/// The curated injected layer, for `innen unfinished` to print ahead of its
/// own output. `None` when the sweep has not curated one yet.
pub fn read_injected_context(root: &Path) -> Option<String> {
    let path = root.join(".innen").join(INJECTED_CONTEXT_FILE);
    fs::read_to_string(path)
        .ok()
        .filter(|text| !text.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curation_lists_active_checkpoints_newest_first() {
        let kb = tempfile::tempdir().unwrap();
        let innen_dir = kb.path().join(".innen");
        fs::create_dir_all(&innen_dir).unwrap();
        fs::write(
            innen_dir.join("checkpoints.jsonl"),
            concat!(
                "{\"session\":\"ses_old\",\"status\":\"active\",\"objective\":\"舊工作\",\"project\":\"/p1\",\"next_action\":\"等 A\",\"updated_at\":\"2026-12-05T00:00:00Z\"}\n",
                "{\"session\":\"ses_new\",\"status\":\"active\",\"objective\":\"新工作\",\"project\":\"/p2\",\"next_action\":\"做 B\",\"updated_at\":\"2026-12-06T00:00:00Z\"}\n",
                "{\"session\":\"ses_done\",\"status\":\"completed\",\"objective\":\"已完成\",\"project\":\"/p3\",\"next_action\":\"\",\"updated_at\":\"2026-12-06T01:00:00Z\"}\n"
            ),
        )
        .unwrap();
        let path = write_injected_context(kb.path()).unwrap().expect("curated");
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("新工作"), "{text}");
        assert!(text.contains("舊工作"), "{text}");
        assert!(
            !text.contains("已完成"),
            "completed checkpoints are not injected"
        );
        let new_pos = text.find("新工作").unwrap();
        let old_pos = text.find("舊工作").unwrap();
        assert!(new_pos < old_pos, "newest first");
    }

    #[test]
    fn no_active_checkpoints_means_no_injected_layer() {
        let kb = tempfile::tempdir().unwrap();
        fs::create_dir_all(kb.path().join(".innen")).unwrap();
        let result = write_injected_context(kb.path()).unwrap();
        assert!(result.is_none(), "an empty KB injects nothing");
    }

    #[test]
    fn the_injected_layer_enforces_its_size_budget() {
        let kb = tempfile::tempdir().unwrap();
        let innen_dir = kb.path().join(".innen");
        fs::create_dir_all(&innen_dir).unwrap();
        let mut lines = String::new();
        for i in 0..400 {
            lines.push_str(&format!(
                "{{\"session\":\"ses_{i}\",\"status\":\"active\",\"objective\":\"工作 {i} 很長很長很長很長很長很長\",\"project\":\"/p\",\"next_action\":\"下一步 {i}\",\"updated_at\":\"2026-12-0{}T00:00:00Z\"}}\n",
                i % 9
            ));
        }
        fs::write(innen_dir.join("checkpoints.jsonl"), lines).unwrap();
        let path = write_injected_context(kb.path()).unwrap().expect("curated");
        let text = fs::read_to_string(path).unwrap();
        assert!(
            text.len() <= MAX_BYTES,
            "the injected layer respects its byte budget"
        );
        assert!(
            text.contains("demoted"),
            "overflow is demoted with a pointer"
        );
    }
}
