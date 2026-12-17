//! Platform directory listing. On Windows this calls FindFirstFileExW with
//! FIND_FIRST_EX_LARGE_FETCH, which fetches big batches per SMB round trip.

use crate::segment::RawEntry;
use std::io;

pub const ATTR_REPARSE: u32 = 0x400;

/// One directory's children. `name` only, no path.
pub fn list_dir(path: &str) -> io::Result<Vec<RawEntry>> {
    imp::list_dir(path)
}

/// Id of the calling thread, used by the watchdog to cancel blocked I/O.
pub fn current_thread_id() -> u32 {
    imp::current_thread_id()
}

/// Ask the OS to abort a synchronous I/O call that thread `tid` is blocked in.
/// Best effort: returns false when it could not be done.
pub fn cancel_thread_io(tid: u32) -> bool {
    imp::cancel_thread_io(tid)
}

/// FILETIME ticks (100 ns since 1601-01-01 UTC) for "now".
pub fn now_filetime() -> i64 {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    unix_to_filetime(d.as_secs() as i64, d.subsec_nanos())
}

pub const FILETIME_UNIX_EPOCH: i64 = 116_444_736_000_000_000;

pub fn unix_to_filetime(secs: i64, nanos: u32) -> i64 {
    FILETIME_UNIX_EPOCH + secs * 10_000_000 + (nanos / 100) as i64
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentThreadId, OpenThread, THREAD_TERMINATE};
    use windows_sys::Win32::System::IO::CancelSynchronousIo;

    /// `\\?\` prefixed search pattern so paths longer than 260 characters work.
    fn pattern(path: &str) -> Vec<u16> {
        let p = path.trim_end_matches(['\\', '/']).replace('/', "\\");
        let long = if let Some(rest) = p.strip_prefix(r"\\?\") {
            format!(r"\\?\{rest}")
        } else if let Some(rest) = p.strip_prefix(r"\\") {
            format!(r"\\?\UNC\{rest}")
        } else {
            format!(r"\\?\{p}")
        };
        format!("{long}\\*").encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn ft(t: windows_sys::Win32::Foundation::FILETIME) -> i64 {
        ((t.dwHighDateTime as i64) << 32) | t.dwLowDateTime as i64
    }

    pub fn list_dir(path: &str) -> io::Result<Vec<RawEntry>> {
        let pat = pattern(path);
        let mut out = Vec::new();
        unsafe {
            let mut data: WIN32_FIND_DATAW = std::mem::zeroed();
            let h = FindFirstFileExW(
                pat.as_ptr(),
                FindExInfoBasic,
                &mut data as *mut _ as *mut core::ffi::c_void,
                FindExSearchNameMatch,
                std::ptr::null(),
                FIND_FIRST_EX_LARGE_FETCH,
            );
            if h == INVALID_HANDLE_VALUE {
                let e = GetLastError();
                if e == ERROR_FILE_NOT_FOUND {
                    return Ok(out);
                }
                return Err(io::Error::from_raw_os_error(e as i32));
            }
            loop {
                let len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
                let name = String::from_utf16_lossy(&data.cFileName[..len]);
                if name != "." && name != ".." {
                    out.push(RawEntry {
                        name,
                        size: ((data.nFileSizeHigh as u64) << 32) | data.nFileSizeLow as u64,
                        modified: ft(data.ftLastWriteTime),
                        created: ft(data.ftCreationTime),
                        attrs: data.dwFileAttributes,
                    });
                }
                if FindNextFileW(h, &mut data) == 0 {
                    let e = GetLastError();
                    FindClose(h);
                    if e == ERROR_NO_MORE_FILES {
                        break;
                    }
                    return Err(io::Error::from_raw_os_error(e as i32));
                }
            }
        }
        Ok(out)
    }

    pub fn current_thread_id() -> u32 {
        unsafe { GetCurrentThreadId() }
    }

    pub fn cancel_thread_io(tid: u32) -> bool {
        unsafe {
            let h = OpenThread(THREAD_TERMINATE, 0, tid);
            if h.is_null() {
                return false;
            }
            let ok = CancelSynchronousIo(h) != 0;
            CloseHandle(h);
            ok
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    use crate::segment::{ATTR_DIR, ATTR_HIDDEN};

    pub fn list_dir(path: &str) -> io::Result<Vec<RawEntry>> {
        let mut out = Vec::new();
        for de in std::fs::read_dir(path)? {
            let de = de?;
            let name = de.file_name().to_string_lossy().into_owned();
            let md = match de.path().symlink_metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let to_ft = |t: io::Result<std::time::SystemTime>| {
                t.ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| unix_to_filetime(d.as_secs() as i64, d.subsec_nanos()))
                    .unwrap_or(0)
            };
            let mut attrs = 0;
            if md.is_dir() {
                attrs |= ATTR_DIR;
            }
            if md.file_type().is_symlink() {
                attrs |= ATTR_REPARSE;
            }
            if name.starts_with('.') {
                attrs |= ATTR_HIDDEN;
            }
            out.push(RawEntry {
                size: if md.is_dir() { 0 } else { md.len() },
                modified: to_ft(md.modified()),
                created: to_ft(md.created()),
                attrs,
                name,
            });
        }
        Ok(out)
    }

    pub fn current_thread_id() -> u32 {
        0
    }

    pub fn cancel_thread_io(_tid: u32) -> bool {
        false
    }
}
