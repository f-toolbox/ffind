use anyhow::{Context, Result};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::matcher::RawType;

const DIRENT_BUF_SIZE: usize = 65536;
const NAME_OFFSET: usize = 19;
const _: () = assert!(
    std::mem::offset_of!(libc::dirent64, d_name) == NAME_OFFSET,
    "linux_dirent64 layout changed: d_name is no longer at offset 19"
);

#[derive(Clone, Copy)]
pub struct DirEntryView<'a> {
    pub name: &'a [u8],
    pub raw_type: RawType,
}

struct BufferedEntry {
    start: usize,
    len: usize,
    raw_type: RawType,
}

pub struct DirBuffer {
    names: Vec<u8>,
    entries: Vec<BufferedEntry>,
}

impl DirBuffer {
    pub fn new() -> Self {
        Self {
            names: Vec::new(),
            entries: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.names.clear();
        self.entries.clear();
    }

    pub fn entries(&self) -> impl Iterator<Item = DirEntryView<'_>> + '_ {
        self.entries.iter().map(|entry| DirEntryView {
            name: &self.names[entry.start..entry.start + entry.len],
            raw_type: entry.raw_type,
        })
    }
}

pub struct DirectoryReader {
    buffer: Vec<u8>,
    noatime: bool,
    current_fd: Option<OwnedFd>,
}

impl DirectoryReader {
    pub fn new() -> Self {
        Self {
            buffer: vec![0u8; DIRENT_BUF_SIZE],
            noatime: true,
            current_fd: None,
        }
    }

    pub fn dir_fd(&self) -> Option<RawFd> {
        self.current_fd.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub fn release_dir(&mut self) {
        self.current_fd = None;
    }

    pub fn read_entries_into(&mut self, path: &Path, out: &mut DirBuffer) -> Result<()> {
        out.clear();
        self.current_fd = None;

        let path_bytes = path.as_os_str().as_bytes();
        let c_path = CString::new(path_bytes).context("path contains null byte")?;

        let base_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        let mut flags = base_flags;
        if self.noatime {
            flags |= libc::O_NOATIME;
        }
        // # Safety: c_path is a valid null-terminated C string.
        let mut fd = unsafe { libc::open(c_path.as_ptr(), flags) };
        if fd < 0 {
            let last_error = std::io::Error::last_os_error();
            if self.noatime
                && matches!(
                    last_error.raw_os_error(),
                    Some(libc::EPERM)
                        | Some(libc::EINVAL)
                        | Some(libc::EOPNOTSUPP)
                        | Some(libc::ENOSYS)
                )
            {
                self.noatime = false;
                // # Safety: c_path is a valid null-terminated C string.
                fd = unsafe { libc::open(c_path.as_ptr(), base_flags) };
            }
        }

        if fd < 0 {
            let error = std::io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOENT) | Some(libc::ENOTDIR)
            ) {
                return Ok(());
            }
            return Err(error).context("failed to open directory");
        }

        // # Safety: fd is a freshly opened descriptor that is not owned elsewhere.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        fd = owned.as_raw_fd();
        self.current_fd = Some(owned);

        loop {
            // # Safety: fd is valid and buffer pointer is valid for DIRENT_BUF_SIZE bytes.
            let nread = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    fd,
                    self.buffer.as_mut_ptr(),
                    self.buffer.len(),
                )
            };

            if nread < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                self.current_fd = None;
                return Err(error).context("getdents64 syscall failed");
            }

            if nread == 0 {
                break;
            }

            let nread = nread as usize;
            let mut offset = 0;

            while offset < nread {
                if offset + NAME_OFFSET > nread {
                    break;
                }

                let reclen_bytes = [self.buffer[offset + 16], self.buffer[offset + 17]];
                let reclen = u16::from_ne_bytes(reclen_bytes) as usize;
                if reclen == 0 || offset + reclen > nread {
                    break;
                }

                let d_type = self.buffer[offset + 18];
                let name_start = offset + NAME_OFFSET;
                let record_end = offset + reclen;

                let mut name_end = name_start;
                while name_end < record_end && self.buffer[name_end] != 0 {
                    name_end += 1;
                }

                let name = &self.buffer[name_start..name_end];

                offset += reclen;

                if name == b"." || name == b".." {
                    continue;
                }

                let raw_type = match d_type {
                    libc::DT_DIR => RawType::Directory,
                    libc::DT_REG => RawType::File,
                    libc::DT_LNK => RawType::Symlink,
                    libc::DT_UNKNOWN => resolve_unknown_type(fd, name),
                    _ => RawType::Other,
                };

                let start = out.names.len();
                out.names.extend_from_slice(name);
                out.entries.push(BufferedEntry {
                    start,
                    len: name.len(),
                    raw_type,
                });
            }
        }

        Ok(())
    }
}

fn resolve_unknown_type(dir_fd: libc::c_int, name: &[u8]) -> RawType {
    if name.contains(&0) {
        return RawType::Other;
    }
    let mut stack_name = [0u8; 256];
    let heap_name;
    let name_ptr: *const libc::c_char = if name.len() < stack_name.len() {
        stack_name[..name.len()].copy_from_slice(name);
        stack_name[name.len()] = 0;
        stack_name.as_ptr().cast()
    } else {
        let Ok(c_name) = CString::new(name) else {
            return RawType::Other;
        };
        heap_name = c_name;
        heap_name.as_ptr()
    };

    let mut stat_buf: libc::stat = unsafe { std::mem::zeroed() };
    loop {
        // # Safety: dir_fd is a valid directory descriptor and name_ptr is null-terminated.
        let res =
            unsafe { libc::fstatat(dir_fd, name_ptr, &mut stat_buf, libc::AT_SYMLINK_NOFOLLOW) };
        if res == 0 {
            break;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return RawType::Other;
    }

    match stat_buf.st_mode & libc::S_IFMT {
        libc::S_IFDIR => RawType::Directory,
        libc::S_IFREG => RawType::File,
        libc::S_IFLNK => RawType::Symlink,
        _ => RawType::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_current_directory() {
        let mut reader = DirectoryReader::new();
        let mut entries = DirBuffer::new();
        let mut found_cargo_toml = false;
        let mut found_src = false;

        reader
            .read_entries_into(Path::new("."), &mut entries)
            .unwrap();
        assert!(reader.dir_fd().is_some());
        for entry in entries.entries() {
            if entry.name == b"Cargo.toml" && entry.raw_type == RawType::File {
                found_cargo_toml = true;
            }
            if entry.name == b"src" && entry.raw_type == RawType::Directory {
                found_src = true;
            }
        }
        reader.release_dir();
        assert!(reader.dir_fd().is_none());

        assert!(found_cargo_toml);
        assert!(found_src);
    }

    #[test]
    fn test_resolve_unknown_type_fstatat_fallback() {
        let c_dir = CString::new(".").unwrap();
        let fd = unsafe {
            libc::open(
                c_dir.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(fd >= 0);
        assert_eq!(resolve_unknown_type(fd, b"Cargo.toml"), RawType::File);
        assert_eq!(resolve_unknown_type(fd, b"src"), RawType::Directory);
        assert_eq!(
            resolve_unknown_type(fd, b"does-not-exist-ffind"),
            RawType::Other
        );
        unsafe {
            libc::close(fd);
        }
    }

    #[test]
    fn test_missing_directory_reads_empty() {
        let mut reader = DirectoryReader::new();
        let mut entries = DirBuffer::new();
        reader
            .read_entries_into(
                Path::new("/nonexistent-ffind-directory-probe"),
                &mut entries,
            )
            .unwrap();
        assert_eq!(entries.entries().count(), 0);
        assert!(reader.dir_fd().is_none());
    }
}
