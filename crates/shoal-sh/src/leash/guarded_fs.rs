//! The filesystem port builtins use under a restricted principal: every
//! access is re-checked against the grants at the moment it happens, on the
//! path the OS will really reach (site/content/internals/security-threat-model.md).
//!
//! Planning-time checks judge the tree as it was before the program ran. A
//! symlink made or swapped afterwards is caught here: the path is resolved,
//! the resolved path is matched, and it is then opened component by component
//! refusing symlinks.

mod at;

use crate::leash::{FsAccess, Policy, resolve_physical};
use crate::value::{Fs, ReadSeek};
use std::fs;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};

/// The error payload of a refused access, so callers can tell a leash denial
/// from an OS `EACCES`.
#[derive(Debug)]
pub(crate) struct LeashDenied(String);

impl std::fmt::Display for LeashDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LeashDenied {}

pub(crate) struct GuardedFs<'a> {
    policy: &'a Policy,
    principal: &'a str,
}

impl<'a> GuardedFs<'a> {
    pub(crate) fn new(policy: &'a Policy, principal: &'a str) -> Self {
        Self { policy, principal }
    }

    fn denied(&self, access: FsAccess, path: &Path) -> io::Error {
        let dimension = match access {
            FsAccess::Read => "fs.read",
        };
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            LeashDenied(format!(
                "leash: {dimension} of {} is not granted to principal `{}`",
                path.display(),
                self.principal
            )),
        )
    }

    fn allows(&self, access: FsAccess, resolved: &Path) -> bool {
        self.policy
            .allows_resolved(self.principal, access, resolved)
    }

    /// Resolve every symlink in `path` and require `access` to the result.
    fn follow(&self, access: FsAccess, path: &Path) -> io::Result<PathBuf> {
        let resolved = resolve_physical(path).ok_or_else(|| self.denied(access, path))?;
        if self.allows(access, &resolved) {
            Ok(resolved)
        } else {
            Err(self.denied(access, &resolved))
        }
    }

    /// Resolve the parents of `path` but not its final entry. A trailing
    /// slash, `.` or `..` makes the OS follow, so it is followed here too.
    fn entry_path(path: &Path) -> Option<PathBuf> {
        // A relative path would be judged against the process cwd, and a bare
        // name would have its final link followed.
        if !path.is_absolute() {
            return None;
        }
        let bytes = path.as_os_str().as_encoded_bytes();
        match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) if !bytes.ends_with(b"/") && !bytes.ends_with(b"/.") => {
                Some(resolve_physical(parent)?.join(name))
            }
            _ => resolve_physical(path),
        }
    }
}

fn unsupported<T>() -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        LeashDenied("leash: this filesystem operation is not mediated".into()),
    ))
}

impl Fs for GuardedFs<'_> {
    fn is_real_filesystem(&self) -> bool {
        false
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        io::Read::read_to_end(&mut self.open_read(path)?, &mut bytes)?;
        Ok(bytes)
    }
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        let mut text = String::new();
        io::Read::read_to_string(&mut self.open_read(path)?, &mut text)?;
        Ok(text)
    }
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn ReadSeek + Send>> {
        let resolved = self.follow(FsAccess::Read, path)?;
        // Opening a FIFO with no writer blocks in the kernel, out of reach of
        // cancellation: open non-blocking, then refuse it.
        let file = at::Entry::pin(&resolved)?.open(libc::O_RDONLY | libc::O_NONBLOCK)?;
        let kind = file.metadata()?.file_type();
        if kind.is_fifo() || kind.is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} is a FIFO or socket, not a readable file",
                    resolved.display()
                ),
            ));
        }
        // Only the open had to be non-blocking: devices keep their usual reads.
        // SAFETY: `file` owns an open descriptor; these calls change its flags.
        let cleared = unsafe {
            let flags = libc::fcntl(file.as_raw_fd(), libc::F_GETFL);
            flags >= 0
                && libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) >= 0
        };
        if !cleared {
            return Err(io::Error::last_os_error());
        }
        Ok(Box::new(file))
    }
    fn metadata(&self, path: &Path) -> io::Result<fs::Metadata> {
        let resolved = self.follow(FsAccess::Read, path)?;
        pinned_metadata(&resolved)
    }
    /// Metadata of the entry itself. Listing a readable directory reveals its
    /// children's metadata, so a grant on the parent suffices.
    fn symlink_metadata(&self, path: &Path) -> io::Result<fs::Metadata> {
        let entry = Self::entry_path(path).ok_or_else(|| self.denied(FsAccess::Read, path))?;
        let listed = entry
            .parent()
            .is_some_and(|parent| self.allows(FsAccess::Read, parent));
        if !listed && !self.allows(FsAccess::Read, &entry) {
            return Err(self.denied(FsAccess::Read, &entry));
        }
        pinned_metadata(&entry)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.read_dir_limited(path, usize::MAX, usize::MAX)
    }
    fn read_dir_limited(
        &self,
        path: &Path,
        max_entries: usize,
        max_path_bytes: usize,
    ) -> io::Result<Vec<PathBuf>> {
        let resolved = self.follow(FsAccess::Read, path)?;
        let mut entries = Vec::new();
        let mut bytes = 0usize;
        at::Entry::pin(&resolved)?.read_dir(|name| {
            // Name entries after the path asked for, as `StdFs` does.
            let entry = path.join(name);
            bytes = bytes.saturating_add(entry.as_os_str().as_encoded_bytes().len());
            if entries.len() >= max_entries || bytes > max_path_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "directory exceeds {max_entries} entries or {max_path_bytes} path bytes"
                    ),
                ));
            }
            entries.push(entry);
            Ok(true)
        })?;
        Ok(entries)
    }

    // Nothing routes mutations through the guard yet: refuse them.
    fn write(&self, _: &Path, _: &[u8]) -> io::Result<()> {
        unsupported()
    }
    fn append(&self, _: &Path, _: &[u8]) -> io::Result<()> {
        unsupported()
    }
    fn touch(&self, _: &Path) -> io::Result<()> {
        unsupported()
    }
    fn create_dir(&self, _: &Path) -> io::Result<()> {
        unsupported()
    }
    fn create_dir_all(&self, _: &Path) -> io::Result<()> {
        unsupported()
    }
    fn remove_file(&self, _: &Path) -> io::Result<()> {
        unsupported()
    }
    fn remove_dir_all(&self, _: &Path) -> io::Result<()> {
        unsupported()
    }
    fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
        unsupported()
    }
    fn copy(&self, _: &Path, _: &Path) -> io::Result<u64> {
        unsupported()
    }
    fn hard_link(&self, _: &Path, _: &Path) -> io::Result<()> {
        unsupported()
    }
    fn symlink(&self, _: &Path, _: &Path) -> io::Result<()> {
        unsupported()
    }
}

/// `std` metadata for a resolved path, accepted only when it describes the
/// same object as the entry reached without following any symlink.
fn pinned_metadata(resolved: &Path) -> io::Result<fs::Metadata> {
    let entry = at::Entry::pin(resolved)?;
    let metadata = fs::symlink_metadata(resolved)?;
    if entry.identity()? != (metadata.dev(), metadata.ino()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            LeashDenied(format!(
                "leash: {} changed while it was being checked",
                resolved.display()
            )),
        ));
    }
    Ok(metadata)
}

#[cfg(test)]
mod tests;
