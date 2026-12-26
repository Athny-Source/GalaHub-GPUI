//! OS helpers ported from `E:/MediaHub/src-tauri/src/system.rs` without the
//! `sysinfo` crate: disk free space (`GetDiskFreeSpaceExW`) for the download
//! guard, and live CPU/RAM (`GetSystemTimes` / `GlobalMemoryStatusEx`) for
//! the Home footer (U3).
//!
//! On Linux the same public API (`system_snapshot`, `free_bytes_for`) is backed
//! by `/proc` and `/sys` (there is no `sysinfo` here either): `/proc/stat` for
//! CPU ticks, `/proc/meminfo` for RAM, `/proc/net/dev` for network throughput.
//! Every value is a real kernel counter; a missing/unreadable file yields
//! `None` (never a fabricated zero).

use std::path::Path;

/// Free space (bytes) on the volume that holds `path`, read live from the OS.
/// Used by the download queue's disk-space guard. Returns `None` when the
/// volume cannot be identified — the caller should then proceed without the
/// guard rather than block a legitimate download.
///
/// Windows: `GetDiskFreeSpaceExW` (bytes available to the calling user, so
/// quotas are honoured). No extra crate needed; the win32 binding is local.
#[cfg(windows)]
pub fn free_bytes_for(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
    }

    // The API wants a directory; for a file path its parent's volume is the
    // same volume, and a nonexistent path simply fails -> None (honest).
    let target: &Path = if path.is_file() {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    let mut wide: Vec<u16> = target.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut free_to_caller: u64 = 0;
    let mut total: u64 = 0;
    let mut free_total: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_to_caller,
            &mut total,
            &mut free_total,
        )
    };
    if ok == 0 {
        None
    } else {
        Some(free_to_caller)
    }
}

/// Linux: `statvfs(3)` — free bytes available to the calling user
/// (`f_bavail * f_frsize`), the same quantity the Windows probe reports. No
/// extra crate: the libc binding is local. A missing path fails the call and
/// yields `None` (honest — the guard is skipped, never a fabricated number).
#[cfg(target_os = "linux")]
pub fn free_bytes_for(path: &Path) -> Option<u64> {
    use std::ffi::{CString, c_char, c_int};
    use std::os::unix::ffi::OsStrExt;

    // glibc `struct statvfs` on 64-bit Linux: the five members we read come
    // first; `_rest` is generously padded so the libc write can never overrun
    // our buffer on any architecture.
    #[repr(C)]
    struct Statvfs {
        f_bsize: u64,
        f_frsize: u64,
        f_blocks: u64,
        f_bfree: u64,
        f_bavail: u64,
        _rest: [u8; 256],
    }

    unsafe extern "C" {
        fn statvfs(path: *const c_char, buf: *mut Statvfs) -> c_int;
    }

    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut buf = std::mem::MaybeUninit::<Statvfs>::zeroed();
    // SAFETY: `c` is NUL-terminated and `buf` is a valid, aligned, zeroed
    // buffer at least as large as glibc's `struct statvfs`.
    let rc = unsafe { statvfs(c.as_ptr(), buf.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `statvfs` returned 0, so it initialised the whole struct.
    let st = unsafe { buf.assume_init() };
    let unit = if st.f_frsize > 0 { st.f_frsize } else { st.f_bsize };
    if unit == 0 {
        return None;
    }
    Some(st.f_bavail.saturating_mul(unit))
}

/// Other non-Windows platforms: no live probe — honest `None` (guard skipped).
#[cfg(not(any(windows, target_os = "linux")))]
pub fn free_bytes_for(_path: &Path) -> Option<u64> {
    None
}


/// Live CPU + physical RAM snapshot (Win32 `GetSystemTimes` /
/// `GlobalMemoryStatusEx`). The Tauri app sampled these via `sysinfo`; this
/// port reads the same OS counters directly so the Home CPU/RAM line is a real
/// measurement, never an estimate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SystemSnapshot {
    /// Global CPU utilisation, percent 0..=100 (idle excluded).
    pub cpu_percent: f64,
    /// Physical RAM in use, GiB.
    pub ram_used_gb: f64,
    /// Total physical RAM, GiB.
    pub ram_total_gb: f64,
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// CPU percent from two `GetSystemTimes` samples: `kernel` includes idle, so
/// `total = Δkernel + Δuser` and `busy = total - Δidle`. `None` when the
/// window is empty (same instant / no ticks), never a fabricated number.
pub fn cpu_percent_from(
    idle0: u64,
    kernel0: u64,
    user0: u64,
    idle1: u64,
    kernel1: u64,
    user1: u64,
) -> Option<f64> {
    let d_idle = idle1.saturating_sub(idle0);
    let d_kernel = kernel1.saturating_sub(kernel0);
    let d_user = user1.saturating_sub(user0);
    let total = d_kernel.saturating_add(d_user);
    if total == 0 {
        return None;
    }
    let busy = total.saturating_sub(d_idle);
    Some(((busy as f64 / total as f64) * 100.0).clamp(0.0, 100.0))
}

/// Convert bytes to GiB.
pub fn bytes_to_gib(bytes: u64) -> f64 {
    bytes as f64 / GIB
}

/// How long a cached snapshot is considered fresh. The Home page reloads on
/// search typing; a cached measurement avoids re-sleeping on every keystroke
/// while still always showing a reading taken within the last couple of secs.
const SNAPSHOT_TTL_MS: u128 = 2000;

static SNAPSHOT: std::sync::Mutex<Option<(SystemSnapshot, std::time::Instant)>> =
    std::sync::Mutex::new(None);

/// Fresh-enough cached CPU/RAM snapshot. First call (or after the TTL) samples
/// over a ~120 ms window and blocks briefly; the value returned is always a
/// real OS measurement or `None` when the API fails (never a guess).
pub fn system_snapshot() -> Option<SystemSnapshot> {
    #[cfg(windows)]
    {
        let mut g = match SNAPSHOT.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some((snap, at)) = *g {
            if at.elapsed().as_millis() < SNAPSHOT_TTL_MS {
                return Some(snap);
            }
        }
        let snap = sample_system()?;
        *g = Some((snap, std::time::Instant::now()));
        Some(snap)
    }
    #[cfg(not(windows))]
    {
        let mut g = match SNAPSHOT.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some((snap, at)) = *g {
            if at.elapsed().as_millis() < SNAPSHOT_TTL_MS {
                return Some(snap);
            }
        }
        let snap = sample_system()?;
        *g = Some((snap, std::time::Instant::now()));
        Some(snap)
    }
}

#[cfg(windows)]
fn sample_system() -> Option<SystemSnapshot> {
    let (i0, k0, u0) = read_system_times()?;
    // Short sampling window: enough ticks for a stable delta, small enough
    // that the Home load does not visibly stall.
    std::thread::sleep(std::time::Duration::from_millis(120));
    let (i1, k1, u1) = read_system_times()?;
    let cpu = cpu_percent_from(i0, k0, u0, i1, k1, u1)?;
    let (used, total) = read_memory()?;
    Some(SystemSnapshot {
        cpu_percent: cpu,
        ram_used_gb: bytes_to_gib(used),
        ram_total_gb: bytes_to_gib(total),
    })
}

#[cfg(windows)]
fn read_system_times() -> Option<(u64, u64, u64)> {
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    unsafe extern "system" {
        fn GetSystemTimes(idle: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
    }
    let mut idle = FileTime { low: 0, high: 0 };
    let mut kernel = FileTime { low: 0, high: 0 };
    let mut user = FileTime { low: 0, high: 0 };
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    let f = |t: &FileTime| ((t.high as u64) << 32) | t.low as u64;
    Some((f(&idle), f(&kernel), f(&user)))
}

#[cfg(windows)]
fn read_memory() -> Option<(u64, u64)> {
    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(lpBuffer: *mut MemoryStatusEx) -> i32;
    }
    let mut m = MemoryStatusEx {
        dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) };
    if ok == 0 || m.ull_total_phys == 0 {
        return None;
    }
    let used = m.ull_total_phys.saturating_sub(m.ull_avail_phys);
    Some((used, m.ull_total_phys))
}

// ---------------------------------------------------------------------------
// Linux: the same counters read straight from /proc (no extra crate).
// ---------------------------------------------------------------------------

/// CPU tick counters taken from the aggregate `cpu` line of `/proc/stat`.
/// `total` is the sum of every field (user..guest_nice) and `idle` is
/// `idle + iowait` — iowait is time the CPU was not doing work, so it counts
/// as idle exactly like the Windows `Δidle` term does.
#[cfg(not(windows))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTicks {
    pub idle: u64,
    pub total: u64,
}

/// Parse the aggregate `cpu ` line of `/proc/stat` text into [`CpuTicks`].
/// Pure (no I/O) so it is unit-tested directly. `None` when the line is absent,
/// has fewer than the four mandatory fields, or the counters are all zero.
#[cfg(not(windows))]
pub fn parse_proc_stat(text: &str) -> Option<CpuTicks> {
    for line in text.lines() {
        let mut it = line.split_whitespace();
        // The aggregate line is the bare `cpu` token (per-core lines are cpu0…).
        if it.next() != Some("cpu") {
            continue;
        }
        let vals: Vec<u64> = it.filter_map(|t| t.parse::<u64>().ok()).collect();
        if vals.len() < 4 {
            return None;
        }
        // idle + iowait (iowait is field index 4; absent on very old kernels).
        let idle = vals[3].saturating_add(vals.get(4).copied().unwrap_or(0));
        let total: u64 = vals.iter().copied().fold(0u64, u64::saturating_add);
        if total == 0 {
            return None;
        }
        return Some(CpuTicks { idle, total });
    }
    None
}

/// CPU percent from two `/proc/stat` tick samples: `busy = Δtotal - Δidle`.
/// `None` when no ticks elapsed between the samples (never a fabricated 0).
#[cfg(not(windows))]
pub fn cpu_percent_from_ticks(prev: CpuTicks, now: CpuTicks) -> Option<f64> {
    let d_total = now.total.saturating_sub(prev.total);
    if d_total == 0 {
        return None;
    }
    let d_idle = now.idle.saturating_sub(prev.idle).min(d_total);
    let busy = d_total - d_idle;
    Some(((busy as f64 / d_total as f64) * 100.0).clamp(0.0, 100.0))
}

/// Parse `/proc/meminfo` into `(used_bytes, total_bytes)` from `MemTotal` and
/// `MemAvailable` (the kernel's own "how much can be handed out without
/// swapping" figure, which matches what a user means by "free"). Pure.
/// `None` when either key is missing or unparsable, or `MemTotal` is zero.
#[cfg(not(windows))]
pub fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
    let mut total_kb: Option<u64> = None;
    let mut avail_kb: Option<u64> = None;
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let Some(key) = it.next() else { continue };
        match key {
            "MemTotal:" => total_kb = it.next().and_then(|v| v.parse().ok()),
            "MemAvailable:" => avail_kb = it.next().and_then(|v| v.parse().ok()),
            _ => {}
        }
    }
    let total_kb = total_kb?;
    let avail_kb = avail_kb?;
    if total_kb == 0 {
        return None;
    }
    let total = total_kb.saturating_mul(1024);
    let avail = avail_kb.min(total_kb).saturating_mul(1024);
    Some((total.saturating_sub(avail), total))
}

/// Parse `/proc/net/dev` into `(rx_bytes, tx_bytes)` summed over every
/// non-loopback interface. Pure. `None` when no usable interface line exists
/// (e.g. only `lo` present) so the caller reports "no measurement", not 0.
#[cfg(not(windows))]
pub fn parse_net_dev(text: &str) -> Option<(u64, u64)> {
    let mut rx = 0u64;
    let mut tx = 0u64;
    let mut any = false;
    for line in text.lines() {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface.trim();
        if iface.is_empty() || iface == "lo" {
            continue;
        }
        // Columns: rx bytes,pkts,errs,drop,fifo,frame,compressed,multicast,
        //          tx bytes,pkts,...
        let cols: Vec<u64> = rest.split_whitespace().filter_map(|c| c.parse().ok()).collect();
        if cols.len() < 9 {
            continue;
        }
        rx = rx.saturating_add(cols[0]);
        tx = tx.saturating_add(cols[8]);
        any = true;
    }
    if any {
        Some((rx, tx))
    } else {
        None
    }
}

/// Network throughput, bytes/second per direction (Linux only). Same
/// delta-between-samples approach as the CPU reading: the rate is computed from
/// the change since the previous call, so the first call returns `None` (no
/// baseline yet) rather than an invented number.
#[cfg(not(windows))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NetStat {
    pub rx_bytes_per_sec: f64,
    pub tx_bytes_per_sec: f64,
}

/// Baseline for the next network-rate delta. Kept separate from `SNAPSHOT`
/// (which holds the UI's CPU/RAM) so a caller can sample either independently.
#[cfg(not(windows))]
static NET_PREV: std::sync::Mutex<Option<((u64, u64), std::time::Instant)>> =
    std::sync::Mutex::new(None);

/// Read `/proc/stat` and return the aggregate CPU ticks, or `None` if the file
/// is missing/unreadable (honest: no value, not zero).
#[cfg(not(windows))]
fn read_proc_stat() -> Option<CpuTicks> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    parse_proc_stat(&text)
}

/// Read `/proc/meminfo` and return `(used_bytes, total_bytes)`.
#[cfg(not(windows))]
fn read_meminfo() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_meminfo(&text)
}

/// Read `/proc/net/dev` and return summed `(rx_bytes, tx_bytes)`.
#[cfg(not(windows))]
fn read_net_bytes() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/net/dev").ok()?;
    parse_net_dev(&text)
}

/// How stale a previous CPU sample may be before a delta is meaningless. The
/// UI's `SNAPSHOT_TTL_MS` (2 s) already spaces real samples out, so the common
/// path computes the delta over ~2 s without ever sleeping.
#[cfg(not(windows))]
const MAX_CPU_DELTA_MS: u128 = 60_000;

/// Previous CPU ticks + when they were read, for the delta-between-calls rate.
#[cfg(not(windows))]
static CPU_PREV: std::sync::Mutex<Option<(CpuTicks, std::time::Instant)>> =
    std::sync::Mutex::new(None);

/// CPU percent from `/proc/stat`, using the delta since the previous call.
/// Steady state is non-blocking (the delta spans the caller's own sample
/// interval); the very first call — or one after a >60 s gap — takes a short
/// ~100 ms second reading to establish a real baseline. `None` only when the
/// file is unreadable or no ticks elapsed.
#[cfg(not(windows))]
fn sample_cpu_percent() -> Option<f64> {
    let now_ticks = read_proc_stat()?;
    let mut g = match CPU_PREV.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if let Some((prev, at)) = *g {
        if at.elapsed().as_millis() <= MAX_CPU_DELTA_MS {
            let pct = cpu_percent_from_ticks(prev, now_ticks);
            *g = Some((now_ticks, std::time::Instant::now()));
            return pct;
        }
    }
    // No usable baseline yet: take one short second reading to get a real delta.
    std::thread::sleep(std::time::Duration::from_millis(100));
    let later = read_proc_stat()?;
    let pct = cpu_percent_from_ticks(now_ticks, later);
    *g = Some((later, std::time::Instant::now()));
    pct
}

#[cfg(not(windows))]
fn sample_system() -> Option<SystemSnapshot> {
    let cpu = sample_cpu_percent()?;
    let (used, total) = read_meminfo()?;
    Some(SystemSnapshot {
        cpu_percent: cpu,
        ram_used_gb: bytes_to_gib(used),
        ram_total_gb: bytes_to_gib(total),
    })
}

/// Live network throughput from `/proc/net/dev`, bytes/second per direction.
/// Delta-based like the CPU reading; the first call returns `None` (no baseline).
#[cfg(not(windows))]
pub fn net_rate() -> Option<NetStat> {
    let (rx, tx) = read_net_bytes()?;
    let mut g = match NET_PREV.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if let Some(((prx, ptx), at)) = *g {
        let dt = at.elapsed().as_secs_f64();
        if dt > 0.0 {
            let rxs = rx.saturating_sub(prx) as f64 / dt;
            let txs = tx.saturating_sub(ptx) as f64 / dt;
            *g = Some(((rx, tx), std::time::Instant::now()));
            return Some(NetStat {
                rx_bytes_per_sec: rxs,
                tx_bytes_per_sec: txs,
            });
        }
    }
    *g = Some(((rx, tx), std::time::Instant::now()));
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_bytes_for_a_real_directory_is_positive() {
        let dir = std::env::temp_dir();
        match free_bytes_for(&dir) {
            Some(free) => assert!(free > 0, "free bytes must be positive, got {free}"),
            None => assert!(
                !cfg!(any(windows, target_os = "linux")),
                "this platform must report free space for {}",
                dir.display()
            ),
        }
    }

    #[test]
    fn free_bytes_for_a_missing_path_is_none() {
        let missing = std::env::temp_dir().join("galahub-no-such-volume-xyz-987");
        assert_eq!(free_bytes_for(&missing), None);
    }

    #[test]
    fn cpu_percent_from_two_samples() {
        // 100 ticks elapsed, 40 idle -> 60% busy.
        let p = cpu_percent_from(1000, 1500, 500, 1040, 1550, 550).unwrap();
        assert!((p - 60.0).abs() < 1e-9);
        // Completely idle.
        let p = cpu_percent_from(0, 0, 0, 100, 100, 0).unwrap();
        assert_eq!(p, 0.0);
        // No ticks between samples -> honest None, not 0.
        assert_eq!(cpu_percent_from(5, 5, 5, 5, 5, 5), None);
    }

    #[test]
    fn bytes_to_gib_and_live_snapshot_are_real() {
        assert_eq!(bytes_to_gib(1024 * 1024 * 1024), 1.0);
        match system_snapshot() {
            Some(s) => {
                assert!((0.0..=100.0).contains(&s.cpu_percent), "cpu {}", s.cpu_percent);
                assert!(s.ram_total_gb > 0.5, "ram total {}", s.ram_total_gb);
                assert!(s.ram_used_gb > 0.0 && s.ram_used_gb <= s.ram_total_gb);
            }
            None => assert!(!cfg!(windows), "Windows must sample real CPU/RAM"),
        }
    }

    // ── Linux /proc parsing helpers (pure; run on any non-Windows host) ──

    #[cfg(not(windows))]
    #[test]
    fn parse_proc_stat_reads_aggregate_cpu_line() {
        // Real-shaped /proc/stat: the bare `cpu` line plus per-core lines.
        let text = "cpu  100 20 30 400 5 0 0 0 0 0\n\
                    cpu0 50 10 15 200 2 0 0 0 0 0\n\
                    intr 12345 0 0\n";
        let t = parse_proc_stat(text).unwrap();
        // total = 100+20+30+400+5 = 555; idle = idle+iowait = 400+5 = 405.
        assert_eq!(t.total, 555);
        assert_eq!(t.idle, 405);
        // No aggregate line -> honest None.
        assert_eq!(parse_proc_stat("cpu0 1 2 3 4\n"), None);
        // All-zero counters -> None (no ticks to divide by).
        assert_eq!(parse_proc_stat("cpu 0 0 0 0 0\n"), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn cpu_percent_from_ticks_computes_busy_fraction() {
        let a = CpuTicks { idle: 400, total: 500 };
        let b = CpuTicks { idle: 440, total: 600 }; // Δtotal 100, Δidle 40 -> 60%.
        let p = cpu_percent_from_ticks(a, b).unwrap();
        assert!((p - 60.0).abs() < 1e-9, "got {p}");
        // Fully idle.
        let p = cpu_percent_from_ticks(a, CpuTicks { idle: 600, total: 600 }).unwrap();
        assert_eq!(p, 0.0);
        // No ticks between samples -> None, never 0.
        assert_eq!(cpu_percent_from_ticks(a, a), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn parse_meminfo_uses_memtotal_and_memavailable() {
        let text = "MemTotal:       16384000 kB\n\
                    MemFree:         1000000 kB\n\
                    MemAvailable:    4096000 kB\n\
                    Buffers:          123456 kB\n";
        let (used, total) = parse_meminfo(text).unwrap();
        assert_eq!(total, 16_384_000 * 1024);
        assert_eq!(used, (16_384_000 - 4_096_000) * 1024);
        // Missing MemAvailable -> None (no invented free figure).
        assert_eq!(parse_meminfo("MemTotal: 1000 kB\nMemFree: 10 kB\n"), None);
        // Missing MemTotal -> None.
        assert_eq!(parse_meminfo("MemAvailable: 10 kB\n"), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn parse_net_dev_sums_non_loopback_interfaces() {
        let text = "Inter-|   Receive                                                |  Transmit\n\
                    \x20face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n\
                    \x20   lo:   99999       9    0    0    0     0          0         0    88888       8    0    0    0     0       0          0\n\
                    \x20 eth0:    1000       1    0    0    0     0          0         0     2000       2    0    0    0     0       0          0\n\
                    \x20wlan0:     500       1    0    0    0     0          0         0      300       2    0    0    0     0       0          0\n";
        let (rx, tx) = parse_net_dev(text).unwrap();
        assert_eq!(rx, 1500); // 1000 + 500, loopback excluded.
        assert_eq!(tx, 2300); // 2000 + 300.
        // Only loopback present -> None (no measurement, not 0).
        let lo_only = "    lo: 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16\n";
        assert_eq!(parse_net_dev(lo_only), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn live_proc_files_parse_on_this_host() {
        let stat = std::fs::read_to_string("/proc/stat").expect("/proc/stat must exist on Linux");
        assert!(parse_proc_stat(&stat).is_some(), "aggregate cpu line must parse");
        let mem = std::fs::read_to_string("/proc/meminfo").expect("/proc/meminfo must exist");
        let (used, total) = parse_meminfo(&mem).expect("meminfo must parse");
        assert!(total > 0, "real total RAM must be positive");
        assert!(used <= total, "used {used} must not exceed total {total}");
        // /proc/net/dev may legitimately have only loopback -> None is fine.
        let net = std::fs::read_to_string("/proc/net/dev").expect("/proc/net/dev must exist");
        let _ = parse_net_dev(&net);
    }

    #[cfg(not(windows))]
    #[test]
    fn net_rate_needs_two_samples_for_a_real_delta() {
        // First call establishes the baseline (honest None), the second returns
        // a real, non-negative rate derived from the kernel counters.
        let _ = net_rate();
        std::thread::sleep(std::time::Duration::from_millis(50));
        match net_rate() {
            Some(n) => {
                assert!(n.rx_bytes_per_sec >= 0.0, "rx {}", n.rx_bytes_per_sec);
                assert!(n.tx_bytes_per_sec >= 0.0, "tx {}", n.tx_bytes_per_sec);
            }
            // No non-loopback interface at all -> honest None, not 0.
            None => assert!(parse_net_dev(&std::fs::read_to_string("/proc/net/dev").unwrap()).is_none()),
        }
    }
}
