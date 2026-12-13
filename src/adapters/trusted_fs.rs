//! Object-level trust primitives shared by the operator-owned registrations (Story 23.12's
//! language-server registry and Story 23.2a's hook registry).
//!
//! A path is never trusted by name: the canonical path is walked from `/` with descriptors
//! (`O_PATH | O_NOFOLLOW`), every ancestor must be owned by the user or root and not writable
//! by others, and the device/inode of the final object is recorded so a later grant covers
//! exactly the object that was validated. Moved here unchanged from the 23.12 registry so
//! both registries hold one definition of "trusted object".

use std::io::Read as _;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

/// The object or one of its ancestors fails the provenance rules.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Untrusted;

/// A validated object: its canonical path and the identity found there.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TrustedObject {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    /// SHA-256 of an executable's content at validation, re-verified immediately before
    /// exec (the program is exec'd by path, so identity and content are pinned instead).
    pub digest: Option<[u8; 32]>,
}

pub(crate) fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Owned by the user (or root, for system programs) and not writable by group or others.
pub(crate) fn owner_ok(meta: &std::fs::Metadata, allow_root: bool) -> bool {
    let uid = effective_uid();
    (meta.uid() == uid || (allow_root && meta.uid() == 0)) && meta.mode() & 0o022 == 0
}

/// A directory nobody else can swap an entry in: owned by the user or root and not
/// writable by others, or a root-owned sticky directory (`/tmp`), where only an entry's
/// owner may rename or remove it.
pub(crate) fn trusted_directory(meta: &std::fs::Metadata) -> bool {
    owner_ok(meta, true) || (meta.uid() == 0 && meta.mode() & 0o1000 != 0)
}

pub(crate) fn open_at(parent: i32, name: &std::ffi::CStr, flags: i32) -> std::io::Result<OwnedFd> {
    // SAFETY: `name` is NUL-terminated and `parent` is a descriptor this function's
    // caller owns for the duration of the call.
    let fd = unsafe { libc::openat(parent, name.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by `openat` and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Walk the canonical path from `/` with descriptors, refusing a symlink anywhere and
/// any ancestor another user could replace an entry in. Returns the descriptor of the
/// final object's parent directory and the object's name: every later open is relative
/// to that descriptor, so nothing is looked up by pathname after the checks.
pub(crate) fn walk_to_parent(canonical: &Path) -> Result<(OwnedFd, std::ffi::CString), Untrusted> {
    let untrusted = |_| Untrusted;
    let mut current = open_at(
        libc::AT_FDCWD,
        c"/",
        libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW,
    )
    .map_err(untrusted)?;
    let mut names = Vec::new();
    for component in canonical.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => names.push(name),
            _ => return Err(Untrusted),
        }
    }
    let (leaf, ancestors) = names.split_last().ok_or(Untrusted)?;
    for name in ancestors {
        let c_name = std::ffi::CString::new(name.as_bytes()).map_err(|_| Untrusted)?;
        let next = open_at(
            current.as_raw_fd(),
            &c_name,
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_DIRECTORY,
        )
        .map_err(untrusted)?;
        let meta = std::fs::File::from(next.try_clone().map_err(untrusted)?)
            .metadata()
            .map_err(untrusted)?;
        if !trusted_directory(&meta) {
            return Err(Untrusted);
        }
        current = next;
    }
    let leaf = std::ffi::CString::new(leaf.as_bytes()).map_err(|_| Untrusted)?;
    Ok((current, leaf))
}

/// Identity and metadata of the object at `canonical`, taken from the descriptor opened
/// through [`walk_to_parent`], not from a second lookup.
pub(crate) fn open_trusted_object(
    canonical: &Path,
) -> Result<(TrustedObject, std::fs::Metadata), Untrusted> {
    let untrusted = |_| Untrusted;
    let (parent, leaf) = walk_to_parent(canonical)?;
    let object =
        open_at(parent.as_raw_fd(), &leaf, libc::O_PATH | libc::O_NOFOLLOW).map_err(untrusted)?;
    let meta = std::fs::File::from(object).metadata().map_err(untrusted)?;
    if meta.file_type().is_symlink() {
        return Err(Untrusted);
    }
    let object = TrustedObject {
        path: canonical.to_path_buf(),
        dev: meta.dev(),
        ino: meta.ino(),
        digest: None,
    };
    Ok((object, meta))
}

/// SHA-256 of the executable, read through the parent-descriptor walk and checked against the
/// recorded device and inode. Used at validation and again immediately before exec.
pub(crate) fn executable_digest(object: &TrustedObject) -> Result<[u8; 32], Untrusted> {
    use sha2::{Digest as _, Sha256};
    let (parent, leaf) = walk_to_parent(&object.path)?;
    let mut file = std::fs::File::from(
        open_at(
            parent.as_raw_fd(),
            &leaf,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
        .map_err(|_| Untrusted)?,
    );
    let meta = file.metadata().map_err(|_| Untrusted)?;
    if !meta.is_file() || meta.dev() != object.dev || meta.ino() != object.ino {
        return Err(Untrusted);
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|_| Untrusted)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}
