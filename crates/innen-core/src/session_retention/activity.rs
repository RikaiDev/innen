use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) enum Activity {
    Idle,
    Active,
    Unknown(String),
}

/// How long a shared-store session's last write keeps counting as "still in
/// progress" without any stronger live signal. The window is deliberately
/// generous: a false "active" only delays a purge, while a false "idle"
/// destroyed live sessions in the 2026-12-05 sweep.
pub(super) const SHARED_STORE_ACTIVE_WINDOW_MS: i64 = 48 * 60 * 60 * 1000;

/// Whether one session is still in progress, before any other gate.
///
/// Shared single-database stores (opencode, kilo, mcode) have no per-session
/// file handle to inspect: every client of every session holds the same store
/// file, so a handle scan cannot tell "this session is being written" from
/// "the tool happens to be running". Their liveness comes from the store's own
/// data instead — an unexpired runtime lease, or a write inside the recency
/// window. Every measurement failure lands on `Unknown`, which the policy
/// turns into a blocker: an unverifiable session is never swept.
pub(super) fn assess_activity(
    candidate: &Candidate,
    targets: &[PathBuf],
    facts: Option<&SharedFacts>,
) -> Activity {
    match candidate.source {
        Source::Opencode | Source::Kilo | Source::Mcode => shared_store_activity(candidate, facts),
        _ => session_activity(targets),
    }
}

fn shared_store_activity(candidate: &Candidate, facts: Option<&SharedFacts>) -> Activity {
    let now_ms = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_millis() as i64,
        Err(_) => return Activity::Unknown("system clock is before the unix epoch".into()),
    };
    // Bulk facts first: they answer the same question without one store
    // round-trip per session. The mcode transcript guard still applies to an
    // "idle" verdict, because its row timestamp lags the file.
    if let Some(activity) = facts.and_then(|facts| facts.activity(candidate, now_ms)) {
        match activity {
            Activity::Active => return Activity::Active,
            Activity::Idle if candidate.source != Source::Mcode => return Activity::Idle,
            Activity::Idle => {
                if let Ok(meta) = fs::metadata(&candidate.path) {
                    if let Ok(mtime) = meta.modified() {
                        if let Ok(mtime_ms) = mtime.duration_since(UNIX_EPOCH) {
                            let mtime_ms = mtime_ms.as_millis() as i64;
                            if mtime_ms < now_ms
                                && now_ms - mtime_ms < SHARED_STORE_ACTIVE_WINDOW_MS
                            {
                                return Activity::Active;
                            }
                        }
                    }
                }
                return Activity::Idle;
            }
            Activity::Unknown(_) => {}
        }
    }
    let db = match shared_store_db(candidate) {
        Some(db) => db,
        None => {
            return Activity::Unknown(format!(
                "shared store database not found for {} session {}",
                candidate.source.as_str(),
                candidate.id
            ))
        }
    };
    let id = candidate.id.as_str();
    // Exact signal first: mcode holds an unexpired turn lease per live
    // session, which proves work is happening right now.
    match lease_is_live(&db, id, now_ms) {
        Ok(true) => return Activity::Active,
        Ok(false) => {}
        Err(detail) => return Activity::Unknown(detail),
    }
    // Then recency: a write inside the window means the session may still be
    // in use even though no lease is held between operations.
    match last_write_ms(&db, candidate.source, id) {
        Ok(Some(updated)) if now_ms - updated < SHARED_STORE_ACTIVE_WINDOW_MS => {
            return Activity::Active
        }
        Ok(_) => {}
        Err(detail) => return Activity::Unknown(detail),
    }
    // mcode is the one store whose row timestamp lags its transcript: the
    // runtime appends messages without bumping the row, and a four-day-stale
    // row described a session written today (2026-12-14 sweep destroyed a
    // live session on exactly this lag). For a per-session transcript file
    // the file mtime is the authoritative last-write. Shared-database stores
    // (opencode, kilo) must NOT use this signal: their file mtime is
    // store-wide, so one active session would mark every session live.
    if candidate.source == Source::Mcode {
        if let Ok(meta) = fs::metadata(&candidate.path) {
            if let Ok(mtime) = meta.modified() {
                if let Ok(mtime_ms) = mtime.duration_since(UNIX_EPOCH) {
                    let mtime_ms = mtime_ms.as_millis() as i64;
                    if mtime_ms < now_ms && now_ms - mtime_ms < SHARED_STORE_ACTIVE_WINDOW_MS {
                        return Activity::Active;
                    }
                }
            }
        }
    }
    Activity::Idle
}

/// The shared database file that holds one candidate's rows.
pub(super) fn shared_store_db(candidate: &Candidate) -> Option<PathBuf> {
    match candidate.source {
        Source::Opencode => Some(if candidate.path.is_dir() {
            candidate.path.join("opencode.db")
        } else {
            candidate.path.clone()
        }),
        Source::Kilo => Some(if candidate.path.is_dir() {
            candidate.path.join("kilo.db")
        } else {
            candidate.path.clone()
        }),
        Source::Mcode => candidate.path.ancestors().take(8).find_map(|dir| {
            let nested = dir.join("sqlite").join("runtime-state.sqlite");
            if nested.exists() {
                return Some(nested);
            }
            let direct = dir.join("runtime-state.sqlite");
            direct.exists().then_some(direct)
        }),
        _ => None,
    }
}

/// An unexpired lease on this session proves it is live. mcode-only; other
/// shared stores have no lease table, and a missing table means "no leases".
fn lease_is_live(db: &Path, id: &str, now_ms: i64) -> Result<bool, String> {
    let sql = format!(
        "SELECT json_object('n',count(*)) FROM local_runtime_session_locks \
         WHERE session_id='{id}' AND expires_at_ms > {now_ms}"
    );
    let rows = match crate::conversation::sources::sqlite(db, &sql) {
        Ok(rows) => rows,
        Err(error) => {
            let text = error.to_string();
            if text.contains("no such table") {
                return Ok(false);
            }
            return Err(text);
        }
    };
    let count = rows
        .first()
        .and_then(|row| row.get("n"))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    Ok(count > 0)
}

/// The newest per-session write timestamp the store records, if any. Tables
/// from storage generations absent from this store are skipped; other read
/// failures are errors, never "idle".
fn last_write_ms(db: &Path, source: Source, id: &str) -> Result<Option<i64>, String> {
    let queries: &[&str] = match source {
        Source::Opencode => &[
            "SELECT json_object('t',max(time_updated)) FROM session_v2 WHERE id='{id}'",
            "SELECT json_object('t',max(time_updated)) FROM session WHERE id='{id}'",
        ],
        Source::Kilo => &["SELECT json_object('t',max(time_updated)) FROM session WHERE id='{id}'"],
        Source::Mcode => &[
            "SELECT json_object('t',max(updated_at_ms)) FROM local_runtime_sessions WHERE session_id='{id}'",
        ],
        _ => &[],
    };
    let mut latest: Option<i64> = None;
    for template in queries {
        let sql = template.replace("{id}", id);
        let rows = match crate::conversation::sources::sqlite(db, &sql) {
            Ok(rows) => rows,
            Err(error) => {
                let text = error.to_string();
                if text.contains("no such table") {
                    continue;
                }
                return Err(text);
            }
        };
        if let Some(t) = rows
            .first()
            .and_then(|row| row.get("t"))
            .and_then(serde_json::Value::as_i64)
        {
            latest = Some(latest.map_or(t, |prev| prev.max(t)));
        }
    }
    Ok(latest)
}

#[cfg(target_os = "linux")]
pub(super) fn session_activity(targets: &[PathBuf]) -> Activity {
    if targets.is_empty() {
        // Nothing session-specific to inspect: refusing is the only safe
        // answer. Reporting idle here classified every shared-store session
        // as sweepable in the 2026-12-05 incident.
        return Activity::Unknown("no session-specific liveness target".into());
    }
    let canonical = targets
        .iter()
        .filter_map(|path| path.canonicalize().ok())
        .collect::<Vec<_>>();
    let processes = match fs::read_dir("/proc") {
        Ok(processes) => processes,
        Err(error) => return Activity::Unknown(format!("cannot inspect /proc: {error}")),
    };
    for process in processes.flatten() {
        if !process
            .file_name()
            .to_string_lossy()
            .bytes()
            .all(|byte| byte.is_ascii_digit())
        {
            continue;
        }
        let fds = match fs::read_dir(process.path().join("fd")) {
            Ok(fds) => fds,
            Err(_) => continue,
        };
        for fd in fds.flatten() {
            let Ok(open_path) = fs::read_link(fd.path()) else {
                continue;
            };
            if canonical
                .iter()
                .any(|target| open_path == *target || open_path.starts_with(target))
            {
                return Activity::Active;
            }
        }
    }
    Activity::Idle
}

#[cfg(target_os = "macos")]
pub(super) fn session_activity(targets: &[PathBuf]) -> Activity {
    if targets.is_empty() {
        // Nothing session-specific to inspect. lsof without file arguments
        // lists every open file on the machine, which would report Active for
        // the whole host; reporting idle here classified every shared-store
        // session as sweepable in the 2026-12-05 incident.
        return Activity::Unknown("no session-specific liveness target".into());
    }
    let mut command = Command::new("/usr/sbin/lsof");
    command.arg("-Fn");
    for target in targets {
        command.arg(target);
    }
    match command.output() {
        Ok(output) if output.status.success() && !output.stdout.is_empty() => Activity::Active,
        Ok(output) if output.status.code() == Some(1) && output.stdout.is_empty() => Activity::Idle,
        Ok(output) => Activity::Unknown(format!("lsof exited {}", output.status)),
        Err(error) => Activity::Unknown(format!("lsof failed: {error}")),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn session_activity(_targets: &[PathBuf]) -> Activity {
    Activity::Unknown("open-handle inspection is unsupported on this platform".into())
}

#[cfg(unix)]
pub(super) fn snapshot_target_identities(
    targets: &[PathBuf],
) -> Result<Vec<TargetIdentity>, Error> {
    targets
        .iter()
        .map(|path| {
            let metadata = fs::symlink_metadata(path).map_err(|error| io(path, error))?;
            if metadata.file_type().is_symlink() {
                return Err(Error::Purge(format!(
                    "purge target is a symlink: {}",
                    path.display()
                )));
            }
            Ok(TargetIdentity {
                path: path.clone(),
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        })
        .collect()
}

#[cfg(not(unix))]
pub(super) fn snapshot_target_identities(
    _targets: &[PathBuf],
) -> Result<Vec<TargetIdentity>, Error> {
    Err(Error::Purge(
        "filesystem identity verification is unsupported on this platform".into(),
    ))
}

#[cfg(unix)]
pub(super) fn verify_target_identities(expected: &[TargetIdentity]) -> Result<(), Error> {
    for identity in expected {
        let metadata =
            fs::symlink_metadata(&identity.path).map_err(|error| io(&identity.path, error))?;
        if metadata.file_type().is_symlink()
            || metadata.dev() != identity.device
            || metadata.ino() != identity.inode
        {
            return Err(Error::Purge(format!(
                "purge target identity changed: {}",
                identity.path.display()
            )));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn verify_target_identities(_expected: &[TargetIdentity]) -> Result<(), Error> {
    Err(Error::Purge(
        "filesystem identity verification is unsupported on this platform".into(),
    ))
}
