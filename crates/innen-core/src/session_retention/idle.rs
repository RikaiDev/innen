//! Idle-only execution for the retention sweep (owner ruling 2026-12-05).
//!
//! A sweep may run for hours. It must use spare capacity only and never stall
//! a program someone is using, yet it must also always finish on its own —
//! waiting for an external resume could starve it forever. So the sweep
//! manages itself: at start it demotes its own CPU and disk-I/O priority to
//! the background class, and between sessions it reads the kernel's
//! memory-pressure level and sleeps while the host is under pressure. The
//! repo forbids unsafe code, so both operations go through the platform's own
//! command-line tools (`taskpolicy`, `sysctl`, `renice`) instead of libc.
//! Under pressure a demoted process is the first thing the kernel pages out,
//! so backing off yields the machine instead of fighting for it; when the
//! host recovers the sweep simply continues.

use super::*;
use std::time::Duration;

/// Sleep inserted before the next session at the kernel's warn level.
const PRESSURE_BACKOFF: Duration = Duration::from_secs(30);
/// Sleep at the critical level.
const CRITICAL_BACKOFF: Duration = Duration::from_secs(120);

/// Demote this process to spare-capacity priority: the macOS background class
/// (lowest CPU and disk-I/O scheduling) via `taskpolicy`, lowest CPU nice on
/// Linux via `renice`. Best effort — a failed demotion still leaves the
/// pressure backoff below active, and the sweep must always finish.
pub(super) fn demote_self() {
    let pid = std::process::id().to_string();
    #[cfg(target_os = "macos")]
    let _ = Command::new("/usr/bin/taskpolicy")
        .args(["-b", "-p", &pid])
        .status();
    #[cfg(target_os = "linux")]
    let _ = Command::new("renice")
        .args(["-n", "19", "-p", &pid])
        .status();
}

/// Yield to the host before the next session: sleep while the kernel reports
/// memory pressure, in growing steps. Unreadable pressure telemetry means no
/// backoff — the demotion above still applies, and the sweep must always
/// finish on its own.
pub(super) fn yield_to_pressure() {
    if let Some(backoff) = backoff_for_level(host_pressure_level()) {
        std::thread::sleep(backoff);
    }
}

fn backoff_for_level(level: Option<u32>) -> Option<Duration> {
    match level {
        Some(4) => Some(CRITICAL_BACKOFF),
        Some(2) => Some(PRESSURE_BACKOFF),
        _ => None,
    }
}

/// The kernel's memory-pressure level (1 normal, 2 warn, 4 critical). macOS
/// exposes it via sysctl; Linux exposes PSI in /proc/pressure/memory, mapped
/// onto the same three levels. Unreadable telemetry reports no level.
fn host_pressure_level() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        let output = Command::new("/usr/sbin/sysctl")
            .arg("-n")
            .arg("kern.memorystatus_vm_pressure_level")
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        text.trim().parse::<u32>().ok()
    }
    #[cfg(target_os = "linux")]
    {
        let psi = fs::read_to_string("/proc/pressure/memory").ok()?;
        let some = psi.lines().find(|line| line.starts_with("some "))?;
        let avg10: f64 = some
            .split_whitespace()
            .find_map(|field| field.strip_prefix("avg10="))?
            .parse()
            .ok()?;
        Some(if avg10 > 50.0 {
            4
        } else if avg10 > 20.0 {
            2
        } else {
            1
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_levels_map_to_growing_backoffs() {
        assert_eq!(backoff_for_level(Some(1)), None, "normal: no backoff");
        assert_eq!(backoff_for_level(None), None, "unreadable: no backoff");
        assert_eq!(backoff_for_level(Some(2)), Some(PRESSURE_BACKOFF));
        assert_eq!(backoff_for_level(Some(4)), Some(CRITICAL_BACKOFF));
        assert_eq!(
            backoff_for_level(Some(99)),
            None,
            "unknown levels never freeze the sweep"
        );
    }

    #[test]
    fn host_pressure_level_reads_a_real_level_on_this_host() {
        // The telemetry path must work on the machines the sweep runs on;
        // a broken probe silently degrades to no backoff.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        assert!(
            host_pressure_level().is_some(),
            "pressure telemetry unreadable"
        );
    }
}
