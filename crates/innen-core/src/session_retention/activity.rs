use super::*;
pub(super) enum Activity {
    Idle,
    Active,
    Unknown(String),
}

#[cfg(target_os = "linux")]
pub(super) fn session_activity(targets: &[PathBuf]) -> Activity {
    if targets.is_empty() {
        return Activity::Idle;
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

/// Targets whose open handle proves that THIS session is live.
///
/// A shared store file is not such a signal. Every client of every session in
/// that store holds the same handle, so the check cannot tell "this session is
/// being written" from "the tool happens to be running": it blocks the whole
/// source while anything is open, and it blocks nothing when the owning tool
/// writes through a different path. For a shared store the per-session digest
/// (the exported native bytes) carries that signal instead, and it is
/// re-verified immediately before deletion.
pub(super) fn liveness_targets(source: Source, targets: &[PathBuf]) -> Vec<PathBuf> {
    match source {
        // One shared store file holds every session: any handle on it belongs
        // to the tool, not to one session. The per-session digest (the
        // exported native bytes) carries the liveness signal instead, and it
        // is re-verified immediately before deletion.
        Source::Opencode | Source::Kilo => Vec::new(),
        _ => targets.to_vec(),
    }
}

#[cfg(target_os = "macos")]
pub(super) fn session_activity(targets: &[PathBuf]) -> Activity {
    if targets.is_empty() {
        // Nothing session-specific to inspect. lsof without file arguments
        // lists every open file on the machine, which would report Active for
        // the whole host.
        return Activity::Idle;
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
