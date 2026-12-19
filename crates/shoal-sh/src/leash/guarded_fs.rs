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
use crate::value::fs_mutation::rename_at_if_unchanged;
use crate::value::{Fs, FsEntryIdentity, ReadSeek, StdFs};
use std::ffi::OsString;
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

/// What the guarded builtin does with the paths it is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// `ls`, `cat`, `head`, `stat`: metadata is output, so it needs `fs.read`.
    Read,
    /// `mkdir`, `touch`, `ln`, `cp`, `mv`: metadata only steers the mutation,
    /// so any grant on the path will do.
    Mutate,
    /// `rm`: the grant is spent on moving or deleting the named entry. The
    /// trash bookkeeping around it is shoal's own, outside any grant (see
    /// [`GuardedFs::with_trash`]).
    Remove,
}

pub(crate) struct GuardedFs<'a> {
    policy: &'a Policy,
    principal: &'a str,
    purpose: Purpose,
    /// The central trash root and the name of the per-directory ones.
    trash: Option<(PathBuf, OsString)>,
}

impl<'a> GuardedFs<'a> {
    pub(crate) fn new(policy: &'a Policy, principal: &'a str, purpose: Purpose) -> Self {
        Self {
            policy,
            principal,
            purpose,
            trash: None,
        }
    }

    /// Name shoal's trash locations, which `rm` may inspect without a grant.
    pub(crate) fn with_trash(mut self, central: PathBuf, adjacent: impl Into<OsString>) -> Self {
        self.trash = Some((central, adjacent.into()));
        self
    }

    /// Whether the resolved `entry` is trash bookkeeping: inside the central
    /// root, or a per-directory trash (or something directly in one) that is
    /// a private directory of this user.
    fn is_trash(&self, entry: &Path) -> bool {
        let Some((central, adjacent)) = &self.trash else {
            return false;
        };
        if self.purpose != Purpose::Remove {
            return false;
        }
        resolve_physical(central).is_some_and(|central| entry.starts_with(central))
            || [Some(entry), entry.parent()]
                .into_iter()
                .flatten()
                .any(|dir| dir.file_name() == Some(adjacent) && is_private_dir(dir))
    }

    /// Names in the directory at `resolved`, spelled under `path`.
    fn list(
        &self,
        path: &Path,
        resolved: &Path,
        max_entries: usize,
        max_path_bytes: usize,
    ) -> io::Result<Vec<PathBuf>> {
        let mut entries = Vec::new();
        let mut bytes = 0usize;
        at::Entry::pin(resolved)?.read_dir(|name| {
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

    fn denied(&self, access: FsAccess, path: &Path) -> io::Error {
        let dimension = match access {
            FsAccess::Read => "fs.read",
            FsAccess::Write => "fs.write",
            FsAccess::Delete => "fs.delete",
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

    /// Whether metadata of `resolved` may be seen for this purpose.
    fn may_probe(&self, resolved: &Path) -> bool {
        self.allows(FsAccess::Read, resolved)
            || (self.purpose != Purpose::Read
                && (self.allows(FsAccess::Write, resolved)
                    || self.allows(FsAccess::Delete, resolved)))
    }

    /// Require every one of `access` on the entry at `path` itself.
    pub(crate) fn entry(&self, access: &[FsAccess], path: &Path) -> io::Result<PathBuf> {
        let entry = Self::entry_path(path).ok_or_else(|| self.denied(access[0], path))?;
        match access.iter().find(|a| !self.allows(**a, &entry)) {
            Some(missing) => Err(self.denied(*missing, &entry)),
            None => Ok(entry),
        }
    }

    fn open_to_write(&self, path: &Path, flags: libc::c_int) -> io::Result<fs::File> {
        let resolved = self.follow(FsAccess::Write, path)?;
        // A FIFO with no reader would block the open; fail it instead.
        let file = at::Entry::pin(&resolved)?
            .open(libc::O_WRONLY | libc::O_CREAT | libc::O_NONBLOCK | flags)?;
        blocking(file)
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
        Ok(Box::new(blocking(file)?))
    }
    fn metadata(&self, path: &Path) -> io::Result<fs::Metadata> {
        let resolved = resolve_physical(path).ok_or_else(|| self.denied(FsAccess::Read, path))?;
        if !self.may_probe(&resolved) {
            return Err(self.denied(FsAccess::Read, &resolved));
        }
        pinned_metadata(&resolved)
    }
    /// Metadata of the entry itself. Listing a readable directory reveals its
    /// children's metadata, so a grant on the parent suffices.
    fn symlink_metadata(&self, path: &Path) -> io::Result<fs::Metadata> {
        let entry = Self::entry_path(path).ok_or_else(|| self.denied(FsAccess::Read, path))?;
        if self.is_trash(&entry) {
            return pinned_metadata(&entry);
        }
        let listed = entry
            .parent()
            .is_some_and(|parent| self.allows(FsAccess::Read, parent));
        if !listed && !self.may_probe(&entry) {
            return Err(self.denied(FsAccess::Read, &entry));
        }
        pinned_metadata(&entry)
    }
    /// Answered only for a path a grant covers or leads to, so neither a
    /// link's target nor what exists elsewhere is revealed.
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        let resolved = resolve_physical(path).ok_or_else(|| self.denied(FsAccess::Read, path))?;
        if !self.may_probe(&resolved) && !self.policy.leads_to_grant(self.principal, &resolved) {
            return Err(self.denied(FsAccess::Read, path));
        }
        pinned_metadata(&resolved).map(|_| resolved)
    }
    fn has_extended_attributes(&self, path: &Path) -> io::Result<bool> {
        let entry = self.entry(&[FsAccess::Read], path)?;
        StdFs.has_extended_attributes(&entry)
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
        self.list(path, &resolved, max_entries, max_path_bytes)
    }

    fn read_dir_prefix(&self, path: &Path, max_entries: usize) -> io::Result<Vec<PathBuf>> {
        let entry = Self::entry_path(path).ok_or_else(|| self.denied(FsAccess::Read, path))?;
        let mut entries = if self.is_trash(&entry) {
            self.list(path, &entry, usize::MAX, usize::MAX)?
        } else {
            self.read_dir(path)?
        };
        entries.truncate(max_entries);
        Ok(entries)
    }
    fn write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        io::Write::write_all(&mut self.open_to_write(path, libc::O_TRUNC)?, data)
    }
    fn append(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        io::Write::write_all(&mut self.open_to_write(path, libc::O_APPEND)?, data)
    }
    fn open_write(&self, path: &Path) -> io::Result<Box<dyn io::Write + Send>> {
        Ok(Box::new(self.open_to_write(path, libc::O_TRUNC)?))
    }
    fn open_append(&self, path: &Path) -> io::Result<Box<dyn io::Write + Send>> {
        Ok(Box::new(self.open_to_write(path, libc::O_APPEND)?))
    }
    fn touch(&self, path: &Path) -> io::Result<()> {
        self.open_to_write(path, libc::O_APPEND).map(drop)
    }
    fn create_dir(&self, path: &Path) -> io::Result<()> {
        let entry = self.entry(&[FsAccess::Write], path)?;
        at::Entry::pin(&entry)?.mkdir()
    }
    /// `fs.write` is required on the directory asked for and on every missing
    /// ancestor that would be created on the way to it.
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        let resolved = self.follow(FsAccess::Write, path)?;
        let mut ancestors: Vec<&Path> = resolved.ancestors().collect();
        ancestors.reverse();
        // Refuse before creating anything.
        for directory in &ancestors {
            if !self.allows(FsAccess::Write, directory)
                && matches!(
                    fs::symlink_metadata(directory),
                    Err(error) if error.kind() == io::ErrorKind::NotFound
                )
            {
                return Err(self.denied(FsAccess::Write, directory));
            }
        }
        for directory in ancestors {
            let entry = at::Entry::pin(directory)?;
            // An ungranted ancestor is never created, only required to still
            // be there.
            if !self.allows(FsAccess::Write, directory) {
                if entry.identity().is_err() {
                    return Err(self.denied(FsAccess::Write, directory));
                }
                continue;
            }
            // Creating an existing directory may fail for other reasons (`/`
            // on a read-only volume), so only a missing directory is an error.
            if let Err(error) = entry.mkdir()
                && error.kind() != io::ErrorKind::AlreadyExists
                && entry.open(libc::O_RDONLY | libc::O_DIRECTORY).is_err()
            {
                return Err(error);
            }
        }
        let made = at::Entry::pin(&resolved)?;
        made.open(libc::O_RDONLY | libc::O_DIRECTORY).map(drop)
    }
    fn create_private_dir_all(&self, path: &Path) -> io::Result<()> {
        match self.purpose {
            Purpose::Remove => StdFs.create_private_dir_all(path),
            _ => unsupported(),
        }
    }
    fn copy(&self, from: &Path, to: &Path) -> io::Result<u64> {
        let mut source = self.open_read(from)?;
        let mut destination = self.open_to_write(to, libc::O_TRUNC)?;
        io::copy(&mut source, &mut destination)
    }
    fn set_permissions(&self, path: &Path, permissions: fs::Permissions) -> io::Result<()> {
        let resolved = self.follow(FsAccess::Write, path)?;
        let entry = at::Entry::pin(&resolved)?;
        // `fchmod` works everywhere but needs the current mode to allow an
        // open; `fchmodat` without following is not supported everywhere.
        for access in [libc::O_RDONLY, libc::O_WRONLY] {
            match entry.open(access | libc::O_NONBLOCK) {
                Ok(file) => return file.set_permissions(permissions),
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
                Err(error) if error.raw_os_error() == Some(libc::EISDIR) => {}
                Err(error) => return Err(error),
            }
        }
        entry.chmod(&permissions)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let from = self.entry(&[FsAccess::Read, FsAccess::Delete], from)?;
        let to = self.entry(&[FsAccess::Write], to)?;
        at::Entry::pin(&from)?.rename(&at::Entry::pin(&to)?)
    }
    fn rename_if_unchanged(
        &self,
        from: &Path,
        to: &Path,
        expected: &FsEntryIdentity,
    ) -> io::Result<()> {
        if self.purpose != Purpose::Remove {
            return unsupported();
        }
        let from = self.entry(&[FsAccess::Delete], from)?;
        // The destination is shoal's trash or quarantine, not a granted path.
        let destination = Self::entry_path(to).ok_or_else(|| self.denied(FsAccess::Delete, to))?;
        let from = at::Entry::pin(&from)?;
        let destination = at::Entry::pin(&destination)?;
        rename_at_if_unchanged(from.raw(), destination.raw(), expected, to)
    }
    /// Reached only for entries already moved into quarantine, and for stale
    /// trash sessions.
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        match self.purpose {
            Purpose::Remove => StdFs.remove_file(path),
            _ => unsupported(),
        }
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        match self.purpose {
            Purpose::Remove => StdFs.remove_dir_all(path),
            _ => unsupported(),
        }
    }
    /// A new name for a file carries access to it, so the source needs read and
    /// write, as planned.
    fn hard_link(&self, source: &Path, link: &Path) -> io::Result<()> {
        let source = self.entry(&[FsAccess::Read, FsAccess::Write], source)?;
        let link = self.entry(&[FsAccess::Write], link)?;
        at::Entry::pin(&source)?.hard_link(&at::Entry::pin(&link)?)
    }
    /// Likewise the path a symlink points at, resolved from the link's own
    /// directory.
    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        let link = self.entry(&[FsAccess::Write], link)?;
        let pointee = link
            .parent()
            .map_or_else(|| target.to_owned(), |parent| parent.join(target));
        let pointee = self.follow(FsAccess::Read, &pointee)?;
        if !self.allows(FsAccess::Write, &pointee) {
            return Err(self.denied(FsAccess::Write, &pointee));
        }
        at::Entry::pin(&link)?.symlink(target)
    }
}

/// Only the open had to be non-blocking: devices keep their usual behaviour.
fn blocking(file: fs::File) -> io::Result<fs::File> {
    // SAFETY: `file` owns an open descriptor; these calls change its flags.
    let cleared = unsafe {
        let flags = libc::fcntl(file.as_raw_fd(), libc::F_GETFL);
        flags >= 0 && libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) >= 0
    };
    if cleared {
        Ok(file)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// A real directory, owned by this user and closed to everyone else.
fn is_private_dir(path: &Path) -> bool {
    pinned_metadata(path).is_ok_and(|m| {
        // SAFETY: `geteuid` has no preconditions.
        m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0
    })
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
