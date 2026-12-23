//! OS helpers for the download queue — the disk-space half of
//! `E:/MediaHub/src-tauri/src/system.rs` (the sysinfo-based CPU/RAM/network
//! sampling is not ported here; the UI line stays for M2).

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
}
