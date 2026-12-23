//! How much one invocation does, and what the next one needs to know.

use super::super::*;

/// The wall-time a slice may spend per session in its budget.
///
/// The acceptance is 40 sessions in 600 s (measured: 101 s), so 15 s per
/// session is the slice's contract. The budget is a session COUNT; this is
/// what turns it into a bounded background job: a session that runs long
/// stops the slice from scheduling more work instead of stretching it.
pub(super) const SWEEP_SECONDS_PER_SESSION: u64 = 15;

/// Split one slice budget between the two queues.
///
/// `--budget N` is the slice's TOTAL work, not each queue's: the two queues
/// used to take a budget each, so `--budget 40` processed 80 sessions (the
/// receipt's own item list showed 40 aggregate-purged plus 40 regular). The
/// dispatch queue is the cheap one (an unlink or one batched SQL delete), the
/// regular queue the expensive one (a compaction), so the first half of the
/// budget goes to dispatch and the rest to the regular work. Whatever one
/// queue cannot use goes to the other.
pub(in crate::session_retention) fn split_budget(
    budget: Option<usize>,
    dispatch_len: usize,
    regular_len: usize,
) -> (usize, usize) {
    let Some(limit) = budget else {
        return (dispatch_len, regular_len);
    };
    if dispatch_len + regular_len <= limit {
        return (dispatch_len, regular_len);
    }
    let mut dispatch_take = (limit / 2).min(dispatch_len);
    let mut regular_take = limit.saturating_sub(dispatch_take).min(regular_len);
    let spare = limit - dispatch_take - regular_take;
    if spare > 0 {
        let extra = spare.min(dispatch_len - dispatch_take);
        dispatch_take += extra;
        regular_take += spare - extra;
    }
    (dispatch_take, regular_take)
}

/// Lap timer for the receipt's phase breakdown.
#[derive(Default)]
pub(super) struct PhaseClock {
    last: Option<std::time::Instant>,
    pub(super) marks: std::collections::BTreeMap<String, u64>,
}

impl PhaseClock {
    pub(super) fn lap(&mut self, name: &str) {
        let now = std::time::Instant::now();
        let elapsed = self
            .last
            .map(|previous| now.duration_since(previous).as_millis() as u64)
            .unwrap_or(0);
        *self.marks.entry(name.to_string()).or_default() += elapsed;
        self.last = Some(now);
        // A background sweep that prints nothing for fifteen minutes is
        // indistinguishable from a hang. One line per phase makes the run
        // observable while it happens, and the receipt still carries the map.
        eprintln!("{{\"phase\":\"{name}\",\"ms\":{elapsed}}}");
    }
}

/// Sessions already finished by earlier slices. The checkpoint lives next
/// to the journal and is written atomically: a background sweep makes small
/// bounded progress instead of monopolising the machine for a whole batch.
pub(super) fn load_progress(root: &Path) -> BTreeSet<String> {
    let path = root.join(".innen").join("sweep-progress.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|json| json.get("done").cloned())
        .and_then(|done| serde_json::from_value::<Vec<String>>(done).ok())
        .map(|ids| ids.into_iter().collect())
        .unwrap_or_default()
}

pub(super) fn save_progress(root: &Path, done: &BTreeSet<String>) -> Result<(), Error> {
    let dir = root.join(".innen");
    let path = dir.join("sweep-progress.json");
    // A unique temporary file: two sweeps running at once wrote the same
    // `.partial` path, and one could rename it while the other still held it
    // open — the checkpoint then described a half-written slice.
    let tmp = dir.join(format!(
        "sweep-progress.json.partial.{}",
        std::process::id()
    ));
    let body =
        json!({"schema": "innen.sweep-progress.v1", "done": done.iter().collect::<Vec<_>>()});
    let bytes = serde_json::to_vec(&body).map_err(|e| Error::Journal(e.to_string()))?;
    {
        let mut file = std::fs::File::create(&tmp).map_err(|e| Error::Journal(e.to_string()))?;
        std::io::Write::write_all(&mut file, &bytes).map_err(|e| Error::Journal(e.to_string()))?;
        file.sync_all().map_err(|e| Error::Journal(e.to_string()))?;
    }
    std::fs::rename(&tmp, &path).map_err(|e| Error::Journal(e.to_string()))
}
