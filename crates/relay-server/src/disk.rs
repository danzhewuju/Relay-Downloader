//! Minimal free-space probe (no external crate).

use std::io;
use std::path::Path;

#[cfg(windows)]
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut available_to_caller: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    // SAFETY: all three pointers are valid for the duration of the call and the
    // path is a null-terminated UTF-16 buffer.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available_to_caller,
            &mut total,
            &mut total_free,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(available_to_caller)
    }
}

#[cfg(unix)]
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: `statvfs` is given a valid C string and a properly aligned struct.
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
}

#[cfg(not(any(windows, unix)))]
pub fn free_bytes(_path: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "free space probe is not implemented on this platform",
    ))
}

/// Require `needed` bytes (plus the configured reserve) to be available.
pub fn ensure_space(path: &Path, needed: u64, reserve: u64) -> Result<(), String> {
    let free = free_bytes(path).map_err(|error| format!("无法读取磁盘剩余空间：{error}"))?;
    let required = needed.saturating_add(reserve);
    if free < required {
        return Err(format!(
            "磁盘剩余空间不足：需要至少 {}，当前可用 {}",
            relay_protocol::format_size(required),
            relay_protocol::format_size(free)
        ));
    }
    Ok(())
}
