//! Fd-relative opens that never follow a symlink. The caller passes a
//! physically resolved path (no links, no `..`), so meeting a link here means
//! the tree changed after the grant check, and the open fails.

use std::ffi::{CString, OsStr, OsString};
use std::fs::{File, Permissions};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd as _, FromRawFd as _, IntoRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};

#[cfg(any(target_os = "linux", target_os = "android"))]
const SEARCH: libc::c_int = libc::O_PATH;
#[cfg(target_vendor = "apple")]
const SEARCH: libc::c_int = libc::O_SEARCH;
#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
const SEARCH: libc::c_int = libc::O_RDONLY;

fn cstring(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}

fn check(status: libc::c_int) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn openat(dir: libc::c_int, name: &OsStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    let name = cstring(name)?;
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `name` is NUL-terminated; the mode is read only with `O_CREAT`.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), flags, 0o666 as libc::c_uint) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: `openat` just returned this descriptor and nothing else owns it.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

/// Descend the resolved `path` once, holding each directory while opening or
/// creating the next, so none can be swapped in between. `may_create` is asked
/// at the first missing directory, before anything has been created.
pub(super) fn create_dir_all(
    path: &Path,
    may_create: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let flags = SEARCH | libc::O_DIRECTORY;
    let mut dir = openat(libc::AT_FDCWD, OsStr::new("/"), flags)?;
    let mut reached = PathBuf::from("/");
    let mut may_create = Some(may_create);
    for component in path.components() {
        let name = match component {
            Component::RootDir => continue,
            Component::Normal(name) => name,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected a resolved absolute path",
                ));
            }
        };
        reached.push(name);
        dir = match openat(dir.as_raw_fd(), name, flags) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(check) = may_create.take() {
                    check(&reached)?;
                }
                match mkdirat(dir.as_raw_fd(), name) {
                    Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                        return Err(error);
                    }
                    _ => openat(dir.as_raw_fd(), name, flags)?,
                }
            }
            opened => opened?,
        };
    }
    Ok(())
}

fn mkdirat(dir: libc::c_int, name: &OsStr) -> io::Result<()> {
    let name = cstring(name)?;
    // SAFETY: `name` is NUL-terminated.
    check(unsafe { libc::mkdirat(dir, name.as_ptr(), 0o777) })
}

/// The directory holding an entry, pinned by descriptor, plus the entry name.
pub(super) struct Entry {
    dir: OwnedFd,
    name: OsString,
}

impl Entry {
    /// Walk the absolute `path` one component at a time, refusing symlinks.
    /// The root directory itself is entry `.` of itself.
    pub(super) fn pin(path: &Path) -> io::Result<Self> {
        let mut dir = openat(libc::AT_FDCWD, OsStr::new("/"), SEARCH | libc::O_DIRECTORY)?;
        let mut names = Vec::new();
        for component in path.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(name) => names.push(name),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "expected a resolved absolute path",
                    ));
                }
            }
        }
        let name = names.pop().unwrap_or_else(|| OsStr::new("."));
        for parent in names {
            dir = openat(dir.as_raw_fd(), parent, SEARCH | libc::O_DIRECTORY)?;
        }
        Ok(Self {
            dir,
            name: name.to_owned(),
        })
    }

    /// The pinned parent and entry name, for `*at` calls.
    pub(super) fn raw(&self) -> (RawFd, &OsStr) {
        (self.dir.as_raw_fd(), &self.name)
    }

    pub(super) fn mkdir(&self) -> io::Result<()> {
        mkdirat(self.dir.as_raw_fd(), &self.name)
    }

    /// Hard-link `self` (never following it) as `link`.
    pub(super) fn hard_link(&self, link: &Self) -> io::Result<()> {
        let from = cstring(&self.name)?;
        let to = cstring(&link.name)?;
        // SAFETY: both names are NUL-terminated and both fds are live.
        check(unsafe {
            libc::linkat(
                self.dir.as_raw_fd(),
                from.as_ptr(),
                link.dir.as_raw_fd(),
                to.as_ptr(),
                0,
            )
        })
    }

    pub(super) fn symlink(&self, target: &Path) -> io::Result<()> {
        let target = cstring(target.as_os_str())?;
        let name = cstring(&self.name)?;
        // SAFETY: both strings are NUL-terminated and the fd is live.
        check(unsafe { libc::symlinkat(target.as_ptr(), self.dir.as_raw_fd(), name.as_ptr()) })
    }

    pub(super) fn rename(&self, to: &Self) -> io::Result<()> {
        let from = cstring(&self.name)?;
        let dest = cstring(&to.name)?;
        // SAFETY: both names are NUL-terminated and both fds are live.
        check(unsafe {
            libc::renameat(
                self.dir.as_raw_fd(),
                from.as_ptr(),
                to.dir.as_raw_fd(),
                dest.as_ptr(),
            )
        })
    }

    /// Set the entry's mode without opening it, for when the current mode
    /// allows no open. A symlink swapped in is never followed.
    #[allow(clippy::unnecessary_cast)]
    pub(super) fn chmod(&self, permissions: &Permissions) -> io::Result<()> {
        let name = cstring(&self.name)?;
        // SAFETY: `name` is NUL-terminated and the fd is live.
        let changed = check(unsafe {
            libc::fchmodat(
                self.dir.as_raw_fd(),
                name.as_ptr(),
                (permissions.mode() & 0o7777) as libc::mode_t,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        });
        // Some C libraries and kernels do not implement the no-follow flag.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Err(error) = &changed
            && matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::ENOSYS))
        {
            return self.chmod_pinned(permissions);
        }
        changed
    }

    /// Change the mode of exactly the object pinned by an `O_PATH` descriptor,
    /// through `/proc`; without `/proc` this fails and nothing changes.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn chmod_pinned(&self, permissions: &Permissions) -> io::Result<()> {
        let pinned = self.open(libc::O_PATH)?;
        if pinned.metadata()?.file_type().is_symlink() {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        let path = format!("/proc/self/fd/{}", pinned.as_raw_fd());
        std::fs::set_permissions(path, permissions.clone())
    }

    pub(super) fn open(&self, flags: libc::c_int) -> io::Result<File> {
        openat(self.dir.as_raw_fd(), &self.name, flags).map(File::from)
    }

    /// `(device, inode)` of the entry itself, never following it.
    #[allow(clippy::unnecessary_cast)]
    pub(super) fn identity(&self) -> io::Result<(u64, u64)> {
        let name = cstring(&self.name)?;
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `name` is NUL-terminated and `stat` is writable storage.
        let status = unsafe {
            libc::fstatat(
                self.dir.as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful `fstatat` initialized the structure.
        let stat = unsafe { stat.assume_init() };
        Ok((stat.st_dev as u64, stat.st_ino as u64))
    }

    /// Visit the names inside this entry, which must be a real directory.
    pub(super) fn read_dir(
        &self,
        mut visit: impl FnMut(OsString) -> io::Result<bool>,
    ) -> io::Result<()> {
        let fd = openat(
            self.dir.as_raw_fd(),
            &self.name,
            libc::O_RDONLY | libc::O_DIRECTORY,
        )?;
        let stream = DirStream::new(fd)?;
        loop {
            clear_errno();
            // SAFETY: the stream is open and used only by this thread.
            let entry = unsafe { libc::readdir(stream.0) };
            if entry.is_null() {
                let error = io::Error::last_os_error();
                return match error.raw_os_error() {
                    Some(0) | None => Ok(()),
                    _ => Err(error),
                };
            }
            // SAFETY: `d_name` is NUL-terminated and lives until the next call.
            let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
            let name = name.to_bytes();
            if name != b"." && name != b".." && !visit(OsString::from_vec(name.to_vec()))? {
                return Ok(());
            }
        }
    }
}

struct DirStream(*mut libc::DIR);

impl DirStream {
    fn new(fd: OwnedFd) -> io::Result<Self> {
        let raw = fd.into_raw_fd();
        // SAFETY: `raw` is an open directory descriptor we own.
        let stream = unsafe { libc::fdopendir(raw) };
        if stream.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: a failed `fdopendir` leaves ownership with us.
            unsafe { libc::close(raw) };
            Err(error)
        } else {
            Ok(Self(stream))
        }
    }
}

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: the stream owns its descriptor and is closed exactly once.
        unsafe { libc::closedir(self.0) };
    }
}

fn clear_errno() {
    // SAFETY: each returns this thread's writable errno slot.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        *libc::__errno_location() = 0;
    }
    // SAFETY: as above.
    #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
    unsafe {
        *libc::__error() = 0;
    }
}
