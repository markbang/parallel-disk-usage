use crate::os_string_display::OsStringDisplay;
use std::{
    ffi::{CStr, CString, OsStr, OsString},
    fs::{File, Metadata, read_dir, symlink_metadata},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path, PathBuf},
    sync::Arc,
};

/// Switch to `dirfd`-relative syscalls well before Linux's 4096-byte `PATH_MAX`.
const DEEP_PATH_THRESHOLD: usize = 3072;

#[derive(Debug)]
pub struct WalkPath {
    pub path: PathBuf,
    parent: Option<(Arc<OwnedFd>, OsString)>,
}

impl WalkPath {
    pub fn root(path: PathBuf) -> Self {
        WalkPath { path, parent: None }
    }
}

fn c_name(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

fn symlink_metadata_at(dir_fd: RawFd, name: &OsStr) -> io::Result<Metadata> {
    let cname = c_name(name)?;
    // SAFETY: `cname` is NUL-terminated. `O_PATH | O_NOFOLLOW` opens the inode itself
    // (including symlinks, FIFOs, sockets, and mode-000 entries) without permissions on it.
    let fd = unsafe {
        libc::openat(
            dir_fd,
            cname.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a valid newly opened file descriptor owned exclusively here.
    let file = unsafe { File::from_raw_fd(fd) };
    file.metadata()
}

fn openat_dir(dir_fd: RawFd, name: &OsStr, no_follow: bool) -> io::Result<OwnedFd> {
    let cname = c_name(name)?;
    let mut flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    if no_follow {
        flags |= libc::O_NOFOLLOW;
    }
    // SAFETY: `cname` is NUL-terminated; return value is checked before wrapping in `OwnedFd`.
    let fd = unsafe { libc::openat(dir_fd, cname.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a valid newly opened file descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Resolves the parent directory fd and final entry name component-by-component so even a
/// `root` path that already exceeds `PATH_MAX` can be inspected with `lstat` semantics.
fn open_deep_parent(path: &Path) -> io::Result<(OwnedFd, OsString)> {
    let mut components = path.components().peekable();
    let base = if matches!(components.peek(), Some(Component::RootDir)) {
        let _ = components.next();
        OsStr::new("/")
    } else {
        OsStr::new(".")
    };
    let mut cur = openat_dir(libc::AT_FDCWD, base, false)?;
    let rest: Vec<Component<'_>> = components
        .filter(|component| !matches!(component, Component::CurDir))
        .collect();
    let Some((last, ancestors)) = rest.split_last() else {
        return Ok((cur, OsString::from(".")));
    };
    for component in ancestors {
        let step = match component {
            Component::ParentDir => OsStr::new(".."),
            Component::Normal(name) => name,
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
        };
        cur = openat_dir(cur.as_raw_fd(), step, false)?;
    }
    let target = match last {
        Component::ParentDir => OsString::from(".."),
        Component::Normal(name) => (*name).to_os_string(),
        Component::RootDir | Component::CurDir | Component::Prefix(_) => {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
    };
    Ok((cur, target))
}

pub fn symlink_metadata_node(node: &WalkPath) -> io::Result<Metadata> {
    if let Some((parent_fd, name)) = &node.parent {
        return symlink_metadata_at(parent_fd.as_raw_fd(), name);
    }
    match symlink_metadata(&node.path) {
        Err(err) if err.raw_os_error() == Some(libc::ENAMETOOLONG) => {
            let (parent_fd, name) = open_deep_parent(&node.path)?;
            symlink_metadata_at(parent_fd.as_raw_fd(), &name)
        }
        other => other,
    }
}

pub fn symlink_metadata_path(path: &Path) -> io::Result<Metadata> {
    match symlink_metadata(path) {
        Err(err) if err.raw_os_error() == Some(libc::ENAMETOOLONG) => {
            let (parent_fd, name) = open_deep_parent(path)?;
            symlink_metadata_at(parent_fd.as_raw_fd(), &name)
        }
        other => other,
    }
}

struct DirStream(*mut libc::DIR);

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: `self.0` was created by `fdopendir` and has not been closed yet.
        unsafe {
            libc::closedir(self.0);
        }
    }
}

pub fn read_dir_children<F>(
    node: &WalkPath,
    mut on_entry_error: F,
) -> io::Result<Vec<(OsStringDisplay, WalkPath)>>
where
    F: FnMut(io::Error),
{
    if node.parent.is_none() && node.path.as_os_str().len() < DEEP_PATH_THRESHOLD {
        match read_dir(&node.path) {
            Ok(entries) => {
                let mut children = Vec::new();
                for entry in entries {
                    match entry {
                        Ok(entry) => {
                            let name = OsStringDisplay::from(entry.file_name());
                            let child_path = node.path.join(&name.0);
                            children.push((
                                name,
                                WalkPath {
                                    path: child_path,
                                    parent: None,
                                },
                            ));
                        }
                        Err(err) => on_entry_error(err),
                    }
                }
                return Ok(children);
            }
            Err(err) if err.raw_os_error() == Some(libc::ENAMETOOLONG) => {}
            Err(err) => return Err(err),
        }
    }

    let dir_fd = if let Some((parent_fd, name)) = &node.parent {
        openat_dir(parent_fd.as_raw_fd(), name, true)?
    } else {
        match openat_dir(libc::AT_FDCWD, node.path.as_os_str(), true) {
            Err(err) if err.raw_os_error() == Some(libc::ENAMETOOLONG) => {
                let (parent_fd, name) = open_deep_parent(&node.path)?;
                openat_dir(parent_fd.as_raw_fd(), &name, true)?
            }
            other => other?,
        }
    };

    // Duplicate `dir_fd` for `fdopendir` because `closedir` closes the stream's descriptor.
    // SAFETY: `dir_fd` is a valid open directory fd.
    let stream_fd = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if stream_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `stream_fd` is a dedicated open directory fd transferred to `fdopendir`.
    let dirp = unsafe { libc::fdopendir(stream_fd) };
    if dirp.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so `stream_fd` is still owned by us.
        unsafe {
            libc::close(stream_fd);
        }
        return Err(err);
    }
    let stream = DirStream(dirp);

    let mut names = Vec::new();
    loop {
        // SAFETY: `__errno_location` returns the thread-local `errno` pointer; `stream.0` is
        // accessed exclusively on this thread.
        let entry = unsafe {
            *libc::__errno_location() = 0;
            libc::readdir(stream.0)
        };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error().unwrap_or(0) != 0 {
                on_entry_error(err);
            }
            break;
        }
        // SAFETY: `entry` points to a valid `dirent` with NUL-terminated `d_name` until the next `readdir`/`closedir`.
        let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(OsStringDisplay::from(
            OsStr::from_bytes(bytes).to_os_string(),
        ));
    }
    drop(stream);

    let shared_fd = (!names.is_empty()).then(|| Arc::new(dir_fd));
    let children = names
        .into_iter()
        .map(|name| {
            let child_path = node.path.join(&name.0);
            let parent = shared_fd
                .as_ref()
                .map(|fd| (Arc::clone(fd), name.0.clone()));
            (
                name,
                WalkPath {
                    path: child_path,
                    parent,
                },
            )
        })
        .collect();
    Ok(children)
}
