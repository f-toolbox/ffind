use anyhow::{Context, Result};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub struct FileMeta {
    pub size: u64,
    pub mtime_sec: i64,
    pub mode: u32,
    pub is_executable: bool,
    pub uid: u32,
}

pub fn query_statx(path: &Path, follow_symlinks: bool) -> Result<FileMeta> {
    let path_bytes = path.as_os_str().as_bytes();
    let c_path = CString::new(path_bytes).context("path contains null byte")?;

    let mask = libc::STATX_MODE | libc::STATX_SIZE | libc::STATX_MTIME | libc::STATX_UID;

    let flags = if follow_symlinks {
        0
    } else {
        libc::AT_SYMLINK_NOFOLLOW
    };

    let mut statx_buf: libc::statx = unsafe { std::mem::zeroed() };
    // # Safety: c_path is a valid null-terminated C string and statx_buf pointer is aligned and valid.
    let res = unsafe {
        libc::syscall(
            libc::SYS_statx,
            libc::AT_FDCWD,
            c_path.as_ptr(),
            flags,
            mask,
            &mut statx_buf as *mut libc::statx,
        )
    };

    if res != 0 {
        return Err(std::io::Error::last_os_error()).context("statx syscall failed");
    }

    let mode = statx_buf.stx_mode as u32;
    let is_executable = (mode & 0o111) != 0;

    Ok(FileMeta {
        size: statx_buf.stx_size,
        mtime_sec: statx_buf.stx_mtime.tv_sec,
        mode,
        is_executable,
        uid: statx_buf.stx_uid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_query_statx_current_file() {
        let meta = query_statx(Path::new("Cargo.toml"), false).unwrap();
        assert!(meta.size > 0);
        assert!(meta.mtime_sec > 0);
        assert!(meta.mode > 0);
    }
}
