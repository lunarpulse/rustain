//! The one pathname-confinement rule for model-suggested paths (Story Q-6 AC2).
//!
//! `SecurityAdapter` (the permission boundary, shared by approval Step 2.5 and
//! Step 3) and `ToolSetAdapter`'s `Write`/`Edit` executors (the I/O boundary)
//! both call [`confine`], so the two boundaries cannot drift apart.
//!
//! The rule distinguishes four leaf states for a path that does not
//! canonicalize:
//! - **absent ordinary leaf** under an existing, verified in-workspace parent —
//!   a new-file candidate, allowed;
//! - **link or indeterminate leaf** (a dangling symlink, or an entry that exists
//!   but cannot be resolved) — denied: whatever it points at was never verified;
//! - **unverifiable parent** — denied;
//! - **traversal** — denied.
//!
//! This is a pathname check, not a promise of race-proof filesystem isolation or
//! of containing an arbitrary program's I/O.

use std::path::{Path, PathBuf};

use crate::domain::errors::PermissionError;
use crate::domain::models::{FileContextProvenance, FileOperation, PathAccessType};

/// Absolute prefixes no model-suggested path may name, before or after
/// resolution.
pub const DEFAULT_BLOCKED_PATH_PREFIXES: &[&str] = &[
    "/etc/", "/bin/", "/usr/", "/sys/", "/proc/", "/dev/", "/boot/", "/root/",
];

fn violation(reason: &str) -> PermissionError {
    PermissionError::WorkspaceViolation(reason.to_string())
}

/// Classify `path` against `workspace`.
///
/// `read_exempt` names the extra roots an in-policy *read* may resolve into (the
/// active skill directories); a write never consults it.
pub fn confine(
    workspace: &Path,
    blocked: &[impl AsRef<str>],
    path: &Path,
    op: FileOperation,
    provenance: FileContextProvenance,
    read_exempt: &dyn Fn(&Path) -> bool,
) -> Result<PathAccessType, PermissionError> {
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(violation("Path traversal not allowed"));
    }

    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    };

    // `workspace` is canonical already: the adapters resolve it once, when
    // they are built. Resolving it again here would follow a root a confined
    // command swapped for a symlink (Story 23.1 security review R2-H1).
    let workspace_canonical = workspace.to_path_buf();

    // Apply the blocklist to the requested path even before canonicalization so
    // user-provided paths cannot name blocked prefixes by a non-existent path.
    let absolute_str = absolute.to_string_lossy();
    for blocked in blocked.iter().map(AsRef::as_ref) {
        if absolute_str.starts_with(blocked) {
            return Err(PermissionError::WorkspaceViolation(format!(
                "Access to {blocked} is not allowed"
            )));
        }
    }

    let resolved = match std::fs::canonicalize(&absolute) {
        Ok(p) => p,
        Err(_) => {
            if provenance == FileContextProvenance::UserProvided {
                return Ok(PathAccessType::External);
            }
            if provenance == FileContextProvenance::RemoteProvided {
                return Err(violation(
                    "Remote-provided path must exist and resolve within workspace",
                ));
            }
            resolve_unresolved_leaf(path, &absolute, &workspace_canonical)?
        }
    };

    let resolved_str = resolved.to_string_lossy();
    for blocked in blocked.iter().map(AsRef::as_ref) {
        if resolved_str.starts_with(blocked) {
            return Err(PermissionError::WorkspaceViolation(format!(
                "Access to {blocked} is not allowed"
            )));
        }
    }

    if resolved.starts_with(&workspace_canonical) {
        Ok(PathAccessType::Workspace)
    } else if provenance == FileContextProvenance::RemoteProvided {
        Err(violation("Remote-provided path resolves outside workspace"))
    } else if provenance == FileContextProvenance::UserProvided && op == FileOperation::Read {
        Ok(PathAccessType::External)
    } else if op == FileOperation::Read && read_exempt(&resolved) {
        Ok(PathAccessType::Workspace)
    } else {
        Err(violation("Path outside workspace"))
    }
}

/// `absolute` did not canonicalize: accept it only as an absent ordinary leaf
/// under an existing parent that resolves inside the workspace.
fn resolve_unresolved_leaf(
    requested: &Path,
    absolute: &Path,
    workspace_canonical: &Path,
) -> Result<PathBuf, PermissionError> {
    let Some(parent) = absolute.parent() else {
        return Err(PermissionError::WorkspaceViolation(format!(
            "Path '{}' not in workspace — no parent directory",
            requested.display()
        )));
    };
    let Ok(canon_parent) = std::fs::canonicalize(parent) else {
        return Err(PermissionError::WorkspaceViolation(format!(
            "Path '{}' not in workspace — parent does not exist",
            requested.display()
        )));
    };
    if !canon_parent.starts_with(workspace_canonical) {
        return Err(violation("Parent directory resolves outside workspace"));
    }
    let Some(file_name) = absolute.file_name() else {
        return Ok(canon_parent);
    };
    let leaf = canon_parent.join(file_name);
    if !leaf.starts_with(&canon_parent) {
        return Err(violation("Path traversal detected via symlink"));
    }
    match std::fs::canonicalize(&leaf) {
        Ok(final_resolved) => {
            if final_resolved.starts_with(workspace_canonical) {
                Ok(final_resolved)
            } else {
                Err(violation("Symlink escape detected"))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // `canonicalize` also reports NotFound for a dangling symlink, so
            // NotFound alone does not prove the leaf is absent: only a leaf the
            // filesystem reports as absent *without following a link* is a
            // new-file candidate.
            match std::fs::symlink_metadata(&leaf) {
                Err(meta) if meta.kind() == std::io::ErrorKind::NotFound => Ok(leaf),
                _ => Err(violation(
                    "Path leaf is a link or could not be resolved — rejecting for safety",
                )),
            }
        }
        Err(_) => Err(violation("Path resolution failed — rejecting for safety")),
    }
}

/// Maximum file content carried by the workspace worker protocol.
#[cfg(target_os = "linux")]
pub(crate) const WORKSPACE_FILE_LIMIT: usize = 64 * 1024 * 1024;

/// Object-rooted worker operations, not yet connected to the file tools.
///
/// The worker must be a dedicated, single-threaded subprocess: opening the
/// inherited cwd and installing Landlock is irreversible for the calling thread
/// and inherited by its future children, not by existing sibling threads. Never
/// call `open_worker_root` from a general library caller or the main process.
/// Construct it before serving requests and perform every operation in that
/// same restricted domain. Close unrelated inherited file descriptors first.
///
/// `openat2` rejects escapes and uncertain resolution; Landlock additionally
/// authorizes the actual opens and namespace operations. A held parent alone is
/// not authority: another process can move it outside the workspace. A retained
/// target provides a snapshot, not an atomic conflict check or CAS. Neither
/// original-path immobility nor exclusion of in-workspace aliases is promised.
/// ABI 3 confines filesystem rights, not network, IPC, already-open descriptors,
/// or actions unknown to that ABI; the worker protocol must not expose general
/// commands or networking. Absolute paths and final write symlinks are rejected.
#[cfg(unix)]
mod held_authority {
    #[cfg(target_os = "linux")]
    use super::WORKSPACE_FILE_LIMIT;
    use std::ffi::{CString, OsStr};
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Component, Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[cfg(target_os = "linux")]
    const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
    #[cfg(target_os = "linux")]
    const RESOLVE_BENEATH: u64 = 0x08;
    static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    // Every filesystem right introduced through ABI 3, including REFER and
    // TRUNCATE. Unknown later rights and network rights are not claimed.
    // The worker only reads files, creates directories/files, and replaces or
    // removes files. Do not grant execute or creation of special objects.
    #[cfg(target_os = "linux")]
    const WORKSPACE_FS: u64 =
        (1 << 1) | (1 << 2) | (1 << 3) | (1 << 5) | (1 << 7) | (1 << 8) | (1 << 13) | (1 << 14);
    #[cfg(target_os = "linux")]
    const FS_ABI3: u64 = (1 << 15) - 1;

    #[cfg(target_os = "linux")]
    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    #[cfg(target_os = "linux")]
    fn restrict_to_workspace(root: &File) -> io::Result<()> {
        // Querying and creating the ruleset fail closed on unsupported kernels.
        let abi = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<u8>(),
                0usize,
                1u32,
            )
        };
        if abi < 0 {
            return Err(io::Error::last_os_error());
        }
        if abi < 3 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Landlock ABI 3 required",
            ));
        }
        let handled = FS_ABI3;
        let fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &handled as *const u64,
                std::mem::size_of::<u64>(),
                0u32,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful create_ruleset returns an owned descriptor.
        let ruleset = unsafe { File::from_raw_fd(fd as i32) };
        let rule = PathBeneathAttr {
            allowed_access: WORKSPACE_FS,
            parent_fd: root.as_raw_fd(),
        };
        // SAFETY: rule and descriptors remain valid for each syscall.
        if unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset.as_raw_fd(),
                1u32,
                &rule,
                0u32,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        // no_new_privs and Landlock affect this thread irreversibly.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0u32) } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }

    fn c_string(value: &OsStr) -> io::Result<CString> {
        CString::new(value.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
    }

    #[cfg(target_os = "linux")]
    fn open_beneath(root: &File, path: &Path, flags: i32) -> io::Result<File> {
        let name = c_string(path.as_os_str())?;
        let how = OpenHow {
            flags: (flags | libc::O_CLOEXEC) as u64,
            mode: 0,
            resolve: RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS,
        };
        // SAFETY: `name` and `how` remain valid for the duration of the syscall;
        // success returns a new owned file descriptor.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                root.as_raw_fd(),
                name.as_ptr(),
                &how,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if fd < 0 {
            let error = io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::E2BIG)) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("secure openat2 resolution unavailable: {error}"),
                ));
            }
            return Err(error);
        }
        // SAFETY: the successful syscall returned an owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd as i32) })
    }
    fn validate_relative(path: &Path) -> io::Result<()> {
        if path.to_str().is_none()
            || path.as_os_str().is_empty()
            || path
                .components()
                .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid UTF-8 workspace-relative path",
            ));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    /// Open exactly once beneath an already-held root. Contained relative
    /// symlinks are allowed; absolute paths, traversal, and magic links are not.
    pub(crate) fn open_regular_read_beneath(root: &File, relative: &Path) -> io::Result<File> {
        validate_relative(relative)?;
        let file = open_beneath(root, relative, libc::O_RDONLY | libc::O_NONBLOCK)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "target is not a regular file",
            ));
        }
        Ok(file)
    }

    #[cfg(target_os = "linux")]
    // Walk prefixes from the root so relative symlinks are resolved under the
    // original root, rather than granting the held parent independent authority.
    fn parent_directory(root: &File, path: &Path, create: bool) -> io::Result<Option<File>> {
        let mut parent = open_beneath(root, Path::new("."), libc::O_PATH | libc::O_DIRECTORY)?;
        let mut prefix = PathBuf::new();
        for component in path.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            prefix.push(name);
            match open_beneath(root, &prefix, libc::O_PATH | libc::O_DIRECTORY) {
                Ok(next) => parent = next,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let name = c_string(name)?;
                    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
                    // Distinguish a missing component from a dangling symlink.
                    let exists = unsafe {
                        libc::fstatat(
                            parent.as_raw_fd(),
                            name.as_ptr(),
                            stat.as_mut_ptr(),
                            libc::AT_SYMLINK_NOFOLLOW,
                        )
                    };
                    if exists == 0 {
                        return Err(error);
                    }
                    let stat_error = io::Error::last_os_error();
                    if stat_error.kind() != io::ErrorKind::NotFound {
                        return Err(stat_error);
                    }
                    if !create {
                        return Ok(None);
                    }
                    // Another creator may win; the anchored open below validates
                    // the resulting entry regardless of mkdir's outcome.
                    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o777) } != 0 {
                        let mkdir_error = io::Error::last_os_error();
                        if mkdir_error.kind() != io::ErrorKind::AlreadyExists {
                            return Err(mkdir_error);
                        }
                    }
                    parent = open_beneath(root, &prefix, libc::O_PATH | libc::O_DIRECTORY)?;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(Some(parent))
    }

    #[cfg(target_os = "linux")]
    /// The inherited cwd object with the worker's workspace-only domain.
    pub struct WorkspaceAuthority {
        root: File,
    }

    enum Parent {
        Held(File),
        Missing { root: File, path: PathBuf },
    }

    /// The resolved leaf and its snapshot, retained until commit or delete.
    pub struct ResolvedFile {
        parent: Parent,
        leaf: CString,
        relative: PathBuf,
        original: Option<Vec<u8>>,
        mode: Option<u32>,
        ambient: Option<Ambient>,
    }

    struct Ambient {
        root: File,
        workspace: PathBuf,
        parent_path: PathBuf,
    }

    #[cfg(target_os = "linux")]
    impl WorkspaceAuthority {
        /// Open `.` before restricting the dedicated worker thread. Failure
        /// never falls back to an unconfined authority; a failed restriction
        /// can still leave no_new_privs set, so the worker must exit on error.
        pub fn open_worker_root() -> io::Result<Self> {
            let name = c_string(OsStr::new("."))?;
            // SAFETY: name is NUL-terminated and the descriptor is owned.
            let fd = unsafe {
                libc::open(
                    name.as_ptr(),
                    libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let root = unsafe { File::from_raw_fd(fd) };
            open_beneath(&root, Path::new("."), libc::O_PATH | libc::O_DIRECTORY)?;
            restrict_to_workspace(&root)?;
            Ok(Self { root })
        }

        // Pure descriptor tests only; never use this constructor for a worker.
        #[cfg(test)]
        pub(super) fn open(root: &Path) -> io::Result<Self> {
            let root = File::open(root)?;
            open_beneath(&root, Path::new("."), libc::O_PATH | libc::O_DIRECTORY)?;
            Ok(Self { root })
        }

        fn relative(&self, path: &Path) -> io::Result<PathBuf> {
            validate_relative(path)?;
            Ok(path.to_path_buf())
        }

        /// Open an existing file beneath this authority. The returned descriptor
        /// is the object to read; callers must not reopen its pathname.
        pub fn open_read(&self, path: &Path) -> io::Result<File> {
            open_regular_read_beneath(&self.root, path)
        }

        /// Resolve a regular leaf or a missing leaf/parent without creating
        /// anything. Symlink leaves are rejected, including dangling links.
        pub fn resolve_file(&self, path: &Path) -> io::Result<ResolvedFile> {
            let relative = self.relative(path)?;
            let leaf = relative.file_name().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "file path has no leaf")
            })?;
            let leaf = c_string(leaf)?;
            let parent_path = relative
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let parent = parent_directory(&self.root, parent_path, false)?;
            resolve_leaf(relative, leaf, parent, RewindRoot::Worker(&self.root))
        }
    }
    // Ambient rewinds are pathname-integrity checks, not a sandbox. Even after
    // revalidation an unrestricted same-user process can move a directory
    // between checks and syscalls; neither this nor the snapshot is a CAS.
    fn ambient_parent(root: &File, path: &Path, create: bool) -> io::Result<Option<File>> {
        let device = root.metadata()?.dev();
        let mut parent = root.try_clone()?;
        for component in path.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            let name = c_string(name)?;
            let open = || unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            let mut fd = open();
            if fd < 0 && io::Error::last_os_error().kind() == io::ErrorKind::NotFound {
                if !create {
                    return Ok(None);
                }
                if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o777) } != 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::AlreadyExists {
                        return Err(error);
                    }
                }
                fd = open();
            }
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let next = unsafe { File::from_raw_fd(fd) };
            if next.metadata()?.dev() != device {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "workspace mount boundary",
                ));
            }
            parent = next;
        }
        Ok(Some(parent))
    }

    fn same_file(left: &File, right: &File) -> io::Result<bool> {
        let left = left.metadata()?;
        let right = right.metadata()?;
        Ok(left.dev() == right.dev() && left.ino() == right.ino())
    }

    impl Ambient {
        fn named_root(&self) -> io::Result<File> {
            let name = c_string(self.workspace.as_os_str())?;
            let fd = unsafe {
                libc::open(
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let named_root = unsafe { File::from_raw_fd(fd) };
            if !same_file(&self.root, &named_root)? {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "workspace root changed",
                ));
            }
            Ok(named_root)
        }

        fn revalidate(&self, parent: &File) -> io::Result<()> {
            let named_root = self.named_root()?;
            let named_parent = ambient_parent(&named_root, &self.parent_path, false)?;
            if !named_parent
                .as_ref()
                .map(|p| same_file(parent, p))
                .transpose()?
                .unwrap_or(false)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "workspace ancestry changed",
                ));
            }
            Ok(())
        }
    }

    /// Resolve a snapshot's absolute target against the actual workspace.
    /// No symlink component is followed below the verified workspace root.
    pub(crate) fn resolve_ambient_rewind_target(
        workspace: &Path,
        target: &Path,
    ) -> io::Result<ResolvedFile> {
        let workspace = std::fs::canonicalize(workspace)?;
        let relative = target
            .strip_prefix(&workspace)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "target outside workspace"))?
            .to_path_buf();
        validate_relative(&relative)?;
        let leaf = c_string(relative.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "file path has no leaf")
        })?)?;
        let parent_path = relative
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_path_buf();
        let name = c_string(workspace.as_os_str())?;
        let fd = unsafe {
            libc::open(
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let root = unsafe { File::from_raw_fd(fd) };
        let parent = ambient_parent(&root, &parent_path, false)?;
        let ambient = Ambient {
            root,
            workspace,
            parent_path,
        };
        if let Some(parent) = &parent {
            ambient.revalidate(parent)?;
        }
        resolve_leaf(relative, leaf, parent, RewindRoot::Ambient(ambient))
    }

    enum RewindRoot<'a> {
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        Worker(&'a File),
        Ambient(Ambient),
    }

    fn resolve_leaf(
        relative: PathBuf,
        leaf: CString,
        parent: Option<File>,
        root: RewindRoot<'_>,
    ) -> io::Result<ResolvedFile> {
        let (root_file, ambient) = match &root {
            RewindRoot::Worker(file) => (*file, false),
            RewindRoot::Ambient(ambient) => (&ambient.root, true),
        };
        let Some(parent) = parent else {
            let path = relative
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
                .to_path_buf();
            return Ok(ResolvedFile {
                parent: Parent::Missing {
                    root: root_file.try_clone()?,
                    path,
                },
                leaf,
                relative,
                original: None,
                mode: None,
                ambient: match root {
                    RewindRoot::Ambient(ambient) => Some(ambient),
                    RewindRoot::Worker(_) => None,
                },
            });
        };
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                leaf.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            )
        };
        let (original, mode) = if fd < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::NotFound {
                return Err(error);
            }
            (None, None)
        } else {
            let mut file = unsafe { File::from_raw_fd(fd) };
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "target is not a regular file",
                ));
            }
            if ambient && metadata.dev() != root_file.metadata()?.dev() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "workspace mount boundary",
                ));
            }
            let mut bytes = Vec::new();
            #[cfg(target_os = "linux")]
            if !ambient {
                file.take((WORKSPACE_FILE_LIMIT + 1) as u64)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > WORKSPACE_FILE_LIMIT {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "workspace file exceeds size limit",
                    ));
                }
            } else {
                file.read_to_end(&mut bytes)?;
            }
            #[cfg(not(target_os = "linux"))]
            file.read_to_end(&mut bytes)?;
            (Some(bytes), Some(metadata.mode() & 0o777))
        };
        let ambient = match root {
            RewindRoot::Ambient(ambient) => Some(ambient),
            RewindRoot::Worker(_) => None,
        };
        Ok(ResolvedFile {
            parent: Parent::Held(parent),
            leaf,
            relative,
            original,
            mode,
            ambient,
        })
    }

    fn publish(
        parent: &File,
        source: &CString,
        target: &CString,
        exclusive: bool,
    ) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::renameat2(
                parent.as_raw_fd(),
                source.as_ptr(),
                parent.as_raw_fd(),
                target.as_ptr(),
                if exclusive { libc::RENAME_NOREPLACE } else { 0 },
            )
        };
        #[cfg(target_os = "macos")]
        let result = unsafe {
            libc::renameatx_np(
                parent.as_raw_fd(),
                source.as_ptr(),
                parent.as_raw_fd(),
                target.as_ptr(),
                if exclusive { libc::RENAME_EXCL } else { 0 },
            )
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let result = if exclusive {
            // POSIX hard-link publication is no-replace. Remove the staging
            // link after publication; failure leaves only an extra temporary link.
            let result = unsafe {
                libc::linkat(
                    parent.as_raw_fd(),
                    source.as_ptr(),
                    parent.as_raw_fd(),
                    target.as_ptr(),
                    0,
                )
            };
            if result == 0 {
                unsafe { libc::unlinkat(parent.as_raw_fd(), source.as_ptr(), 0) };
            }
            result
        } else {
            unsafe {
                libc::renameat(
                    parent.as_raw_fd(),
                    source.as_ptr(),
                    parent.as_raw_fd(),
                    target.as_ptr(),
                )
            }
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    struct Staged<'a> {
        parent: &'a File,
        name: CString,
        present: bool,
    }

    impl Drop for Staged<'_> {
        fn drop(&mut self) {
            if self.present {
                // Best effort, including on early return or unwind. The worker's
                // domain still checks the actual unlink.
                unsafe { libc::unlinkat(self.parent.as_raw_fd(), self.name.as_ptr(), 0) };
            }
        }
    }

    impl ResolvedFile {
        pub fn relative_path(&self) -> &Path {
            &self.relative
        }

        /// `Some(&[])` represents an existing empty file; `None` means absent.
        pub fn original(&self) -> Option<&[u8]> {
            self.original.as_deref()
        }

        /// Stage and rename in the retained parent. New targets use exclusive
        /// publication; existing targets may have changed since the snapshot.
        /// Returns the committed file's (device, inode). Replacement breaks hard links and
        /// retains only ordinary mode bits.
        /// Missing parents are created here, not during resolution. On failure,
        /// temporary-file cleanup is best effort and created directories remain.
        pub fn commit(&self, bytes: &[u8]) -> io::Result<(u64, u64)> {
            #[cfg(target_os = "linux")]
            if self.ambient.is_none() && bytes.len() > WORKSPACE_FILE_LIMIT {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "workspace file exceeds size limit",
                ));
            }
            let created_parent;
            let parent = match &self.parent {
                Parent::Held(parent) => parent,
                Parent::Missing { root, path } => {
                    created_parent = if let Some(ambient) = &self.ambient {
                        ambient.named_root()?;
                        ambient_parent(root, path, true)?
                    } else {
                        #[cfg(target_os = "linux")]
                        {
                            parent_directory(root, path, true)?
                        }
                        #[cfg(not(target_os = "linux"))]
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::Unsupported,
                                "worker unavailable",
                            ));
                        }
                    }
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "parent disappeared"))?;
                    &created_parent
                }
            };
            if let Some(ambient) = &self.ambient {
                ambient.revalidate(parent)?;
            }
            let mut staged = None;
            // Names are predictable, so collisions are bounded and O_EXCL is
            // essential. No writable descriptor exists before confinement.
            for _ in 0..128 {
                let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
                let name = CString::new(format!(".rustain-{}-{sequence}.tmp", std::process::id()))
                    .expect("generated name has no NUL");
                let fd = unsafe {
                    libc::openat(
                        parent.as_raw_fd(),
                        name.as_ptr(),
                        libc::O_WRONLY
                            | libc::O_CREAT
                            | libc::O_EXCL
                            | libc::O_CLOEXEC
                            | libc::O_NOFOLLOW,
                        0o666,
                    )
                };
                if fd >= 0 {
                    // SAFETY: openat returned an owned descriptor.
                    staged = Some((
                        Staged {
                            parent,
                            name,
                            present: true,
                        },
                        unsafe { File::from_raw_fd(fd) },
                    ));
                    break;
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
            let (mut staged, mut temp) = staged.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "temporary name collision limit reached",
                )
            })?;
            temp.write_all(bytes)?;
            if let Some(mode) = self.mode {
                temp.set_permissions(std::fs::Permissions::from_mode(mode))?;
            }
            if let Some(ambient) = &self.ambient {
                ambient.revalidate(parent)?;
            }
            // Identity (device, inode) of the committed file, from the descriptor that wrote
            // it: the rename below preserves it, so no later pathname lookup is needed.
            let identity = {
                use std::os::unix::fs::MetadataExt as _;
                let meta = temp.metadata()?;
                (meta.dev(), meta.ino())
            };
            publish(parent, &staged.name, &self.leaf, self.original.is_none())?;
            staged.present = false;
            Ok(identity)
        }

        /// Delete an existing snapshot's leaf without following it. A target
        /// absent at resolution is never deleted, even if it appears later.
        /// This is not an atomic identity or conflict check.
        pub fn delete(&self) -> io::Result<()> {
            if self.original.is_none() {
                return Err(io::Error::new(io::ErrorKind::NotFound, "target was absent"));
            }
            let Parent::Held(parent) = &self.parent else {
                return Err(io::Error::new(io::ErrorKind::NotFound, "parent was absent"));
            };
            if let Some(ambient) = &self.ambient {
                ambient.revalidate(parent)?;
            }
            // SAFETY: the held parent and NUL-terminated leaf remain valid.
            if unsafe { libc::unlinkat(parent.as_raw_fd(), self.leaf.as_ptr(), 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
}

#[cfg(unix)]
pub use held_authority::ResolvedFile;
#[cfg(target_os = "linux")]
pub use held_authority::WorkspaceAuthority;

#[cfg(unix)]
pub(crate) use held_authority::resolve_ambient_rewind_target;

#[cfg(target_os = "linux")]
pub(crate) use held_authority::open_regular_read_beneath;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn ambient_rewind_handles_existing_and_absent_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let existing_path = root.join("existing");
        std::fs::write(&existing_path, b"before").unwrap();
        let existing = resolve_ambient_rewind_target(&root, &existing_path).unwrap();
        assert_eq!(existing.original(), Some(&b"before"[..]));
        existing.commit(b"after").unwrap();
        assert_eq!(std::fs::read(&existing_path).unwrap(), b"after");

        let new_path = root.join("missing/nested/file");
        let new_file = resolve_ambient_rewind_target(&root, &new_path).unwrap();
        assert_eq!(new_file.original(), None);
        assert!(!root.join("missing").exists());
        new_file.commit(b"created").unwrap();
        assert_eq!(std::fs::read(&new_path).unwrap(), b"created");
        assert_eq!(
            new_file.commit(b"again").unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );

        let created = resolve_ambient_rewind_target(&root, &new_path).unwrap();
        created.delete().unwrap();
        assert!(!new_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn ambient_rewind_rejects_symlinks_and_changed_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir(root.join("dir")).unwrap();
        std::fs::write(root.join("dir/file"), b"old").unwrap();
        std::os::unix::fs::symlink("dir", root.join("alias")).unwrap();
        std::os::unix::fs::symlink("dir/file", root.join("leaf")).unwrap();
        assert!(resolve_ambient_rewind_target(&root, &root.join("alias/file")).is_err());
        assert!(resolve_ambient_rewind_target(&root, &root.join("leaf")).is_err());
        let file = resolve_ambient_rewind_target(&root, &root.join("dir/file")).unwrap();
        std::fs::rename(root.join("dir"), root.join("moved")).unwrap();
        std::fs::create_dir(root.join("dir")).unwrap();
        assert!(file.commit(b"new").is_err());
        assert!(file.delete().is_err());
        assert_eq!(std::fs::read(root.join("moved/file")).unwrap(), b"old");
    }

    fn blocked() -> Vec<String> {
        DEFAULT_BLOCKED_PATH_PREFIXES
            .iter()
            .map(|prefix| (*prefix).to_string())
            .collect()
    }

    fn check(workspace: &Path, path: &Path, op: FileOperation) -> Result<PathAccessType, String> {
        confine(
            workspace,
            &blocked(),
            path,
            op,
            FileContextProvenance::ModelSuggested,
            &|_| false,
        )
        .map_err(|e| e.to_string())
    }

    #[test]
    fn an_absent_leaf_under_an_existing_workspace_parent_is_a_new_file_candidate() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("sub")).unwrap();
        assert_eq!(
            check(tmp.path(), Path::new("sub/new.txt"), FileOperation::Write),
            Ok(PathAccessType::Workspace)
        );
    }

    #[test]
    fn an_unverifiable_parent_and_traversal_are_denied() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(
            check(
                tmp.path(),
                Path::new("missing/new.txt"),
                FileOperation::Write
            )
            .unwrap_err()
            .contains("parent does not exist")
        );
        assert!(
            check(tmp.path(), Path::new("../x"), FileOperation::Write)
                .unwrap_err()
                .contains("traversal")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_leaf_is_denied_whether_it_points_inside_or_outside() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(tmp.path()).unwrap();
        std::os::unix::fs::symlink(ws.join("not-yet"), ws.join("inside")).unwrap();
        std::os::unix::fs::symlink("/nonexistent-q6-target", ws.join("outside")).unwrap();
        for leaf in ["inside", "outside"] {
            for op in [FileOperation::Write, FileOperation::Read] {
                assert!(
                    check(&ws, Path::new(leaf), op)
                        .unwrap_err()
                        .contains("link or could not be resolved"),
                    "{leaf}/{op:?}"
                );
            }
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn held_authority_reads_and_commits_existing_and_new_files() {
        use std::io::Read;

        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("sub")).unwrap();
        std::fs::write(tmp.path().join("sub/empty"), b"").unwrap();
        let authority = WorkspaceAuthority::open(tmp.path()).unwrap();
        let existing = authority.resolve_file(Path::new("sub/empty")).unwrap();
        assert_eq!(existing.relative_path(), Path::new("sub/empty"));
        assert_eq!(existing.original(), Some(&b""[..]));
        existing.commit(b"updated").unwrap();
        let mut contents = Vec::new();
        authority
            .open_read(Path::new("sub/empty"))
            .unwrap()
            .read_to_end(&mut contents)
            .unwrap();
        assert_eq!(contents, b"updated");

        let new_file = authority.resolve_file(Path::new("sub/new")).unwrap();
        assert_eq!(new_file.original(), None);
        new_file.commit(b"created").unwrap();
        assert_eq!(
            std::fs::read(tmp.path().join("sub/new")).unwrap(),
            b"created"
        );
        assert_eq!(
            new_file.commit(b"again").unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        let nested = authority
            .resolve_file(Path::new("missing/deep/file"))
            .unwrap();
        assert_eq!(nested.original(), None);
        assert!(!tmp.path().join("missing").exists());
        assert_eq!(
            nested.delete().unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        nested.commit(b"nested").unwrap();
        assert_eq!(
            std::fs::read(tmp.path().join("missing/deep/file")).unwrap(),
            b"nested"
        );
        let nested = authority
            .resolve_file(Path::new("missing/deep/file"))
            .unwrap();
        nested.delete().unwrap();
        assert!(!tmp.path().join("missing/deep/file").exists());
        assert!(authority.resolve_file(Path::new("../other")).is_err());
        assert!(authority.open_read(&tmp.path().join("sub/empty")).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn held_authority_supports_relative_in_root_symlinks_for_reads_and_parents() {
        use std::io::Read;

        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("dir")).unwrap();
        std::fs::write(tmp.path().join("dir/file"), b"hello").unwrap();
        std::os::unix::fs::symlink("dir", tmp.path().join("alias")).unwrap();
        std::os::unix::fs::symlink("dir/file", tmp.path().join("file-link")).unwrap();
        let authority = WorkspaceAuthority::open(tmp.path()).unwrap();
        let mut contents = Vec::new();
        authority
            .open_read(Path::new("file-link"))
            .unwrap()
            .read_to_end(&mut contents)
            .unwrap();
        assert_eq!(contents, b"hello");
        assert!(authority.resolve_file(Path::new("file-link")).is_err());
        let file = authority.resolve_file(Path::new("alias/new")).unwrap();
        file.commit(b"new").unwrap();
        assert_eq!(std::fs::read(tmp.path().join("dir/new")).unwrap(), b"new");
    }
}
