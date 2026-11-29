use std::{
    ffi::{c_char, CString, OsStr},
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Component, Path, PathBuf},
};

extern "C" {
    fn atlas_open(fd: i32, path: *const c_char, directory: i32, scoped: i32) -> i32;
    fn atlas_peer_uid(fd: i32) -> i32;
    fn atlas_space(path: *const c_char) -> u64;
    fn atlas_birth(fd: i32) -> i64;
    fn atlas_disconnected(fd: i32) -> i32;
    fn geteuid() -> u32;
    pub fn flock(fd: i32, operation: i32) -> i32;
}

pub fn digest(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

pub fn uid() -> u32 {
    unsafe { geteuid() }
}

pub fn same_user(fd: i32) -> bool {
    unsafe { atlas_peer_uid(fd) == uid() as i32 }
}

pub fn disconnected(fd: i32) -> bool {
    unsafe { atlas_disconnected(fd) != 0 }
}

pub fn space(path: &Path) -> u64 {
    CString::new(path.as_os_str().as_bytes())
        .map(|p| unsafe { atlas_space(p.as_ptr()) })
        .unwrap_or(0)
}

pub fn birth(file: &File) -> i64 {
    unsafe { atlas_birth(file.as_raw_fd()) }
}

pub fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn open(fd: i32, path: &Path, directory: bool, scoped: bool) -> io::Result<File> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let raw = unsafe { atlas_open(fd, path.as_ptr(), i32::from(directory), i32::from(scoped)) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(raw) })
}

pub fn open_root(path: &Path) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    open(-100, path, true, false)
}

pub fn open_beneath(root: &File, path: &Path, directory: bool) -> io::Result<File> {
    if path.as_os_str().is_empty() && directory {
        return root.try_clone();
    }
    if !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    open(root.as_raw_fd(), path, directory, true)
}

pub fn readable(file: &File) -> io::Result<File> {
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // The proc descriptor names the already verified inode, even if its path is replaced.
    OpenOptions::new()
        .read(true)
        .custom_flags(0o4000)
        .open(fd_path(file))
}

pub fn read_bounded(file: &File, max: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    readable(file)?
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub dev: i64,
    pub ino: i64,
    pub size: i64,
    pub mtime: i64,
    pub ctime: i64,
}

impl From<Metadata> for Stamp {
    fn from(meta: Metadata) -> Self {
        Self {
            dev: meta.dev() as i64,
            ino: meta.ino() as i64,
            size: meta.len() as i64,
            mtime: meta
                .mtime()
                .saturating_mul(1_000_000_000)
                .saturating_add(meta.mtime_nsec()),
            ctime: meta
                .ctime()
                .saturating_mul(1_000_000_000)
                .saturating_add(meta.ctime_nsec()),
        }
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn path(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

pub fn directory_bytes(path: &Path) -> u64 {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let meta = fs::symlink_metadata(entry.path()).ok()?;
            let children = if meta.is_dir() {
                directory_bytes(&entry.path())
            } else {
                0
            };
            Some(meta.blocks() * 512 + children)
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_matches_the_blake3_empty_vector() {
        assert_eq!(
            hex(&digest(b"")),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
        );
    }

    #[test]
    fn descriptors_reject_relative_escape_and_cross_device_paths() {
        let fs_root = open_root(Path::new("/")).unwrap();
        assert!(open_beneath(&fs_root, Path::new("../tmp"), true).is_err());
        let temporary = open_root(Path::new("/tmp")).unwrap();
        if fs_root.metadata().unwrap().dev() != temporary.metadata().unwrap().dev() {
            let result = open_beneath(&fs_root, Path::new("tmp"), true);
            assert_eq!(result.unwrap_err().raw_os_error(), Some(18));
        }
    }
}

pub(crate) fn exchange(left: &Path, right: &Path) -> io::Result<()> {
    let from = std::ffi::CString::new(left.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(right.as_os_str().as_bytes())?;
    unsafe extern "C" {
        fn renameat2(
            oldfd: i32,
            oldpath: *const std::ffi::c_char,
            newfd: i32,
            newpath: *const std::ffi::c_char,
            flags: u32,
        ) -> i32;
    }
    if unsafe { renameat2(-100, from.as_ptr(), -100, to.as_ptr(), 2) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
