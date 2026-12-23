//! Idle-only execution for the retention sweep (owner ruling 2026-12-05).
//!
//! A sweep may run for hours. It must use spare capacity only and never stall
//! a program someone is using, yet it must also always finish on its own —
//! waiting for an external resume could starve it forever. So the sweep
//! manages itself: at start it demotes its own CPU and disk-I/O priority to
//! the background class, and between sessions it honours the ruling's own
//! pause criteria — memory pressure RISING or swap RAPIDLY GROWING — by
//! backing off, and resumes the moment the pressure clears. A pressure level
//! that has been sitting at warn for hours is steady state, not an event:
//! backing off 30 s before every session of a 2,000-session run spent the
//! run's whole wall clock asleep (measured 2026-12-06: 96 sessions in
//! 50 minutes with the code itself ready for seconds per session), so steady
//! warn proceeds under the background-class demotion, which is what actually
//! keeps running programs responsive. Critical always backs off. Every pause
//! sleeps in [`QUANTUM`] steps and re-checks the kernel, so a transient spike
//! costs seconds instead of the full cap, and each pause stays bounded —
//! the sweep always finishes on its own. (Refinement ruled by the owner
//! 2026-12-06: quantized re-check.) The repo forbids unsafe code, so all
//! platform reads go through command-line tools (`sysctl`, `taskpolicy`,
//! `renice`) and /proc files instead of libc.

use super::*;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Re-check step: every pause sleeps this long, then re-reads the kernel.
const QUANTUM: Duration = Duration::from_secs(2);
/// Longest single pause at the kernel's warn level.
const PRESSURE_BACKOFF: Duration = Duration::from_secs(30);
/// Longest single pause at the critical level.
const CRITICAL_BACKOFF: Duration = Duration::from_secs(120);
/// Swap growth between two consecutive observations that counts as "rapidly
/// growing" — the ruling's second pause criterion.
const RAPID_SWAP_GROWTH_MB: u64 = 512;

/// The previous observation (pressure level, swap-used MB) so a pause can
/// tell pressure that ROSE from pressure that has been sitting at the same
/// level for hours.
static LAST_OBSERVATION: Mutex<Option<(Option<u32>, Option<u64>)>> = Mutex::new(None);
/// Most recent kernel reading; shared by every worker so a burst of
/// sessions costs one sysctl call per QUANTUM, not one per session.
static LAST_CHECK: Mutex<Option<Instant>> = Mutex::new(None);

/// Demote this process to spare-capacity priority: the macOS background class
/// (lowest CPU and disk-I/O scheduling) via `taskpolicy`, lowest CPU nice on
/// Linux via `renice`. Best effort — a failed demotion still leaves the
/// pressure backoff below active, and the sweep must always finish.
pub(super) fn demote_self() -> bool {
    // The class covers the whole process, so in a test it would slow down
    // every other test beside it.
    cfg!(test) || demote(std::process::id())
}

fn demote(pid: u32) -> bool {
    let pid = pid.to_string();
    // `renice` reports the old and new priority on stdout, which carries this
    // program's JSON: helpers run with their output captured.
    let succeeds = |program: &str, args: &[&str]| {
        Command::new(program)
            .args(args)
            .output()
            .is_ok_and(|output| output.status.success())
    };
    let ok = if cfg!(target_os = "macos") {
        ["/usr/sbin/taskpolicy", "/usr/bin/taskpolicy", "taskpolicy"]
            .iter()
            .any(|program| succeeds(program, &["-b", "-p", &pid]))
    } else {
        cfg!(target_os = "linux") && succeeds("renice", &["-n", "19", "-p", &pid])
    };
    if !ok {
        eprintln!("warning: background-class demotion failed; sweep will back off on pressure");
    }
    ok
}

/// If the OS cannot demote us, impose a userspace duty cycle instead: every
/// session this yields briefly so interactive work keeps its share even when
/// the background-class syscall is unavailable. The sweep still finishes.
pub(super) fn cooperative_yield(demoted: bool) {
    if !demoted {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Yield to the host before the next session. The pause decision is made once
/// from fresh telemetry; the pause itself sleeps in [`QUANTUM`] steps and
/// re-checks the kernel, ending early when the triggering pressure clears and
/// at the cap regardless — the sweep must always finish on its own.
pub(super) fn yield_to_pressure() {
    if cfg!(test) {
        return;
    }
    let Some((cap, entered)) = observe_and_decide() else {
        return;
    };
    let deadline = Instant::now() + cap;
    loop {
        std::thread::sleep(QUANTUM);
        if Instant::now() >= deadline {
            return;
        }
        let level = host_pressure_level();
        let cleared = match (entered, level) {
            (Some(hit), Some(now)) => now < hit,
            // Telemetry lost mid-pause: never freeze on a blank reading.
            (Some(_), None) | (None, _) => true,
        };
        if cleared {
            return;
        }
    }
}

/// Read the host once, decide the pause from the ruling's criteria against
/// the previous observation, and record the observation for the next call.
fn observe_and_decide() -> Option<(Duration, Option<u32>)> {
    // A fresh kernel read at most once per QUANTUM: under a multi-worker
    // sweep the alternative was thousands of sysctl processes competing
    // with the very programs the ruling protects.
    if let Ok(mut last) = LAST_CHECK.lock() {
        if last.is_some_and(|when| when.elapsed() < QUANTUM) {
            return None;
        }
        *last = Some(Instant::now());
    }
    // Thermal warning is the third pause criterion: a hot machine is a
    // shared resource being exhausted, and a background sweep must yield
    // before it makes other work slower (measured 2026-12-15: the operator
    // saw temperatures climb while the sweep kept reading).
    if host_thermal_warning() {
        return Some((PRESSURE_BACKOFF, None));
    }
    let level = host_pressure_level();
    let swap_mb = host_swap_used_mb();
    let previous = LAST_OBSERVATION
        .lock()
        .ok()
        .map(|mut guard| guard.replace((level, swap_mb)))?;
    Some((
        backoff_cap_for(level, swap_mb, previous)?,
        level.filter(|&hit| hit >= 2),
    ))
}

/// The pause decision, pure for tests: the ruling pauses on memory pressure
/// RISING or swap RAPIDLY GROWING, and always at critical. A warn level that
/// has been sitting unchanged with stable swap is steady state — the
/// background-class demotion carries it, and no pause is owed.
fn backoff_cap_for(
    level: Option<u32>,
    swap_mb: Option<u64>,
    previous: Option<(Option<u32>, Option<u64>)>,
) -> Option<Duration> {
    match level {
        Some(4) => return Some(CRITICAL_BACKOFF),
        Some(2) => {}
        _ => return None,
    }
    let Some((previous_level, previous_swap)) = previous else {
        // First observation of the process: yield once under any pressure.
        return Some(PRESSURE_BACKOFF);
    };
    let rose = matches!((previous_level, level), (Some(before), Some(2)) if before < 2);
    let swap_rapid = matches!((previous_swap, swap_mb), (Some(before), Some(now)) if now > before && now - before >= RAPID_SWAP_GROWTH_MB);
    if rose || swap_rapid {
        Some(PRESSURE_BACKOFF)
    } else {
        None
    }
}

/// A thermal/performance warning reported by the OS. Parsed out so the
/// decision is testable without a hot machine.
#[cfg(any(target_os = "macos", test))]
fn thermal_warning_from_pmset(text: &str) -> bool {
    !text.contains("No thermal warning level has been recorded")
        || !text.contains("No performance warning level has been recorded")
}

fn host_thermal_warning() -> bool {
    #[cfg(target_os = "macos")]
    {
        let Ok(output) = Command::new("/usr/bin/pmset")
            .args(["-g", "therm"])
            .output()
        else {
            return false;
        };
        thermal_warning_from_pmset(&String::from_utf8_lossy(&output.stdout))
    }
    #[cfg(not(target_os = "macos"))]
    false
}

/// Swap currently in use, in MB, for the ruling's rapid-growth criterion.
fn host_swap_used_mb() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let output = Command::new("/usr/sbin/sysctl")
            .arg("-n")
            .arg("vm.swapusage")
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        // "total = 8192.00M used = 6834.25M free = 1357.75M (encrypted)"
        let used = text
            .split_whitespace()
            .skip_while(|field| *field != "used")
            .nth(2)?;
        let value: f64 = used.trim_end_matches(['M', 'G', 'B']).parse().ok()?;
        let multiplier = if used.ends_with('G') { 1024.0 } else { 1.0 };
        Some((value * multiplier) as u64)
    }
    #[cfg(target_os = "linux")]
    {
        let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
        let swap_kb = |label: &str| -> Option<u64> {
            meminfo
                .lines()
                .find(|line| line.starts_with(label))?
                .split_whitespace()
                .nth(1)?
                .parse()
                .ok()
        };
        Some((swap_kb("SwapTotal:")? - swap_kb("SwapFree:")?) / 1024)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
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

    /// macOS keeps `taskpolicy` in /usr/sbin, not /usr/bin — a hardcoded
    /// wrong path silently disabled the whole background-class contract
    /// (measured 2026-12-15: a sweep ran 15 minutes at normal priority and
    /// starved the opencode server before the warning was noticed).
    #[test]
    #[cfg(target_os = "macos")]
    fn demote_self_uses_a_real_taskpolicy_path() {
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        let demoted = demote(child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(demoted, "no taskpolicy path succeeded");
    }

    #[test]
    fn a_thermal_warning_backs_off() {
        let quiet = "Note: No thermal warning level has been recorded\nNote: No performance warning level has been recorded\n";
        let hot = "Currently in heavy thermal pressure\n";
        assert!(!thermal_warning_from_pmset(quiet));
        assert!(thermal_warning_from_pmset(hot));
    }
    use super::*;

    #[test]
    fn normal_pressure_never_pauses() {
        assert_eq!(backoff_cap_for(Some(1), Some(100), None), None);
        assert_eq!(
            backoff_cap_for(Some(1), Some(100), Some((Some(4), Some(9_000)))),
            None
        );
        assert_eq!(backoff_cap_for(None, None, None), None);
    }

    #[test]
    fn critical_always_pauses_at_the_hard_cap() {
        assert_eq!(
            backoff_cap_for(Some(4), Some(100), Some((Some(4), Some(100)))),
            Some(CRITICAL_BACKOFF),
            "sustained critical is a state, not only a rise"
        );
        assert_eq!(backoff_cap_for(Some(4), None, None), Some(CRITICAL_BACKOFF));
    }

    #[test]
    fn first_observation_under_warn_yields_once() {
        assert_eq!(
            backoff_cap_for(Some(2), Some(6_800), None),
            Some(PRESSURE_BACKOFF)
        );
    }

    #[test]
    fn rising_pressure_pauses_but_steady_warn_does_not() {
        let rose = backoff_cap_for(Some(2), Some(6_800), Some((Some(1), Some(6_800))));
        assert_eq!(rose, Some(PRESSURE_BACKOFF), "normal→warn is an event");

        let steady = backoff_cap_for(Some(2), Some(6_800), Some((Some(2), Some(6_800))));
        assert_eq!(
            steady, None,
            "warn sitting unchanged for hours is steady state: the demotion carries it"
        );
    }

    #[test]
    fn rapidly_growing_swap_pauses_even_at_a_steady_level() {
        let grew = backoff_cap_for(Some(2), Some(7_400), Some((Some(2), Some(6_800))));
        assert_eq!(grew, Some(PRESSURE_BACKOFF), "+600 MB between yields");

        let slow = backoff_cap_for(Some(2), Some(6_900), Some((Some(2), Some(6_800))));
        assert_eq!(slow, None, "+100 MB between yields is not rapid growth");
    }

    #[test]
    fn unreadable_swap_telemetry_never_blocks_the_pressure_decision() {
        assert_eq!(
            backoff_cap_for(Some(2), None, Some((Some(1), None))),
            Some(PRESSURE_BACKOFF),
            "a level rise decides even without swap telemetry"
        );
        assert_eq!(
            backoff_cap_for(Some(2), None, Some((Some(2), None))),
            None,
            "steady warn without swap telemetry proceeds"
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

    #[test]
    fn host_swap_probe_reads_a_real_value_on_this_host() {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        assert!(host_swap_used_mb().is_some(), "swap telemetry unreadable");
    }
}
