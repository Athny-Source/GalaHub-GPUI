//! OS helpers ported from `E:/MediaHub/src-tauri/src/system.rs` without the
//! `sysinfo` crate: disk free space (`GetDiskFreeSpaceExW`) for the download
//! guard, and live CPU/RAM (`GetSystemTimes` / `GlobalMemoryStatusEx`) for
//! the Home footer (U3). Network throughput is not ported yet.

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

/// Non-Windows: no live probe ported yet — honest `None` (guard skipped).
#[cfg(not(windows))]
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
        None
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_bytes_for_a_real_directory_is_positive() {
        let dir = std::env::temp_dir();
        match free_bytes_for(&dir) {
            Some(free) => assert!(free > 0, "free bytes must be positive, got {free}"),
            None => assert!(!cfg!(windows), "Windows must report free space for {}", dir.display()),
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
}
