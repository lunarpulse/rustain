//! Descriptor-based filesystem checks for the protected MCP OAuth subtree
//! (ADR-23-11-01 A2 / R2-03, D-44). Every path is walked from `/` one
//! component at a time with `O_NOFOLLOW`; ancestors must be owned by root or
//! the effective user and not writable by others; nothing is reopened by name
//! after it was checked.

use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

use super::Refusal;

const STICKY: u32 = 0o1000;

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn open_at(
    parent: &File,
    name: &std::ffi::OsStr,
    directory: bool,
) -> Result<Option<File>, Refusal> {
    let name = CString::new(name.as_bytes()).map_err(|_| Refusal::Storage)?;
    let flags = libc::O_RDONLY
        | libc::O_CLOEXEC
        | libc::O_NOFOLLOW
        | libc::O_NONBLOCK
        | if directory { libc::O_DIRECTORY } else { 0 };
    // SAFETY: the parent descriptor and the NUL-terminated name stay valid for the call.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        return if error.kind() == std::io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(Refusal::Storage)
        };
    }
    // SAFETY: openat returned a fresh descriptor that nothing else owns.
    Ok(Some(unsafe { File::from_raw_fd(fd) }))
}

pub(crate) fn open_root() -> Result<File, Refusal> {
    let fd = {
        let root = CString::new("/").expect("static path");
        // SAFETY: valid NUL-terminated path.
        unsafe {
            libc::open(
                root.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        }
    };
    if fd < 0 {
        return Err(Refusal::Storage);
    }
    // SAFETY: fresh descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// An ancestor may not be replaceable by an untrusted user.
fn ancestor_is_safe(file: &File) -> bool {
    let Ok(meta) = file.metadata() else {
        return false;
    };
    let uid = euid();
    meta.is_dir()
        && (((meta.uid() == 0 || meta.uid() == uid) && meta.mode() & 0o022 == 0)
            || (meta.uid() == 0 && meta.mode() & STICKY != 0))
}

/// How strictly the last component is held.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Last {
    /// A private directory: owned by the user, no group/other access.
    PrivateDir,
    /// A private regular file with a single link.
    PrivateFile,
    /// A regular file nobody but root or the user can modify.
    TrustedFile,
}

/// Walk `path` from `/` without following links; `Ok(None)` when the final
/// component (or an intermediate one) does not exist. The namespace prefix
/// (`private_from` and below) must be private; the rest must be safe ancestors.
pub(crate) fn walk(
    path: &Path,
    private_from: Option<&Path>,
    last: Last,
) -> Result<Option<File>, Refusal> {
    if !path.is_absolute() {
        return Err(Refusal::Storage);
    }
    let mut dir = open_root()?;
    if !ancestor_is_safe(&dir) {
        return Err(Refusal::Storage);
    }
    let mut current = std::path::PathBuf::from("/");
    let mut namespace_dev: Option<u64> = None;
    let components: Vec<_> = path.components().collect();
    for (index, component) in components.iter().enumerate() {
        let name = match component {
            Component::RootDir => continue,
            Component::Normal(name) => name,
            _ => return Err(Refusal::Storage),
        };
        current.push(name);
        let is_last = index + 1 == components.len();
        let directory = !is_last || last == Last::PrivateDir;
        let Some(next) = open_at(&dir, name, directory)? else {
            return Ok(None);
        };
        let meta = next.metadata().map_err(|_| Refusal::Storage)?;
        let in_namespace = private_from.is_some_and(|prefix| current.starts_with(prefix));
        if is_last {
            match last {
                Last::PrivateDir => {
                    if !(meta.is_dir() && meta.uid() == euid() && meta.mode() & 0o077 == 0) {
                        return Err(Refusal::Storage);
                    }
                }
                Last::PrivateFile => {
                    if !(meta.is_file()
                        && meta.nlink() == 1
                        && meta.uid() == euid()
                        && meta.mode() & 0o077 == 0)
                    {
                        return Err(Refusal::Storage);
                    }
                }
                Last::TrustedFile => {
                    if !(meta.is_file()
                        && meta.nlink() == 1
                        && (meta.uid() == 0 || meta.uid() == euid())
                        && meta.mode() & 0o022 == 0)
                    {
                        return Err(Refusal::Storage);
                    }
                }
            }
        } else if in_namespace {
            if !(meta.is_dir() && meta.uid() == euid() && meta.mode() & 0o077 == 0) {
                return Err(Refusal::Storage);
            }
        } else if !ancestor_is_safe(&next) {
            return Err(Refusal::Storage);
        }
        if in_namespace {
            match namespace_dev {
                None => namespace_dev = Some(meta.dev()),
                Some(expected) if expected != meta.dev() => return Err(Refusal::Storage),
                Some(_) => {}
            }
        }
        dir = next;
    }
    Ok(Some(dir))
}

/// Read a held file completely, refusing anything longer than `max`.
pub(crate) fn read_held(mut file: File, max: u64) -> Result<Vec<u8>, Refusal> {
    let length = file.metadata().map_err(|_| Refusal::Storage)?.len();
    if length > max {
        return Err(Refusal::Storage);
    }
    let mut bytes = Vec::with_capacity(length as usize);
    file.read_to_end(&mut bytes).map_err(|_| Refusal::Storage)?;
    Ok(bytes)
}

/// A regular file only root or the user can modify, under safe ancestors.
pub(crate) fn read_trusted_file(path: &Path, max: u64) -> Result<Vec<u8>, Refusal> {
    let file = walk(path, None, Last::TrustedFile)?.ok_or(Refusal::Storage)?;
    read_held(file, max)
}

/// The trusted executable for a browser handoff: the same trust as a trusted
/// file, plus the execute bit for the owner.
pub(crate) fn trusted_executable(path: &Path) -> Result<(), Refusal> {
    let file = walk(path, None, Last::TrustedFile)
        .map_err(|_| Refusal::Handoff)?
        .ok_or(Refusal::Handoff)?;
    let mode = file.metadata().map_err(|_| Refusal::Handoff)?.mode();
    if mode & 0o100 == 0 && mode & 0o001 == 0 {
        return Err(Refusal::Handoff);
    }
    Ok(())
}

/// Identity of the filesystem object behind a canonical path.
pub(crate) fn same_object(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

/// `root` and `other` may neither contain one another nor alias an ancestor of
/// one another, by name or by inode (mirrors the session store's separation).
pub(crate) fn separate(root: &Path, other: &Path) -> Result<(), Refusal> {
    let other = std::fs::canonicalize(other).map_err(|_| Refusal::Exclusion)?;
    if root.starts_with(&other) || other.starts_with(root) {
        return Err(Refusal::Exclusion);
    }
    let other_meta = std::fs::metadata(&other).map_err(|_| Refusal::Exclusion)?;
    for ancestor in root.ancestors() {
        if let Ok(meta) = std::fs::metadata(ancestor)
            && same_object(&meta, &other_meta)
        {
            return Err(Refusal::Exclusion);
        }
    }
    if let Ok(root_meta) = std::fs::metadata(root) {
        for ancestor in other.ancestors() {
            if let Ok(meta) = std::fs::metadata(ancestor)
                && same_object(&meta, &root_meta)
            {
                return Err(Refusal::Exclusion);
            }
        }
    }
    Ok(())
}

/// A trusted input (config object, trust anchor, handoff program) must lie
/// outside every effective tool-writable root, by canonical name and by inode
/// ancestry, so a confined same-UID tool cannot replace it or an ancestor.
pub(crate) fn outside_roots(path: &Path, roots: &[std::path::PathBuf]) -> Result<(), Refusal> {
    let real = std::fs::canonicalize(path).map_err(|_| Refusal::Storage)?;
    for root in roots {
        if real.starts_with(root) {
            return Err(Refusal::Exclusion);
        }
        let root_meta = std::fs::metadata(root).map_err(|_| Refusal::Exclusion)?;
        for ancestor in real.ancestors() {
            if let Ok(meta) = std::fs::metadata(ancestor)
                && same_object(&meta, &root_meta)
            {
                return Err(Refusal::Exclusion);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_inputs_inside_or_aliasing_a_writable_root_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let writable = dir.path().join("w");
        let safe = dir.path().join("safe");
        std::fs::create_dir_all(&writable).unwrap();
        std::fs::create_dir_all(&safe).unwrap();
        let inside = writable.join("handoff");
        let outside = safe.join("handoff");
        std::fs::write(&inside, "x").unwrap();
        std::fs::write(&outside, "x").unwrap();
        let roots = vec![std::fs::canonicalize(&writable).unwrap()];
        assert_eq!(outside_roots(&inside, &roots), Err(Refusal::Exclusion));
        assert_eq!(outside_roots(&outside, &roots), Ok(()));
        // A symlink into the root resolves to the inside and is refused.
        let link = safe.join("link");
        std::os::unix::fs::symlink(&inside, &link).unwrap();
        assert_eq!(outside_roots(&link, &roots), Err(Refusal::Exclusion));
        // A root that is an ancestor of the input is refused too.
        let parent = vec![std::fs::canonicalize(dir.path()).unwrap()];
        assert_eq!(outside_roots(&outside, &parent), Err(Refusal::Exclusion));
    }
}
