use anyhow::{Context, Result};
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub struct FileMeta {
    pub size: u64,
    pub mtime_sec: i64,
    pub mode: u32,
    pub is_executable: bool,
    pub uid: u32,
}

#[allow(clippy::unnecessary_cast)]
fn meta_from_stat(stat: &libc::stat) -> FileMeta {
    let mode = stat.st_mode as u32;
    FileMeta {
        size: stat.st_size as u64,
        mtime_sec: stat.st_mtime as i64,
        mode,
        is_executable: (mode & 0o111) != 0,
        uid: stat.st_uid,
    }
}

fn query_fstatat_cstr(dir_fd: RawFd, c_name: &CStr, follow_symlinks: bool) -> Result<FileMeta> {
    let flags = if follow_symlinks {
        0
    } else {
        libc::AT_SYMLINK_NOFOLLOW
    };
    let mut stat_buf: libc::stat = unsafe { std::mem::zeroed() };

    loop {
        // # Safety: dir_fd is valid and c_name is a valid null-terminated C string.
        let res = unsafe { libc::fstatat(dir_fd, c_name.as_ptr(), &mut stat_buf, flags) };
        if res == 0 {
            return Ok(meta_from_stat(&stat_buf));
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(error).context("fstatat syscall failed");
    }
}

#[cfg(test)]
fn query_fstatat(path: &Path, follow_symlinks: bool) -> Result<FileMeta> {
    let path_bytes = path.as_os_str().as_bytes();
    let c_path = CString::new(path_bytes).context("path contains null byte")?;
    query_fstatat_cstr(libc::AT_FDCWD, &c_path, follow_symlinks)
}

#[cfg(test)]
pub fn query_fstatat_at(dir_fd: RawFd, name: &[u8], follow_symlinks: bool) -> Result<FileMeta> {
    let c_name = CString::new(name).context("path contains null byte")?;
    query_fstatat_cstr(dir_fd, &c_name, follow_symlinks)
}

fn query_statx_cstr(dir_fd: RawFd, c_name: &CStr, follow_symlinks: bool) -> Result<FileMeta> {
    let mask = libc::STATX_MODE | libc::STATX_SIZE | libc::STATX_MTIME | libc::STATX_UID;
    let flags = if follow_symlinks {
        0
    } else {
        libc::AT_SYMLINK_NOFOLLOW
    };

    loop {
        let mut statx_buf: libc::statx = unsafe { std::mem::zeroed() };
        // # Safety: c_name is a valid null-terminated C string and statx_buf is valid.
        let res = unsafe {
            libc::syscall(
                libc::SYS_statx,
                dir_fd,
                c_name.as_ptr(),
                flags,
                mask,
                &mut statx_buf as *mut libc::statx,
            )
        };

        if res == 0 {
            let mode = statx_buf.stx_mode as u32;
            let is_executable = (mode & 0o111) != 0;
            return Ok(FileMeta {
                size: statx_buf.stx_size,
                mtime_sec: statx_buf.stx_mtime.tv_sec,
                mode,
                is_executable,
                uid: statx_buf.stx_uid,
            });
        }

        let statx_error = io::Error::last_os_error();
        if statx_error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return query_fstatat_cstr(dir_fd, c_name, follow_symlinks).map_err(|fallback_error| {
            anyhow::anyhow!(
                "statx failed ({statx_error}); fstatat fallback failed: {fallback_error}"
            )
        });
    }
}

pub fn query_statx(path: &Path, follow_symlinks: bool) -> Result<FileMeta> {
    let path_bytes = path.as_os_str().as_bytes();
    let c_path = CString::new(path_bytes).context("path contains null byte")?;
    query_statx_cstr(libc::AT_FDCWD, &c_path, follow_symlinks)
}

pub fn query_statx_at(dir_fd: RawFd, name: &[u8], follow_symlinks: bool) -> Result<FileMeta> {
    let c_name = CString::new(name).context("path contains null byte")?;
    query_statx_cstr(dir_fd, &c_name, follow_symlinks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn test_query_statx_current_file() {
        let meta = query_statx(Path::new("Cargo.toml"), false).unwrap();
        assert!(meta.size > 0);
        assert!(meta.mtime_sec > 0);
        assert!(meta.mode > 0);
    }

    #[test]
    fn test_query_fstatat_matches_statx() {
        let direct = query_fstatat(Path::new("Cargo.toml"), false).unwrap();
        let statx = query_statx(Path::new("Cargo.toml"), false).unwrap();
        assert_eq!(direct.size, statx.size);
        assert_eq!(direct.mtime_sec, statx.mtime_sec);
        assert_eq!(direct.mode, statx.mode);
        assert_eq!(direct.is_executable, statx.is_executable);
        assert_eq!(direct.uid, statx.uid);
    }

    #[test]
    fn test_query_statx_at_matches_path_variant() {
        let dir = std::fs::File::open(".").unwrap();
        let direct = query_statx(Path::new("Cargo.toml"), false).unwrap();
        let relative = query_statx_at(dir.as_raw_fd(), b"Cargo.toml", false).unwrap();
        let fallback = query_fstatat_at(dir.as_raw_fd(), b"Cargo.toml", false).unwrap();
        assert_eq!(direct.size, relative.size);
        assert_eq!(direct.mtime_sec, relative.mtime_sec);
        assert_eq!(direct.mode, relative.mode);
        assert_eq!(direct.uid, relative.uid);
        assert_eq!(direct.size, fallback.size);
        assert_eq!(direct.mode, fallback.mode);
    }

    #[test]
    fn test_query_fstatat_symlink_follow() {
        let base = std::env::temp_dir().join(format!("ffind_statx_link_{}", std::process::id()));
        let _ = std::fs::remove_file(&base);
        let target = base.with_extension("target");
        let _ = std::fs::remove_file(&target);
        std::fs::write(&target, b"x").unwrap();
        std::os::unix::fs::symlink(&target, &base).unwrap();

        let no_follow = query_fstatat(&base, false).unwrap();
        assert_eq!(no_follow.mode & libc::S_IFMT, libc::S_IFLNK);
        let follow = query_fstatat(&base, true).unwrap();
        assert_eq!(follow.mode & libc::S_IFMT, libc::S_IFREG);

        let _ = std::fs::remove_file(&base);
        let _ = std::fs::remove_file(&target);
    }

    #[test]
    fn test_query_statx_missing_file_falls_back_to_error() {
        let err = match query_statx(Path::new("/nonexistent/ffind-statx-probe"), false) {
            Ok(_) => panic!("missing file must fail"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("fstatat fallback failed"), "{err}");
    }
}
