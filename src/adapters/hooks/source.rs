//! The operator's hook registration source (Story 23.2a, AC1).
//!
//! Exactly one place can register a hook: `hooks.toml` in the platform per-user
//! rustain directory (`<platform config base>/rustain/hooks.toml`). It is never read
//! from a project layer, `RUSTAIN_CONFIG_DIR`, `--config-file`, an imported profile
//! or an ACP client setting, and an error never falls back to another source.
//!
//! Only a genuinely missing registration means "no hooks". The path is walked from
//! `/` with descriptors (`O_PATH | O_NOFOLLOW`), so a missing component is told
//! apart from an inaccessible, redirected (symbolic link), dangling or replaceable
//! one, and the object that was validated is the object that is read. A source that
//! is present but cannot be proved trustworthy is an explicit error, with a
//! non-secret diagnostic naming the path and the reason.

use std::collections::VecDeque;
use std::ffi::{CString, OsString};
use std::io::Read as _;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Component, Path, PathBuf};

use crate::adapters::trusted_fs::{open_at, owner_ok, trusted_directory};

/// The registration file's name inside the platform per-user rustain directory.
pub const HOOKS_FILE: &str = "hooks.toml";

const MAX_SOURCE_BYTES: u64 = 16 * 1024;
const MAX_LINK_HOPS: usize = 8;

/// Why the registration source could not be proved. Never a clean "no hooks".
#[derive(Debug, PartialEq, Eq)]
pub enum SourceProblem {
    /// The platform has no per-user configuration base (no home directory).
    UnknownConfigBase,
    /// A component could not be opened or inspected.
    Inaccessible,
    /// A component of the path is a symbolic link that resolves.
    Redirected,
    /// A symbolic link in the path points nowhere (or loops).
    Dangling,
    /// A directory above the file, or the file's own directory, is owned by someone
    /// else or writable by group or others, so it could be replaced.
    Replaceable,
    /// The registration is not a regular file.
    NotRegularFile,
    /// The file is not owned by the user, or is writable by group or others.
    WrongOwnerOrMode,
    /// The registration has another hard link: it may be reachable from somewhere else.
    HardLinked,
    /// The file is larger than the registration limit.
    TooLarge,
    /// The file could not be read.
    Unreadable,
    /// The file is not UTF-8 text.
    NotUtf8,
}

impl SourceProblem {
    fn describe(&self) -> &'static str {
        match self {
            Self::UnknownConfigBase => {
                "the platform per-user configuration directory is unknown (no home directory)"
            }
            Self::Inaccessible => "a component of the path could not be opened",
            Self::Redirected => {
                "a component of the path is a symbolic link; register hooks at the real location"
            }
            Self::Dangling => "a symbolic link in the path points nowhere",
            Self::Replaceable => {
                "a directory on the path is not owned by you or root, or is writable by group or \
                 others, so the file could be replaced"
            }
            Self::NotRegularFile => "it is not a regular file",
            Self::WrongOwnerOrMode => {
                "it is not owned by you, or is writable by group or others (use mode 0600)"
            }
            Self::HardLinked => "it has more than one hard link",
            Self::TooLarge => "it is larger than 16 KiB",
            Self::Unreadable => "it could not be read",
            Self::NotUtf8 => "it is not UTF-8 text",
        }
    }
}

/// A registration source that is present but unusable.
#[derive(Debug, PartialEq, Eq)]
pub struct SourceError {
    pub path: Option<PathBuf>,
    pub problem: SourceProblem,
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.path {
            Some(path) => write!(
                f,
                "hook registration {}: {}",
                path.display(),
                self.problem.describe()
            ),
            None => write!(f, "hook registration: {}", self.problem.describe()),
        }
    }
}

impl std::error::Error for SourceError {}

/// The one place hooks can be registered on this platform.
pub fn platform_hooks_path() -> Result<PathBuf, SourceError> {
    dirs::config_dir()
        .filter(|base| base.is_absolute())
        .map(|base| base.join("rustain").join(HOOKS_FILE))
        .ok_or(SourceError {
            path: None,
            problem: SourceProblem::UnknownConfigBase,
        })
}

fn readlink(fd: &OwnedFd) -> Option<Vec<u8>> {
    let mut buffer = vec![0u8; 4096];
    // SAFETY: `fd` is an `O_PATH | O_NOFOLLOW` descriptor of a symbolic link; an empty
    // path reads the link itself, and `buffer` is writable for its length.
    let read = unsafe {
        libc::readlinkat(
            fd.as_raw_fd(),
            c"".as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    let read = usize::try_from(read)
        .ok()
        .filter(|read| *read < buffer.len())?;
    buffer.truncate(read);
    Some(buffer)
}

/// Read the registration at `path`: `Ok(None)` only when the registration is
/// genuinely missing, `Ok(Some(text))` for a proved-trustworthy file, an error for
/// anything else.
pub fn read_source(path: &Path) -> Result<Option<String>, SourceError> {
    let fail = |problem| SourceError {
        path: Some(path.to_path_buf()),
        problem,
    };
    let mut pending: VecDeque<(OsString, bool)> = VecDeque::new();
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => pending.push_back((name.to_os_string(), false)),
            _ => return Err(fail(SourceProblem::UnknownConfigBase)),
        }
    }
    if !path.is_absolute() || pending.is_empty() {
        return Err(fail(SourceProblem::UnknownConfigBase));
    }
    let open_root = || {
        open_at(
            libc::AT_FDCWD,
            c"/",
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        )
    };
    let mut current = open_root().map_err(|_| fail(SourceProblem::Inaccessible))?;
    let metadata_of = |fd: &OwnedFd| {
        fd.try_clone()
            .and_then(|fd| std::fs::File::from(fd).metadata())
    };
    // The directories of the chain the file is finally reached through.
    let mut chain = vec![metadata_of(&current).map_err(|_| fail(SourceProblem::Inaccessible))?];
    let mut redirected = false;
    let mut hops = 0usize;
    while let Some((name, via_link)) = pending.pop_front() {
        let last = pending.is_empty();
        let c_name =
            CString::new(name.as_bytes()).map_err(|_| fail(SourceProblem::Inaccessible))?;
        let fd = match open_at(
            current.as_raw_fd(),
            &c_name,
            libc::O_PATH | libc::O_NOFOLLOW,
        ) {
            Ok(fd) => fd,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Missing along the path as written: genuinely absent. Missing inside the
                // target of a link the path goes through: the link dangles.
                return if via_link {
                    Err(fail(SourceProblem::Dangling))
                } else {
                    Ok(None)
                };
            }
            Err(_) => return Err(fail(SourceProblem::Inaccessible)),
        };
        let meta = metadata_of(&fd).map_err(|_| fail(SourceProblem::Inaccessible))?;
        if meta.file_type().is_symlink() {
            hops += 1;
            if hops > MAX_LINK_HOPS {
                return Err(fail(SourceProblem::Dangling));
            }
            redirected = true;
            let target = readlink(&fd).ok_or_else(|| fail(SourceProblem::Dangling))?;
            let target = PathBuf::from(OsString::from_vec(target));
            if target.is_absolute() {
                current = open_root().map_err(|_| fail(SourceProblem::Inaccessible))?;
                chain.clear();
                chain.push(metadata_of(&current).map_err(|_| fail(SourceProblem::Inaccessible))?);
            }
            let mut inserted = Vec::new();
            for component in target.components() {
                match component {
                    Component::RootDir | Component::CurDir => {}
                    Component::Normal(name) => inserted.push((name.to_os_string(), true)),
                    _ => {
                        // A `..` in a link target: the descriptor walk cannot follow it, but
                        // an absent registration must stay absence. Ask the resolver only
                        // whether something is there; anything present is refused unread.
                        return match std::fs::symlink_metadata(path) {
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                            Err(_) => Err(fail(SourceProblem::Inaccessible)),
                            Ok(_) => Err(fail(SourceProblem::Redirected)),
                        };
                    }
                }
            }
            if inserted.is_empty() {
                return Err(fail(SourceProblem::Dangling));
            }
            for entry in inserted.into_iter().rev() {
                pending.push_front(entry);
            }
            continue;
        }
        if !last {
            if !meta.is_dir() {
                return Err(fail(SourceProblem::Inaccessible));
            }
            chain.push(meta);
            current = fd;
            continue;
        }
        // The registration itself is present.
        if redirected {
            return Err(fail(SourceProblem::Redirected));
        }
        if !meta.is_file() {
            return Err(fail(SourceProblem::NotRegularFile));
        }
        if !chain.iter().all(trusted_directory) {
            return Err(fail(SourceProblem::Replaceable));
        }
        // Non-blocking, so a FIFO planted at the path cannot stall startup before the
        // regular-file check; the file is opened relative to its parent descriptor and
        // checked through its own descriptor.
        let mut file = std::fs::File::from(
            open_at(
                current.as_raw_fd(),
                &c_name,
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            )
            .map_err(|_| fail(SourceProblem::Unreadable))?,
        );
        let meta = file
            .metadata()
            .map_err(|_| fail(SourceProblem::Unreadable))?;
        if !meta.is_file() {
            return Err(fail(SourceProblem::NotRegularFile));
        }
        if !owner_ok(&meta, false) {
            return Err(fail(SourceProblem::WrongOwnerOrMode));
        }
        // Checked on the opened descriptor: another name for this inode could be written
        // from outside the trusted directory chain.
        if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
            return Err(fail(SourceProblem::HardLinked));
        }
        if meta.len() > MAX_SOURCE_BYTES {
            return Err(fail(SourceProblem::TooLarge));
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_SOURCE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| fail(SourceProblem::Unreadable))?;
        if bytes.len() as u64 > MAX_SOURCE_BYTES {
            return Err(fail(SourceProblem::TooLarge));
        }
        return String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| fail(SourceProblem::NotUtf8));
    }
    // The path ended on a directory-only chain (a link target ending the walk).
    Err(fail(SourceProblem::Dangling))
}
