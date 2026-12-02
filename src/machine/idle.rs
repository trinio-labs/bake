//! Idle cores measured from the operating system's machine-wide CPU counters.
//!
//! Two snapshots of the counters taken one idle window apart give the idle share
//! of that interval; multiplied by the machine's logical CPU count and rounded
//! down, that is the number of idle cores.

use std::io;
use std::time::Duration;

/// Idle window used when `BAKE_IDLE_WINDOW_MS` is unset or unparsable.
pub const DEFAULT_IDLE_WINDOW: Duration = Duration::from_secs(10);

/// Environment variable that overrides the idle window, in milliseconds.
const IDLE_WINDOW_ENV: &str = "BAKE_IDLE_WINDOW_MS";

/// Cumulative machine-wide CPU time counters, in OS ticks, summed over all CPUs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    /// Ticks spent idle (on Linux this includes time waiting for I/O).
    pub idle: u64,
    /// Ticks spent in every state, idle included.
    pub total: u64,
}

/// Idle cores observed over one idle window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measurement {
    pub idle_cores: u32,
    /// Wall-clock time the window began, in milliseconds since the Unix epoch.
    pub window_began_ms: u64,
}

/// Reads the machine-wide CPU counters.
///
/// Returns an `Unsupported` error on platforms other than Linux and macOS.
pub fn read_counters() -> io::Result<Snapshot> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string("/proc/stat")?;
        stat.lines()
            .next()
            .and_then(parse_proc_stat_cpu_line)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed /proc/stat"))
    }

    #[cfg(target_os = "macos")]
    {
        let mut info = libc::host_cpu_load_info {
            cpu_ticks: [0; libc::CPU_STATE_MAX as usize],
        };
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        // SAFETY: `info` is a live, writable `host_cpu_load_info`, and `count` holds
        // its size in `integer_t` units, so the kernel writes at most that many.
        let status = unsafe {
            #[allow(deprecated)]
            libc::host_statistics64(
                host_port(),
                libc::HOST_CPU_LOAD_INFO,
                (&raw mut info).cast(),
                &mut count,
            )
        };
        if status != libc::KERN_SUCCESS {
            return Err(io::Error::other(format!(
                "host_statistics64 failed with kern_return_t {status}"
            )));
        }
        let ticks = info.cpu_ticks.map(u64::from);
        Ok(Snapshot {
            idle: ticks[libc::CPU_STATE_IDLE as usize],
            total: ticks.iter().sum(),
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "measuring idle cores is not supported on this platform",
        ))
    }
}

/// The host port, fetched once.
///
/// libc exposes no `mach_port_deallocate`, and every `mach_host_self` call adds a
/// user reference to the task's host send right, so the port is fetched once
/// and reused rather than leaking a reference per sample.
#[cfg(target_os = "macos")]
fn host_port() -> libc::mach_port_t {
    static PORT: std::sync::OnceLock<libc::mach_port_t> = std::sync::OnceLock::new();
    // SAFETY: `mach_host_self` has no preconditions; it returns a send right to
    // the host port of the calling task.
    *PORT.get_or_init(|| unsafe {
        #[allow(deprecated)]
        libc::mach_host_self()
    })
}

/// Parses the `cpu` totals line of `/proc/stat`.
///
/// Fields: user nice system idle iowait irq softirq steal guest guest_nice. Only
/// the first eight count towards the total, because guest time is already
/// included in user and nice time.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_cpu_line(line: &str) -> Option<Snapshot> {
    let mut fields = line.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let ticks = fields
        .take(8)
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if ticks.len() < 5 {
        return None;
    }
    Some(Snapshot {
        idle: ticks[3].checked_add(ticks[4])?,
        total: ticks.iter().try_fold(0u64, |sum, &t| sum.checked_add(t))?,
    })
}

/// Idle cores between two snapshots: the idle share of the interval times
/// `cores`, rounded down so a fraction of an idle core never counts.
///
/// Returns 0 when no ticks elapsed. Counters that went backwards count as no
/// progress rather than underflowing.
pub fn idle_cores(before: Snapshot, after: Snapshot, cores: u32) -> u32 {
    let total = after.total.saturating_sub(before.total);
    if total == 0 {
        return 0;
    }
    let idle = after.idle.saturating_sub(before.idle).min(total);
    // Widened to u128 so the product cannot overflow; the quotient is at most `cores`.
    (u128::from(idle) * u128::from(cores) / u128::from(total)) as u32
}

/// Number of online logical CPUs, the set the machine-wide counters sum over.
///
/// `available_parallelism` is not used because on Linux it honours affinity
/// masks and cgroup quotas, which the `/proc/stat` totals line does not.
pub fn logical_cpus() -> io::Result<u32> {
    // SAFETY: `sysconf` has no preconditions.
    let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    u32::try_from(n)
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(io::Error::last_os_error)
}

/// Resolves the idle window from an override in milliseconds, falling back to
/// [`DEFAULT_IDLE_WINDOW`] when it is absent or unparsable.
pub fn idle_window(value: Option<&str>) -> Duration {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(DEFAULT_IDLE_WINDOW, Duration::from_millis)
}

/// The idle window, honouring `BAKE_IDLE_WINDOW_MS`.
pub fn idle_window_from_env() -> Duration {
    idle_window(std::env::var(IDLE_WINDOW_ENV).ok().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    use test_case::test_case;

    /// Measures idle cores over `window`, blocking the calling thread for it.
    fn measure(window: Duration) -> io::Result<Measurement> {
        let cores = logical_cpus()?;
        let began = SystemTime::now();
        let before = read_counters()?;
        std::thread::sleep(window);
        let after = read_counters()?;
        let window_began_ms = began
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        Ok(Measurement {
            idle_cores: idle_cores(before, after, cores),
            window_began_ms,
        })
    }

    fn snap(idle: u64, total: u64) -> Snapshot {
        Snapshot { idle, total }
    }

    #[test_case(snap(0, 0), snap(370, 1000), 10, 3 ; "fractional idle core rounds down")]
    #[test_case(snap(50, 100), snap(50, 100), 8, 0 ; "zero delta")]
    #[test_case(snap(0, 0), snap(1000, 1000), 8, 8 ; "all idle")]
    #[test_case(snap(10, 0), snap(10, 1000), 8, 0 ; "none idle")]
    #[test_case(snap(500, 1000), snap(0, 0), 8, 0 ; "counters went backwards")]
    #[test_case(snap(0, 0), snap(u64::MAX, u64::MAX), u32::MAX, u32::MAX ; "no overflow")]
    #[test_case(snap(0, 0), snap(2000, 1000), 8, 8 ; "idle above total counts as all idle")]
    fn idle_cores_from_snapshots(before: Snapshot, after: Snapshot, cores: u32, expected: u32) {
        assert_eq!(idle_cores(before, after, cores), expected);
    }

    #[test_case(None, DEFAULT_IDLE_WINDOW ; "unset")]
    #[test_case(Some("250"), Duration::from_millis(250) ; "valid")]
    #[test_case(Some("soon"), DEFAULT_IDLE_WINDOW ; "unparsable")]
    #[test_case(Some(""), DEFAULT_IDLE_WINDOW ; "empty")]
    #[test_case(Some("0"), Duration::ZERO ; "zero")]
    #[test_case(Some("-5"), DEFAULT_IDLE_WINDOW ; "negative")]
    #[test_case(Some("18446744073709551615"), Duration::from_millis(u64::MAX) ; "largest")]
    #[test_case(Some("18446744073709551616"), DEFAULT_IDLE_WINDOW ; "too large")]
    fn idle_window_resolution(value: Option<&str>, expected: Duration) {
        assert_eq!(idle_window(value), expected);
    }

    #[test]
    fn default_idle_window_is_ten_seconds() {
        assert_eq!(DEFAULT_IDLE_WINDOW, Duration::from_secs(10));
    }

    #[test_case("cpu  10 1 5 100 4 2 3 0 7 0", Some(snap(104, 125)) ; "guest excluded from total")]
    #[test_case("cpu 1 2 3", None ; "too few fields")]
    #[test_case("cpu0 1 2 3 4 5 6 7 8", None ; "per-cpu line")]
    #[test_case("cpu 0 0 0 18446744073709551615 1 0 0 0", None ; "idle counters too large to add")]
    #[test_case("cpu 18446744073709551615 1 0 0 0 0 0 0", None ; "total counters too large to add")]
    fn proc_stat_line(line: &str, expected: Option<Snapshot>) {
        assert_eq!(parse_proc_stat_cpu_line(line), expected);
    }

    #[test]
    fn busy_threads_reduce_idle_cores() {
        let cores = logical_cpus().expect("logical CPU count");
        // On a single core no thread is kept busy, and the bound is the core count itself.
        let busy = (cores - 1).min(2);
        let stop = Arc::new(AtomicBool::new(false));
        let threads: Vec<_> = (0..busy)
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();

        let measured = measure(Duration::from_secs(1));
        stop.store(true, Ordering::Relaxed);
        for t in threads {
            t.join().unwrap();
        }

        let measurement = measured.expect("measurement");
        assert!(measurement.idle_cores <= cores);
        assert!(
            measurement.idle_cores <= cores - busy + 1,
            "{} idle cores with {busy} of {cores} busy",
            measurement.idle_cores
        );
        assert!(measurement.window_began_ms > 0);
    }
}
