//! Free space on the file system of a folder.

use std::io;
use std::path::Path;

/// Bytes an unprivileged process may still write on the file system that holds `dir`
/// (on Unix `f_bavail * f_frsize`, so the root reserve is not counted).
///
/// # Errors
///
/// When the folder does not exist or the system call fails.
#[allow(unsafe_code, reason = "one system call, no safe wrapper in std")]
pub fn free_space(dir: &Path) -> io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let mut st = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
        // SAFETY: `path` is a valid NUL-terminated string and `st` is writable memory of
        // the right type; statvfs fills it in when it returns 0.
        let rc = unsafe { libc::statvfs(path.as_ptr(), st.as_mut_ptr()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: statvfs returned 0, so the struct is initialised.
        let st = unsafe { st.assume_init() };
        #[allow(clippy::unnecessary_cast, reason = "the field types differ by target")]
        Ok((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free = 0u64;
        // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call; the
        // two optional out pointers may be null, and `free` is a valid u64 to write.
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &raw mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(free)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = dir;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reports_some_space_for_a_real_folder() {
        let dir = std::env::temp_dir();
        assert!(super::free_space(&dir).is_ok_and(|n| n > 0));
        assert!(super::free_space(&dir.join("does-not-exist-qulight")).is_err());
    }
}
