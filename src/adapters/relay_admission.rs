//! Who `rustain relay serve --admission-workspace` carries (Story 26.1, FR197,
//! ADR-26-1-01).
//!
//! # One decision per handshake
//!
//! [`WorkspaceAdmission`] is the `iroh_relay::server::AccessControl` installed by
//! [`crate::adapters::relay_server::build_server_config`]. Upstream calls
//! `on_connect` **after** the client proved possession of its endpoint key and
//! **before** the connection is registered, so
//! `ClientRequest::endpoint_id()` is an authenticated public key, not a claimed
//! alias, header or ticket. That key becomes a [`PeerId`], and the existing
//! strict transport verdict ([`peer_dial_verdict`]) judges it against the
//! operator's roster, so the relay and the peer transport can never disagree
//! about what a roster means.
//!
//! # The roster is read at admission, not cached
//!
//! Each new connection reopens `<root>/.rustain/p2p.json` on a bounded blocking
//! path and judges one capped snapshot. ⛔ No cache, no timer, no start-time copy:
//! a removed pin stops admitting at the next handshake, and a roster that has
//! become empty, missing, malformed, oversized, unreadable or unsafe admits
//! nobody, **including an identity that was admitted a moment earlier**. An empty
//! valid roster is not an error and admits nobody either.
//!
//! # Only the operator controls membership
//!
//! The root is chosen by the operator on the command line. The directory chain
//! and the roster are opened descriptor by descriptor with `O_NOFOLLOW` from `/`,
//! so a symlink anywhere on the path, or a directory replaced between a check and
//! an open, cannot redirect the read; every directory and the roster must be owned
//! by root or by the account running the relay and writable by neither group nor
//! others (a root-owned sticky directory such as `/tmp` is accepted *above* the
//! root, where it cannot rename the root's entries). The roster the relay reads
//! is therefore one a distinct read-only service account can read and nobody but
//! the managing account can change.
//!
//! # Refusals are visible and bounded
//!
//! The first refusal in a quiet relay prints at once. After that at most one
//! detail line and one suppressed-count summary are printed per one-second
//! window, with every other refusal counted in a saturating counter. A detail
//! carries only the canonical public peer id and a fixed reason class; ⛔ never a
//! request, header, ticket, alias, address or any text from the roster file. The
//! client is refused whatever the log budget.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh_relay::server::{Access, AccessControl, ClientRequest};
use tokio::sync::{Mutex, Semaphore};

use crate::adapters::peer_authority::roster_codec::parse_workspace_p2p_config;
use crate::domain::models::PeerId;
use crate::domain::services::peer_dial::{PeerDialRefusal, PeerDialVerdict, peer_dial_verdict};

/// The largest roster the relay will judge. A capped read, never metadata alone.
pub const ROSTER_MAX_BYTES: usize = 256 * 1024;

/// Simultaneous roster reads. A handshake that finds none free is refused as
/// `busy` rather than queued behind an unbounded backlog.
pub const MAX_CONCURRENT_READS: usize = 8;

/// The accounting window for visible refusals.
pub const REFUSAL_WINDOW: Duration = Duration::from_secs(1);

/// What the denied client is told. Fixed: it never carries roster or request text.
pub const DENIAL_REASON: &str = "relay admission refused";

/// Why a handshake was refused, as printed to the operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasonClass {
    /// The roster is sound and this identity is not in it (or has no pin).
    NotPinned,
    /// The roster is valid but lists nobody.
    Empty,
    /// The roster does not exist.
    Absent,
    /// The roster is malformed, oversized or unsafe (symlink, writable by
    /// another account, not a regular file, wrong owner).
    Invalid,
    /// The roster exists but could not be read.
    Unavailable,
    /// Too many roster reads were already in flight.
    Busy,
    /// The roster or a directory on its path carries an extended POSIX ACL, so
    /// its mode bits do not say who may write it.
    Acl,
    /// The roster or a directory on its path lives on a filesystem whose
    /// ownership and mode semantics are not known to be local and enforced.
    Fs,
}

impl ReasonClass {
    /// The fixed word printed in a refusal line.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotPinned => "not-pinned",
            Self::Empty => "empty",
            Self::Absent => "absent",
            Self::Invalid => "invalid",
            Self::Unavailable => "unavailable",
            Self::Busy => "busy",
            Self::Acl => "acl",
            Self::Fs => "fs",
        }
    }
}

/// Why an admission root is not usable. Reported before the relay binds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootRefusal {
    /// The directory (or an ancestor) does not exist.
    Missing {
        /// What the operator named.
        root: PathBuf,
    },
    /// Not a safe trust root: a symlink on the path, a non-directory, an owner
    /// other than root or the running account, or write access for group/others.
    Unsafe {
        /// What the operator named.
        root: PathBuf,
    },
    /// The directory exists but cannot be opened.
    Unreadable {
        /// What the operator named.
        root: PathBuf,
    },
    /// This platform cannot judge directory ownership and modes.
    UnsupportedPlatform,
}

impl RootRefusal {
    /// The operator-facing reason.
    #[must_use]
    pub fn statement(&self) -> String {
        match self {
            Self::Missing { root } => format!(
                "--admission-workspace {} does not exist; create the directory, then pin \
                 endpoints in it with rustain peer add. Nothing was started.",
                root.display()
            ),
            Self::Unsafe { root } => format!(
                "--admission-workspace {} is not a safe trust root: the path must be canonical \
                 (no symlink), and every directory on it must be owned by root or by the account \
                 running the relay, writable by neither group nor others, carry no extended ACL, \
                 and live on a local filesystem with known ownership semantics (ext2/3/4, xfs, \
                 btrfs, tmpfs, ramfs, overlayfs, f2fs, zfs, bcachefs; not a network or FUSE \
                 mount). Nothing was started.",
                root.display()
            ),
            Self::Unreadable { root } => format!(
                "--admission-workspace {} cannot be opened by this account. Nothing was started.",
                root.display()
            ),
            Self::UnsupportedPlatform => "--admission-workspace is only supported on Linux hosts, \
                 where directory ownership, modes and ACLs can be checked; use a Linux host, or \
                 --open to carry any endpoint. Nothing was started."
                .to_owned(),
        }
    }
}

impl fmt::Display for RootRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.statement())
    }
}

impl std::error::Error for RootRefusal {}

// ─── the safe reader ────────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
#[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
pub(crate) mod safe {
    use std::ffi::{CStr, CString, c_int};
    use std::io::Read as _;
    use std::os::fd::{AsRawFd, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::{Component, Path};

    use super::ROSTER_MAX_BYTES;

    /// A filesystem failure, classified without carrying any text.
    ///
    /// The reader and the two-pin writer (Story 26.2) share this module so that
    /// what one accepts the other produces: one set of descriptor checks.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Fault {
        Missing,
        Unsafe,
        Unreadable,
        /// An extended POSIX ACL (or one that could not be ruled out).
        Acl,
        /// A filesystem not known to enforce local ownership and modes.
        Fs,
        /// More than [`ROSTER_MAX_BYTES`].
        TooLarge,
        /// A write-side operation was refused (permissions or a read-only mount).
        WriteDenied,
        /// Any other failure of a write-side operation.
        Io,
    }

    /// `f_type` magics of the local filesystems whose uid/gid/mode semantics the
    /// kernel enforces and whose ACLs show up as the attributes probed below.
    /// Everything else (network mounts with fixed uid/mode such as CIFS/SMB2/NFS,
    /// FUSE, 9p, unknown) is refused: absence of an ACL attribute proves nothing
    /// there.
    const TRUSTED_FS_MAGICS: [u64; 9] = [
        0xEF53,      // ext2 / ext3 / ext4
        0x5846_5342, // xfs
        0x9123_683E, // btrfs
        0x0102_1994, // tmpfs
        0x8584_58F6, // ramfs
        0x794C_7630, // overlayfs
        0xF2F5_2010, // f2fs
        0x2FC1_2FC1, // zfs
        0xCA45_1A4E, // bcachefs
    ];

    /// Whether a `statfs` `f_type` names a trusted local filesystem.
    pub(super) fn fs_type_trusted(f_type: u64) -> bool {
        TRUSTED_FS_MAGICS.contains(&(f_type & 0xFFFF_FFFF))
    }

    fn fs_trusted(fd: &impl AsRawFd) -> Result<(), Fault> {
        // SAFETY: an all-zero `statfs` is a valid out-parameter.
        let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: live descriptor and a valid pointer.
        if unsafe { libc::fstatfs(fd.as_raw_fd(), &mut buf) } != 0 {
            return Err(Fault::Unreadable);
        }
        if fs_type_trusted(buf.f_type as u64) {
            Ok(())
        } else {
            Err(Fault::Fs)
        }
    }

    /// Whether an ACL extended attribute exists, from a `fgetxattr` outcome.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Presence {
        Absent,
        Present,
        Unknown,
    }

    /// Read the outcome of `fgetxattr(fd, "system.posix_acl_*", NULL, 0)`: a
    /// size means the attribute exists (the kernel stores no attribute for an ACL
    /// that mode bits express fully), `ENODATA` means none, `ENOTSUP` means the
    /// filesystem has no ACLs; anything else cannot be ruled out and is unknown.
    pub(super) fn presence_of(returned: isize, errno: i32) -> Presence {
        if returned >= 0 {
            return Presence::Present;
        }
        match errno {
            libc::ENODATA | libc::ENOTSUP => Presence::Absent,
            _ => Presence::Unknown,
        }
    }

    /// Fail closed on an extended access ACL (any entry) or, on a directory, a
    /// default ACL (it decides the ACL of files created later).
    fn acl_free(fd: &impl AsRawFd, directory: bool) -> Result<(), Fault> {
        let names: &[&CStr] = if directory {
            &[c"system.posix_acl_access", c"system.posix_acl_default"]
        } else {
            &[c"system.posix_acl_access"]
        };
        for name in names {
            // SAFETY: live descriptor, NUL-terminated name, null buffer of size 0
            // (a size query).
            let returned =
                unsafe { libc::fgetxattr(fd.as_raw_fd(), name.as_ptr(), std::ptr::null_mut(), 0) };
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if presence_of(returned, errno) != Presence::Absent {
                return Err(Fault::Acl);
            }
        }
        Ok(())
    }

    fn classify(error: &std::io::Error) -> Fault {
        match error.raw_os_error() {
            Some(libc::ENOENT) => Fault::Missing,
            // `O_NOFOLLOW` on a symlink, or a path component that is not a
            // directory: someone put something else where a directory belongs.
            Some(libc::ELOOP | libc::ENOTDIR) => Fault::Unsafe,
            _ => Fault::Unreadable,
        }
    }

    fn open_at(parent: Option<&OwnedFd>, name: &CStr, flags: c_int) -> Result<OwnedFd, Fault> {
        let flags = flags | libc::O_RDONLY | libc::O_CLOEXEC;
        // SAFETY: `name` is a NUL-terminated string and `parent`, when present,
        // is a live descriptor; the result is checked before it is owned.
        let fd = unsafe {
            match parent {
                Some(parent) => libc::openat(parent.as_raw_fd(), name.as_ptr(), flags),
                None => libc::open(name.as_ptr(), flags),
            }
        };
        if fd < 0 {
            return Err(classify(&std::io::Error::last_os_error()));
        }
        // SAFETY: `fd` is a fresh descriptor returned by the call above.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// The write-side class of an `errno`.
    fn write_fault(error: &std::io::Error) -> Fault {
        match error.raw_os_error() {
            Some(libc::EACCES | libc::EPERM | libc::EROFS) => Fault::WriteDenied,
            Some(libc::ELOOP | libc::ENOTDIR | libc::EISDIR) => Fault::Unsafe,
            Some(libc::ENOENT) => Fault::Missing,
            _ => Fault::Io,
        }
    }

    fn fstat(fd: &impl AsRawFd) -> Result<libc::stat, Fault> {
        // SAFETY: an all-zero `stat` is a valid out-parameter for `fstat`.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is live and `stat` is a valid pointer.
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } != 0 {
            return Err(Fault::Unreadable);
        }
        Ok(stat)
    }

    fn mode_of(stat: &libc::stat) -> u32 {
        u32::from(stat.st_mode)
    }

    fn euid() -> u32 {
        // SAFETY: `geteuid` has no preconditions.
        unsafe { libc::geteuid() }
    }

    /// Owned by root or by the account running the relay.
    fn trusted_owner(uid: u32, euid: u32) -> bool {
        uid == 0 || uid == euid
    }

    /// The directory policy, as a pure function of what `fstat` reported
    /// (`mode` includes the file-type bits). `ancestor` directories above the
    /// root may be a root-owned sticky directory (`/tmp`), which other accounts
    /// can add siblings to but cannot rename entries out of.
    pub(super) fn directory_trusted(mode: u32, uid: u32, euid: u32, ancestor: bool) -> bool {
        if mode & u32::from(libc::S_IFMT) != u32::from(libc::S_IFDIR) || !trusted_owner(uid, euid) {
            return false;
        }
        if mode & 0o022 == 0 {
            return true;
        }
        ancestor && uid == 0 && mode & u32::from(libc::S_ISVTX) != 0
    }

    /// The roster policy: a regular file, owned by root or the relay's own
    /// account, writable by neither group nor others.
    pub(super) fn roster_trusted(mode: u32, uid: u32, euid: u32) -> bool {
        mode & u32::from(libc::S_IFMT) == u32::from(libc::S_IFREG)
            && trusted_owner(uid, euid)
            && mode & 0o022 == 0
    }

    fn directory_ok(stat: &libc::stat, ancestor: bool) -> bool {
        directory_trusted(mode_of(stat), stat.st_uid, euid(), ancestor)
    }

    const DIR: c_int = libc::O_DIRECTORY | libc::O_NOFOLLOW;

    /// Open the admission root by walking from `/`, one descriptor per
    /// component, never following a symlink.
    pub(crate) fn open_root(root: &Path) -> Result<OwnedFd, Fault> {
        open_root_recording(root, &mut Vec::new())
    }

    /// [`open_root`], also reporting the permission bits of **every** directory it
    /// opened (`/` first, the root last), so a deployment contract about who can
    /// traverse the chain is judged on the very descriptors that were used.
    pub(crate) fn open_root_recording(root: &Path, modes: &mut Vec<u32>) -> Result<OwnedFd, Fault> {
        if !root.is_absolute() {
            return Err(Fault::Unsafe);
        }
        let mut names = Vec::new();
        for component in root.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(name) => names.push(name),
                _ => return Err(Fault::Unsafe),
            }
        }
        let mut dir = open_at(None, c"/", DIR)?;
        if !directory_ok(&fstat(&dir)?, !names.is_empty()) {
            return Err(Fault::Unsafe);
        }
        fs_trusted(&dir)?;
        acl_free(&dir, true)?;
        modes.push(mode_of(&fstat(&dir)?) & 0o7777);
        for (index, name) in names.iter().enumerate() {
            let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| Fault::Unsafe)?;
            let child = open_at(Some(&dir), &name, DIR)?;
            let stat = fstat(&child)?;
            if !directory_ok(&stat, index + 1 < names.len()) {
                return Err(Fault::Unsafe);
            }
            fs_trusted(&child)?;
            acl_free(&child, true)?;
            modes.push(mode_of(&stat) & 0o7777);
            dir = child;
        }
        Ok(dir)
    }

    /// The checked `.rustain` state directory under an opened root.
    pub(crate) fn open_state_dir(root: &OwnedFd) -> Result<OwnedFd, Fault> {
        open_state_dir_recording(root, &mut Vec::new())
    }

    /// [`open_state_dir`], also reporting the directory's permission bits.
    pub(crate) fn open_state_dir_recording(
        root: &OwnedFd,
        modes: &mut Vec<u32>,
    ) -> Result<OwnedFd, Fault> {
        let state_dir = open_at(Some(root), c".rustain", DIR)?;
        let stat = fstat(&state_dir)?;
        if !directory_ok(&stat, false) {
            return Err(Fault::Unsafe);
        }
        fs_trusted(&state_dir)?;
        acl_free(&state_dir, true)?;
        modes.push(mode_of(&stat) & 0o7777);
        Ok(state_dir)
    }

    #[cfg(test)]
    thread_local! {
        /// Test seam: make the next directory syncs on this thread fail.
        pub(crate) static FAIL_DIR_SYNC: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    /// `fsync` a directory descriptor. `false` when the sync did not succeed.
    pub(crate) fn sync_dir(dir: &impl AsRawFd) -> bool {
        #[cfg(test)]
        if FAIL_DIR_SYNC.with(std::cell::Cell::get) {
            return false;
        }
        // SAFETY: live directory descriptor.
        unsafe { libc::fsync(dir.as_raw_fd()) == 0 }
    }

    /// What the reader demands of an opened roster: a regular file owned by root
    /// or this account, writable by neither group nor others, on a trusted
    /// filesystem, with no extended ACL. Also applied to a replacement before it
    /// is renamed into place.
    pub(crate) fn verify_roster(fd: &impl AsRawFd) -> Result<libc::stat, Fault> {
        let stat = fstat(fd)?;
        if !roster_trusted(mode_of(&stat), stat.st_uid, euid()) {
            return Err(Fault::Unsafe);
        }
        fs_trusted(fd)?;
        acl_free(fd, false)?;
        Ok(stat)
    }

    /// Open the roster inside `state_dir` and check it.
    pub(crate) fn open_roster(state_dir: &OwnedFd) -> Result<(OwnedFd, libc::stat), Fault> {
        // `O_NONBLOCK` so that a FIFO planted at the roster's name cannot park
        // this thread; the type check refuses it.
        let file = open_at(
            Some(state_dir),
            c"p2p.json",
            libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )?;
        let stat = verify_roster(&file)?;
        Ok((file, stat))
    }

    /// Read at most [`ROSTER_MAX_BYTES`] from an opened roster.
    pub(crate) fn read_capped(file: OwnedFd) -> Result<Vec<u8>, Fault> {
        let mut bytes = Vec::new();
        std::fs::File::from(file)
            .take(ROSTER_MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Fault::Unreadable)?;
        if bytes.len() > ROSTER_MAX_BYTES {
            return Err(Fault::TooLarge);
        }
        Ok(bytes)
    }

    /// Read one capped snapshot of `.rustain/p2p.json` under an opened root.
    pub(super) fn read_roster(root: &OwnedFd) -> Result<Vec<u8>, Fault> {
        let state_dir = open_state_dir(root)?;
        let (file, _) = open_roster(&state_dir)?;
        read_capped(file)
    }

    const LOCK_NAME: &CStr = c"p2p.json.lock";

    /// The exclusive `flock` on `p2p.json.lock`, released when dropped.
    ///
    /// It is the **same inode** `P2pConfigWriteLock` (manual `peer add` and
    /// `peer revoke`) takes, so a pair publication and a manual mutation
    /// serialize on one lock. The file is created if absent, never unlinked or
    /// replaced.
    pub(crate) struct Lock(#[allow(dead_code)] OwnedFd);

    /// Take the roster lock through the verified state directory.
    pub(crate) fn lock_roster(state_dir: &OwnedFd) -> Result<Lock, Fault> {
        for _ in 0..4 {
            // SAFETY: NUL-terminated name, live directory descriptor, result checked.
            let raw = unsafe {
                libc::openat(
                    state_dir.as_raw_fd(),
                    LOCK_NAME.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_NOFOLLOW
                        | libc::O_NONBLOCK
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if raw < 0 {
                return Err(write_fault(&std::io::Error::last_os_error()));
            }
            // SAFETY: a fresh descriptor from the call above.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let stat = fstat(&fd)?;
            if mode_of(&stat) & u32::from(libc::S_IFMT) != u32::from(libc::S_IFREG)
                || !trusted_owner(stat.st_uid, euid())
                || mode_of(&stat) & 0o022 != 0
            {
                return Err(Fault::Unsafe);
            }
            loop {
                // SAFETY: live descriptor.
                if unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX) } == 0 {
                    break;
                }
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    return Err(Fault::Io);
                }
            }
            // A lock taken on an inode that is no longer the named one excludes
            // nobody: look again.
            // SAFETY: an all-zero `stat` is a valid out-parameter.
            let mut named: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: live descriptor, NUL-terminated name, valid pointer.
            let seen = unsafe {
                libc::fstatat(
                    state_dir.as_raw_fd(),
                    LOCK_NAME.as_ptr(),
                    &mut named,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if seen == 0 && named.st_ino == stat.st_ino && named.st_dev == stat.st_dev {
                return Ok(Lock(fd));
            }
        }
        Err(Fault::Io)
    }

    /// A replacement roster being prepared beside the real one.
    ///
    /// Created `0600` through the verified state directory descriptor; removed
    /// again on drop unless it was renamed into place, so a failure at any step
    /// leaves the old roster alone and no temporary file behind.
    pub(crate) struct Temp<'a> {
        dir: &'a OwnedFd,
        name: CString,
        pub(crate) file: std::fs::File,
        linked: bool,
    }

    /// What became of a replacement attempt.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Replace {
        /// The old roster is still the visible one.
        NotReplaced(Fault),
        /// The new roster was renamed in but the directory could not be synced:
        /// either roster may be visible after a crash.
        Unsynced,
    }

    pub(crate) fn create_temp(dir: &OwnedFd) -> Result<Temp<'_>, Fault> {
        use rand_core::RngCore as _;
        let mut random = [0_u8; 8];
        rand_core::OsRng.fill_bytes(&mut random);
        let name = CString::new(format!(".p2p-config-{}.tmp", hex::encode(random)))
            .map_err(|_| Fault::Io)?;
        // SAFETY: NUL-terminated name, live directory descriptor, result checked.
        let raw = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw < 0 {
            return Err(write_fault(&std::io::Error::last_os_error()));
        }
        // SAFETY: a fresh descriptor from the call above.
        let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(raw) });
        Ok(Temp {
            dir,
            name,
            file,
            linked: true,
        })
    }

    impl Temp<'_> {
        /// One descriptor-relative atomic rename over `p2p.json`, then fsync of
        /// the same directory descriptor.
        pub(crate) fn replace_roster(mut self) -> Result<(), Replace> {
            // SAFETY: live directory descriptor, NUL-terminated names.
            let renamed = unsafe {
                libc::renameat(
                    self.dir.as_raw_fd(),
                    self.name.as_ptr(),
                    self.dir.as_raw_fd(),
                    c"p2p.json".as_ptr(),
                )
            };
            if renamed != 0 {
                return Err(Replace::NotReplaced(write_fault(
                    &std::io::Error::last_os_error(),
                )));
            }
            self.linked = false;
            if !sync_dir(self.dir) {
                return Err(Replace::Unsynced);
            }
            Ok(())
        }
    }

    impl Drop for Temp<'_> {
        fn drop(&mut self) {
            if self.linked {
                // SAFETY: live directory descriptor, NUL-terminated name.
                unsafe {
                    libc::unlinkat(self.dir.as_raw_fd(), self.name.as_ptr(), 0);
                }
            }
        }
    }
}

/// Whether `root` can be this relay's trust root, judged before anything binds.
pub fn validate_root(root: &Path) -> Result<(), RootRefusal> {
    #[cfg(target_os = "linux")]
    {
        safe::open_root(root)
            .map(drop)
            .map_err(|fault| match fault {
                safe::Fault::Missing => RootRefusal::Missing {
                    root: root.to_path_buf(),
                },
                safe::Fault::Unsafe => RootRefusal::Unsafe {
                    root: root.to_path_buf(),
                },
                safe::Fault::Unreadable => RootRefusal::Unreadable {
                    root: root.to_path_buf(),
                },
                safe::Fault::Acl | safe::Fault::Fs => RootRefusal::Unsafe {
                    root: root.to_path_buf(),
                },
                safe::Fault::TooLarge | safe::Fault::WriteDenied | safe::Fault::Io => {
                    RootRefusal::Unreadable {
                        root: root.to_path_buf(),
                    }
                }
            })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = root;
        Err(RootRefusal::UnsupportedPlatform)
    }
}

/// One bounded snapshot of the roster text, or the class that refuses everyone.
fn read_roster_text(root: &Path) -> Result<String, ReasonClass> {
    #[cfg(target_os = "linux")]
    {
        let fault_class = |fault| match fault {
            safe::Fault::Missing => ReasonClass::Absent,
            safe::Fault::Unsafe => ReasonClass::Invalid,
            safe::Fault::Unreadable | safe::Fault::WriteDenied | safe::Fault::Io => {
                ReasonClass::Unavailable
            }
            safe::Fault::TooLarge => ReasonClass::Invalid,
            safe::Fault::Acl => ReasonClass::Acl,
            safe::Fault::Fs => ReasonClass::Fs,
        };
        let dir = safe::open_root(root).map_err(fault_class)?;
        let bytes = safe::read_roster(&dir).map_err(fault_class)?;
        String::from_utf8(bytes).map_err(|_| ReasonClass::Invalid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = root;
        Err(ReasonClass::Unavailable)
    }
}

/// The verdict on one roster snapshot for one authenticated identity.
///
/// Only [`PeerDialVerdict::Admit`] admits; every other outcome, including a
/// refusal variant this code has never heard of, is a refusal.
fn judge(peer: &PeerId, roster: &str) -> Result<(), ReasonClass> {
    let state = parse_workspace_p2p_config(roster, Path::new("p2p.json"));
    match peer_dial_verdict(peer, &state) {
        PeerDialVerdict::Admit => Ok(()),
        PeerDialVerdict::Refuse(PeerDialRefusal::EmptyAllowlist) => Err(ReasonClass::Empty),
        PeerDialVerdict::Refuse(PeerDialRefusal::ConfigAbsent) => Err(ReasonClass::Absent),
        PeerDialVerdict::Refuse(
            PeerDialRefusal::NotAllowlisted { .. } | PeerDialRefusal::MissingPinnedKey { .. },
        ) => Err(ReasonClass::NotPinned),
        PeerDialVerdict::Refuse(_) => Err(ReasonClass::Invalid),
    }
}

/// Reopen the roster under `root` and judge `peer` against it. Blocking I/O.
pub fn decide(root: &Path, peer: &PeerId) -> Result<(), ReasonClass> {
    judge(peer, &read_roster_text(root)?)
}

// ─── bounded refusal reporting ──────────────────────────────────────────────

/// What one refusal should print right now.
#[derive(Debug, Default, PartialEq, Eq)]
struct Accounting {
    /// Print the detail line for this refusal.
    detail: bool,
    /// Print a summary of this many refusals suppressed in the window that just
    /// ended (it ended before the timer got to it).
    late_summary: Option<u64>,
    /// The window this refusal was accounted in. A timer is bound to it.
    generation: u64,
    /// Schedule the summary of `generation` at this absolute deadline.
    flush_at: Option<Instant>,
}

#[derive(Debug, Default)]
struct WindowState {
    /// Counts windows opened; a timer may only close the window it was made for.
    generation: u64,
    window_end: Option<Instant>,
    suppressed: u64,
    flush_scheduled: bool,
}

/// Prints refusals to the operator within a one-detail-per-window budget.
///
/// State is three words regardless of how many identities knock: no per-peer
/// table, nothing a flood can grow.
pub struct RefusalReporter {
    state: Mutex<WindowState>,
    window: Duration,
    sink: Box<dyn Fn(&str) + Send + Sync>,
}

impl fmt::Debug for RefusalReporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RefusalReporter")
            .field("window", &self.window)
            .finish_non_exhaustive()
    }
}

impl RefusalReporter {
    /// The production reporter: operator stderr, one-second windows.
    #[must_use]
    pub fn stderr() -> Arc<Self> {
        Self::with_sink(REFUSAL_WINDOW, |line| eprintln!("{line}"))
    }

    /// A reporter writing to `sink`, for a bounded clock in tests.
    #[must_use]
    pub fn with_sink(window: Duration, sink: impl Fn(&str) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(WindowState::default()),
            window,
            sink: Box::new(sink),
        })
    }

    async fn account(&self, now: Instant) -> Accounting {
        let mut state = self.state.lock().await;
        let open = state.window_end.is_some_and(|end| now < end);
        if open {
            state.suppressed = state.suppressed.saturating_add(1);
            let flush_at = if state.flush_scheduled {
                None
            } else {
                state.flush_scheduled = true;
                state.window_end
            };
            return Accounting {
                detail: false,
                late_summary: None,
                generation: state.generation,
                flush_at,
            };
        }
        let late = std::mem::take(&mut state.suppressed);
        state.generation = state.generation.wrapping_add(1);
        state.window_end = Some(now + self.window);
        state.flush_scheduled = false;
        Accounting {
            detail: true,
            late_summary: (late > 0).then_some(late),
            generation: state.generation,
            flush_at: None,
        }
    }

    /// End window `generation`: report what it suppressed and let the next
    /// refusal print a detail again. A timer for a window that was already
    /// closed (and replaced) does nothing: it must never reset a newer window.
    async fn flush(&self, generation: u64) -> Option<u64> {
        let mut state = self.state.lock().await;
        if state.generation != generation {
            return None;
        }
        let suppressed = std::mem::take(&mut state.suppressed);
        state.window_end = None;
        state.flush_scheduled = false;
        (suppressed > 0).then_some(suppressed)
    }

    fn summary_line(suppressed: u64) -> String {
        format!("{DENIAL_REASON}: {suppressed} more refused in the last second")
    }

    /// Record one refusal: print it, or count it. Must run inside a tokio
    /// runtime, where the end-of-window summary is scheduled.
    pub async fn refused(self: &Arc<Self>, peer: &PeerId, class: ReasonClass) {
        let accounting = self.account(Instant::now()).await;
        if let Some(suppressed) = accounting.late_summary {
            (self.sink)(&Self::summary_line(suppressed));
        }
        if accounting.detail {
            (self.sink)(&format!(
                "{DENIAL_REASON}: {} ({})",
                peer.as_str(),
                class.as_str()
            ));
        }
        if let Some(deadline) = accounting.flush_at {
            let reporter = Arc::clone(self);
            let generation = accounting.generation;
            tokio::spawn(async move {
                tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                if let Some(suppressed) = reporter.flush(generation).await {
                    (reporter.sink)(&Self::summary_line(suppressed));
                }
            });
        }
    }
}

// ─── the access control ─────────────────────────────────────────────────────

/// The relay's `AccessControl` under `--admission-workspace`.
#[derive(Debug)]
pub struct WorkspaceAdmission {
    root: PathBuf,
    reads: Arc<Semaphore>,
    reporter: Arc<RefusalReporter>,
}

impl WorkspaceAdmission {
    /// Admission against the roster under `root`, reporting to `reporter`.
    #[must_use]
    pub fn new(root: PathBuf, reporter: Arc<RefusalReporter>) -> Self {
        Self {
            root,
            reads: Arc::new(Semaphore::new(MAX_CONCURRENT_READS)),
            reporter,
        }
    }

    /// Judge the authenticated endpoint key `key` against a fresh roster read.
    pub async fn admit(&self, key: &[u8; 32]) -> Access {
        let Ok(peer) = PeerId::from_public_key(key) else {
            return Access::Deny {
                reason: Some(DENIAL_REASON.to_owned()),
            };
        };
        let verdict = match Arc::clone(&self.reads).try_acquire_owned() {
            Err(_) => Err(ReasonClass::Busy),
            Ok(permit) => {
                let root = self.root.clone();
                let judged = peer.clone();
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    decide(&root, &judged)
                })
                .await
                .unwrap_or(Err(ReasonClass::Unavailable))
            }
        };
        match verdict {
            Ok(()) => Access::Allow,
            Err(class) => {
                self.reporter.refused(&peer, class).await;
                Access::Deny {
                    reason: Some(DENIAL_REASON.to_owned()),
                }
            }
        }
    }
}

impl AccessControl for WorkspaceAdmission {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let key = *request.endpoint_id().as_bytes();
        self.admit(&key).await
    }
}

// ─── the two-pin transaction ────────────────────────────────────────────────
//
// Story 26.2, ADR-26-2-01 §4. The relay operator's local publisher grants a
// *pair* of endpoints in one replacement of the roster, never two single-key
// writes: between two writes a reader would see half a grant. Everything runs
// through descriptors the reader's own contract validated ([`safe`]), under the
// same `p2p.json.lock` inode manual `peer add` / `peer revoke` take, and the
// input **and** the output are judged by the reader's own parse and size cap
// before anything is renamed into place. No remote caller exists in this slice.

#[cfg(target_os = "linux")]
pub use pair_transaction::{
    PairPin, PairPublication, PairWriteRefusal, PreparedPair, RosterTransaction,
    publish_pair_in_root,
};

#[cfg(target_os = "linux")]
#[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
mod pair_transaction {
    use std::io::Write as _;
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::Path;

    use sha2::{Digest as _, Sha256};

    use super::{ROSTER_MAX_BYTES, safe};
    use crate::adapters::peer_authority::roster_codec::{
        AgentEntry, PinConflict, PinDecision, SourceFacts, apply_pin, decide_pin, emit_p2p_config,
        parse_workspace_p2p_config, plan_write, read_ordered,
    };
    use crate::domain::models::{P2pConfigState, P2pPeerSpec, PeerId, PinnedKey};
    use crate::domain::services::peer_dial::{PeerDialVerdict, peer_dial_verdict};

    /// One alias and the key to pin under it.
    #[derive(Debug, Clone, Copy)]
    pub struct PairPin<'a> {
        /// The operator-facing alias.
        pub alias: &'a str,
        /// The endpoint key.
        pub key: &'a PinnedKey,
    }

    /// Why a pair could not be published. Every variant but `Unsynced` means the
    /// roster the relay reads is exactly what it was before the call.
    #[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
    #[non_exhaustive]
    pub enum PairWriteRefusal {
        /// The roster directory, roster or lock is not there. In the packaged
        /// deployment that is a deployment failure, never an empty invitation.
        #[error("the roster or its directory does not exist")]
        Missing,
        /// A directory on the path, the roster or the lock is a symlink, has an
        /// unsafe owner or write access, or is not a regular file.
        #[error("a directory, the roster or its lock is not safe for the relay to trust")]
        Unsafe,
        /// An extended POSIX ACL (or one that cannot be ruled out).
        #[error("the roster or a directory on its path carries a POSIX ACL")]
        Acl,
        /// A filesystem whose ownership and modes are not known to be enforced.
        #[error("the roster lives on a filesystem with unknown ownership semantics")]
        Fs,
        /// Not readable by this account.
        #[error("the roster could not be read")]
        Unreadable,
        /// This account may not create, own or replace the roster files.
        #[error("this account cannot write the roster")]
        WriteDenied,
        /// The roster is larger than the relay will read.
        #[error("the roster is larger than 256 KiB")]
        TooLarge,
        /// The roster does not parse under the relay reader's rules.
        #[error("the roster does not parse under the relay reader's rules: {0}")]
        InvalidRoster(String),
        /// An alias is empty or whitespace.
        #[error("a peer alias must not be empty or whitespace")]
        InvalidAlias,
        /// A key is not a valid Ed25519 pin.
        #[error("invalid transport key: {0}")]
        InvalidKey(String),
        /// The two pins share an alias or a key.
        #[error("a pair needs two different aliases and two different keys")]
        NotTwoDistinctPins,
        /// One of the keys conflicts with what the roster already says.
        #[error("{0}")]
        Conflict(PinConflict),
        /// The new roster would not fit the relay reader's cap.
        #[error("the new roster would be {len} bytes, over the 256 KiB the relay reads")]
        OutputTooLarge {
            /// Serialized length.
            len: usize,
        },
        /// The new roster failed the reader's own parse or lost an existing pin.
        #[error("the new roster failed the relay reader's contract: {0}")]
        OutputRejected(String),
        /// The roster changed under the lock between preparation and publication.
        #[error("the roster changed since the pair was prepared")]
        BaseChanged,
        /// The new roster was renamed into place but its directory could not be
        /// synced: either roster may be visible after a crash. Never "unchanged".
        #[error("the new roster was renamed but not durably synced: state unknown")]
        Unsynced,
    }

    impl From<safe::Fault> for PairWriteRefusal {
        fn from(fault: safe::Fault) -> Self {
            match fault {
                safe::Fault::Missing => Self::Missing,
                safe::Fault::Unsafe => Self::Unsafe,
                safe::Fault::Unreadable | safe::Fault::Io => Self::Unreadable,
                safe::Fault::Acl => Self::Acl,
                safe::Fault::Fs => Self::Fs,
                safe::Fault::TooLarge => Self::TooLarge,
                safe::Fault::WriteDenied => Self::WriteDenied,
            }
        }
    }

    /// A validated replacement roster, ready to publish under the lock that
    /// produced it. `output` is empty when nothing needs to change.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct PreparedPair {
        /// The exact bytes that would replace the roster.
        pub output: Vec<u8>,
        /// SHA-256 of the roster this was computed from.
        pub base_digest: [u8; 32],
        /// SHA-256 of `output`, or of the base when `unchanged`.
        pub result_digest: [u8; 32],
        /// Both keys were already pinned under these aliases.
        pub unchanged: bool,
    }

    /// What a completed publication reports.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct PairPublication {
        /// SHA-256 of the roster before.
        pub base_digest: [u8; 32],
        /// SHA-256 of the roster now visible.
        pub result_digest: [u8; 32],
        /// Nothing was written: both pins were already present.
        pub unchanged: bool,
    }

    struct RosterFacts {
        mode: u32,
        uid: u32,
        gid: u32,
        /// Which file this is, not what it says: device, inode and both change
        /// times. A file written later (even byte-for-byte equal, even on a reused
        /// inode number) differs in its times.
        identity: [u64; 6],
    }

    /// The roster lock plus one validated snapshot of the roster and the one
    /// parent descriptor every later step goes through.
    pub struct RosterTransaction {
        state_dir: OwnedFd,
        base: Vec<u8>,
        base_digest: [u8; 32],
        facts: RosterFacts,
        directory_modes: Vec<u32>,
        _lock: safe::Lock,
    }

    fn digest(bytes: &[u8]) -> [u8; 32] {
        Sha256::digest(bytes).into()
    }

    fn snapshot(state_dir: &OwnedFd) -> Result<(Vec<u8>, RosterFacts), PairWriteRefusal> {
        let (file, stat) = safe::open_roster(state_dir)?;
        let bytes = safe::read_capped(file)?;
        let facts = RosterFacts {
            mode: u32::from(stat.st_mode) & 0o7777,
            uid: stat.st_uid,
            gid: stat.st_gid,
            identity: [
                stat.st_dev as u64,
                stat.st_ino as u64,
                stat.st_mtime as u64,
                stat.st_mtime_nsec as u64,
                stat.st_ctime as u64,
                stat.st_ctime_nsec as u64,
            ],
        };
        Ok((bytes, facts))
    }

    impl RosterTransaction {
        /// Walk the checked directory chain to `root`, take the roster lock and
        /// read one validated snapshot. The roster must exist: a missing file is
        /// a failed deployment, not an invitation to create one.
        pub fn begin(root: &Path) -> Result<Self, PairWriteRefusal> {
            let mut directory_modes = Vec::new();
            let root_fd = safe::open_root_recording(root, &mut directory_modes)?;
            let state_dir = safe::open_state_dir_recording(&root_fd, &mut directory_modes)?;
            let lock = safe::lock_roster(&state_dir)?;
            let (base, facts) = snapshot(&state_dir)?;
            Ok(Self {
                base_digest: digest(&base),
                state_dir,
                base,
                facts,
                directory_modes,
                _lock: lock,
            })
        }

        /// The permission bits of every directory this transaction opened on the
        /// way to the roster (`/` first, `.rustain` last).
        #[must_use]
        pub fn directory_modes(&self) -> &[u32] {
            &self.directory_modes
        }

        /// Sync the verified roster directory. Publication is acknowledged only
        /// once this succeeded, including when the visible roster is already the
        /// wanted one (a retry after an unsynced rename must not skip it).
        pub fn sync_directory(&self) -> Result<(), PairWriteRefusal> {
            if safe::sync_dir(&self.state_dir) {
                Ok(())
            } else {
                Err(PairWriteRefusal::Unsynced)
            }
        }

        /// Owner uid and permission bits of the roster this snapshot read, so a
        /// packaged deployment can insist on root-owned `0644`.
        #[must_use]
        pub fn roster_owner_and_mode(&self) -> (u32, u32) {
            (self.facts.uid, self.facts.mode)
        }

        /// The identity of the roster file this snapshot read. Equal bytes are not
        /// the same roster: a decision that recorded this can tell the file it was
        /// prepared against from one written since that happens to read the same.
        #[must_use]
        pub fn base_identity(&self) -> [u64; 6] {
            self.facts.identity
        }

        /// SHA-256 of the snapshot every later step is computed against.
        #[must_use]
        pub fn base_digest(&self) -> [u8; 32] {
            self.base_digest
        }

        /// Validate both pins against this snapshot and build the whole new
        /// roster. Writes nothing.
        pub fn prepare(
            &self,
            first: PairPin<'_>,
            second: PairPin<'_>,
        ) -> Result<PreparedPair, PairWriteRefusal> {
            if [first.alias, second.alias]
                .iter()
                .any(|alias| alias.trim().is_empty())
            {
                return Err(PairWriteRefusal::InvalidAlias);
            }
            let id_of = |pin: &PairPin<'_>| {
                pin.key
                    .peer_id()
                    .map_err(|error| PairWriteRefusal::InvalidKey(error.to_string()))
            };
            let (first_id, second_id) = (id_of(&first)?, id_of(&second)?);
            if first.alias == second.alias || first_id == second_id {
                return Err(PairWriteRefusal::NotTwoDistinctPins);
            }
            let origin = Path::new("p2p.json");
            let text = std::str::from_utf8(&self.base)
                .map_err(|_| PairWriteRefusal::InvalidRoster("not UTF-8".to_owned()))?;
            let current = match parse_workspace_p2p_config(text, origin) {
                P2pConfigState::Present(peers) => peers,
                P2pConfigState::Malformed { reason } => {
                    return Err(PairWriteRefusal::InvalidRoster(reason));
                }
                P2pConfigState::Absent => {
                    return Err(PairWriteRefusal::InvalidRoster("absent".to_owned()));
                }
            };
            let first_decision =
                decide_pin(first.alias, &first_id, &current).map_err(PairWriteRefusal::Conflict)?;
            let second_decision = decide_pin(second.alias, &second_id, &current)
                .map_err(PairWriteRefusal::Conflict)?;
            if first_decision == PinDecision::AlreadyPinned
                && second_decision == PinDecision::AlreadyPinned
            {
                return Ok(PreparedPair {
                    output: Vec::new(),
                    base_digest: self.base_digest,
                    result_digest: self.base_digest,
                    unchanged: true,
                });
            }
            let (root_keys, mut agents) =
                read_ordered(Some(text), origin).map_err(PairWriteRefusal::InvalidRoster)?;
            apply_decided(&mut agents, first, first_decision);
            apply_decided(&mut agents, second, second_decision);
            let output =
                emit_p2p_config(&root_keys, &agents).map_err(PairWriteRefusal::OutputRejected)?;
            judge_output(
                &output,
                &current,
                [(first.alias, &first_id), (second.alias, &second_id)],
            )?;
            Ok(PreparedPair {
                base_digest: self.base_digest,
                result_digest: digest(output.as_bytes()),
                output: output.into_bytes(),
                unchanged: false,
            })
        }

        /// Replace the roster with `prepared.output`: a protected temporary
        /// through the same parent descriptor, fully written and synced with its
        /// final metadata, checked against the reader's contract, then one
        /// descriptor-relative rename and a directory sync. Any failure before the
        /// rename leaves the old roster and no temporary file.
        pub fn publish(&self, prepared: &PreparedPair) -> Result<(), PairWriteRefusal> {
            if prepared.base_digest != self.base_digest {
                return Err(PairWriteRefusal::BaseChanged);
            }
            if prepared.unchanged {
                return self.sync_directory();
            }
            // A writer that ignored the lock would show up here.
            let (now, _) = snapshot(&self.state_dir)?;
            if digest(&now) != self.base_digest {
                return Err(PairWriteRefusal::BaseChanged);
            }
            let mut temp = safe::create_temp(&self.state_dir)?;
            let temp_meta = temp
                .file
                .metadata()
                .map_err(|_| PairWriteRefusal::Unreadable)?;
            let plan = plan_write(
                Some(SourceFacts {
                    mode: self.facts.mode,
                    gid: self.facts.gid,
                    acl: false,
                }),
                temp_meta.gid(),
            )
            .map_err(|_| PairWriteRefusal::Acl)?;
            let owner = (temp_meta.uid() != self.facts.uid).then_some(self.facts.uid);
            if owner.is_some() || plan.chown.is_some() {
                // Keep the roster's owner and group, or refuse: a roster the
                // reader's service account cannot read is a silent lockout.
                std::os::unix::fs::fchown(&temp.file, owner, plan.chown)
                    .map_err(|_| PairWriteRefusal::WriteDenied)?;
            }
            temp.file
                .write_all(&prepared.output)
                .and_then(|()| temp.file.sync_all())
                .map_err(|_| PairWriteRefusal::WriteDenied)?;
            {
                use std::os::unix::fs::PermissionsExt as _;
                temp.file
                    .set_permissions(std::fs::Permissions::from_mode(plan.mode))
                    .and_then(|()| temp.file.sync_all())
                    .map_err(|_| PairWriteRefusal::WriteDenied)?;
            }
            let stat = safe::verify_roster(&temp.file)?;
            if stat.st_uid != self.facts.uid || u32::from(stat.st_mode) & 0o7777 != plan.mode {
                return Err(PairWriteRefusal::Unsafe);
            }
            temp.replace_roster().map_err(|outcome| match outcome {
                safe::Replace::NotReplaced(fault) => fault.into(),
                safe::Replace::Unsynced => PairWriteRefusal::Unsynced,
            })
        }
    }

    fn apply_decided(agents: &mut Vec<AgentEntry>, pin: PairPin<'_>, decision: PinDecision) {
        if decision == PinDecision::Pin {
            apply_pin(agents, pin.alias, pin.key);
        }
    }

    /// The new roster must satisfy the relay reader exactly: within its cap,
    /// parsed by its parser, every earlier alias and pin intact, and both new
    /// identities (and every old one) admitted by the verdict the relay applies.
    fn judge_output(
        output: &str,
        before: &[P2pPeerSpec],
        added: [(&str, &PeerId); 2],
    ) -> Result<(), PairWriteRefusal> {
        if output.len() > ROSTER_MAX_BYTES {
            return Err(PairWriteRefusal::OutputTooLarge { len: output.len() });
        }
        let state = parse_workspace_p2p_config(output, Path::new("p2p.json"));
        let P2pConfigState::Present(after) = &state else {
            return Err(PairWriteRefusal::OutputRejected(
                "it does not parse".to_owned(),
            ));
        };
        let new_aliases = added
            .iter()
            .filter(|(alias, _)| !before.iter().any(|peer| peer.id == *alias))
            .count();
        if after.len() != before.len() + new_aliases {
            return Err(PairWriteRefusal::OutputRejected(
                "the number of aliases is wrong".to_owned(),
            ));
        }
        for peer in before {
            let kept = after
                .iter()
                .find(|candidate| candidate.id == peer.id)
                .is_some_and(|candidate| candidate.pinned_identity() == peer.pinned_identity());
            let admitted = peer
                .pinned_identity()
                .is_none_or(|id| peer_dial_verdict(&id, &state) == PeerDialVerdict::Admit);
            if !kept || !admitted {
                return Err(PairWriteRefusal::OutputRejected(
                    "an existing pin was lost".to_owned(),
                ));
            }
        }
        for (_, id) in added {
            if peer_dial_verdict(id, &state) != PeerDialVerdict::Admit {
                return Err(PairWriteRefusal::OutputRejected(
                    "a new key is not admitted".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// Grant both pins in one transaction: lock, validate, replace.
    pub fn publish_pair_in_root(
        root: &Path,
        first: PairPin<'_>,
        second: PairPin<'_>,
    ) -> Result<PairPublication, PairWriteRefusal> {
        let transaction = RosterTransaction::begin(root)?;
        let prepared = transaction.prepare(first, second)?;
        transaction.publish(&prepared)?;
        Ok(PairPublication {
            base_digest: prepared.base_digest,
            result_digest: prepared.result_digest,
            unchanged: prepared.unchanged,
        })
    }

    // Witnesses for the safe write (slice 1). `locked_pair_publication_matches_reader`
    // is the story's named witness for AC3; the executed security mutants stay with
    // slice 5, and the ones this slice would hand it are named per test.
    #[cfg(test)]
    mod tests {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
        use std::path::PathBuf;
        use std::sync::mpsc;
        use std::time::Duration;

        use base64::Engine as _;

        use super::*;
        use crate::adapters::peer_authority::raw::p2p_config::{
            P2pConfigWriteLock, pin_peer_in_workspace_config, remove_peer_from_workspace_config,
        };
        use crate::adapters::relay_admission::{ReasonClass, decide};

        fn key(seed: u8) -> PinnedKey {
            let signing = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
            let x = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(signing.verifying_key().to_bytes());
            PinnedKey::parse("EdDSA", x, None).expect("pin")
        }

        fn peer(seed: u8) -> PeerId {
            key(seed).peer_id().expect("peer id")
        }

        fn pin<'a>(alias: &'a str, key: &'a PinnedKey) -> PairPin<'a> {
            PairPin { alias, key }
        }

        struct Fixture {
            _dir: tempfile::TempDir,
            root: PathBuf,
        }

        impl Fixture {
            fn with(roster: &[u8]) -> Self {
                let dir = tempfile::tempdir().expect("root");
                let root = std::fs::canonicalize(dir.path()).expect("canonical");
                let state = root.join(".rustain");
                std::fs::create_dir(&state).expect("state dir");
                std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod dir");
                let fixture = Self { _dir: dir, root };
                std::fs::write(fixture.roster(), roster).expect("roster");
                std::fs::set_permissions(fixture.roster(), std::fs::Permissions::from_mode(0o644))
                    .expect("chmod roster");
                fixture
            }

            fn roster(&self) -> PathBuf {
                self.root.join(".rustain/p2p.json")
            }

            fn bytes(&self) -> Vec<u8> {
                std::fs::read(self.roster()).expect("read roster")
            }

            fn temporaries(&self) -> Vec<String> {
                std::fs::read_dir(self.root.join(".rustain"))
                    .expect("state dir")
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .filter(|name| name.ends_with(".tmp"))
                    .collect()
            }
        }

        const EMPTY: &[u8] = br#"{"agents":{}}"#;

        fn with_unrelated_key() -> Fixture {
            let unrelated = key(1);
            let roster = format!(
                "{{\n  \"listen\": true,\n  \"agents\": {{\n    \"keep\": {{\n      \"pinned_key\": {{\n        \"alg\": \"EdDSA\",\n        \"x\": \"{}\"\n      }}\n    }}\n  }}\n}}\n",
                unrelated.x
            );
            Fixture::with(roster.as_bytes())
        }

        /// Refused, with the old roster byte for byte, no temporary file left, and
        /// nobody newly admitted.
        fn assert_untouched(fixture: &Fixture, before: &[u8], error: &PairWriteRefusal) {
            assert_eq!(fixture.bytes(), before, "{error}");
            assert!(fixture.temporaries().is_empty(), "{error}");
        }

        /// AC3: what the transaction writes is what the relay's reader admits.
        /// Protects RR-262-3 (M-none: slice 5 carries no mutant for the writer; the
        /// reader-agreement oracle here is the executed twin of ADR §4).
        #[test]
        fn locked_pair_publication_matches_reader() {
            let fixture = with_unrelated_key();
            let (hq, srv) = (key(2), key(3));
            let published =
                publish_pair_in_root(&fixture.root, pin("hq", &hq), pin("srv", &srv)).unwrap();
            assert!(!published.unchanged);
            for seed in [1, 2, 3] {
                assert_eq!(decide(&fixture.root, &peer(seed)), Ok(()), "seed {seed}");
            }
            assert_eq!(
                decide(&fixture.root, &peer(4)),
                Err(ReasonClass::NotPinned),
                "a third key is still refused"
            );
            let text = String::from_utf8(fixture.bytes()).unwrap();
            assert!(text.contains(r#""listen": true"#), "{text}");
            assert!(
                text.contains(r#""pinned_key""#),
                "operator spelling kept: {text}"
            );
            let metadata = std::fs::metadata(fixture.roster()).unwrap();
            assert_eq!(
                metadata.permissions().mode() & 0o777,
                0o644,
                "read bits kept"
            );
            assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
            let transaction = RosterTransaction::begin(&fixture.root).unwrap();
            assert_eq!(
                transaction.roster_owner_and_mode(),
                (metadata.uid(), 0o644),
                "the packaged deployment can read what it must insist on"
            );
            drop(transaction);
            assert!(fixture.temporaries().is_empty());
            // The published digest describes exactly the visible bytes.
            assert_eq!(published.result_digest, digest(&fixture.bytes()));
        }

        #[test]
        fn publishing_the_same_pair_again_writes_nothing() {
            let fixture = Fixture::with(EMPTY);
            let (hq, srv) = (key(2), key(3));
            publish_pair_in_root(&fixture.root, pin("hq", &hq), pin("srv", &srv)).unwrap();
            let inode = std::fs::metadata(fixture.roster()).unwrap().ino();
            let again =
                publish_pair_in_root(&fixture.root, pin("hq", &hq), pin("srv", &srv)).unwrap();
            assert!(again.unchanged);
            assert_eq!(again.base_digest, again.result_digest);
            assert_eq!(std::fs::metadata(fixture.roster()).unwrap().ino(), inode);
        }

        fn padded(entries: usize) -> String {
            let mut text = String::from("{\n  \"agents\": {\n");
            for index in 0..entries {
                let comma = if index + 1 < entries { "," } else { "" };
                text.push_str(&format!("    \"pad{index:06}\": {{}}{comma}\n"));
            }
            text.push_str("  }\n}\n");
            text
        }

        /// The 256 KiB cap is the reader's, so the writer must refuse the exact
        /// expansion the reader would refuse and publish the exact one it reads.
        #[test]
        fn the_output_is_held_to_the_readers_cap_at_the_exact_boundary() {
            let (hq, srv) = (key(2), key(3));
            // How much does a pair add to a canonical padded roster?
            let probe = Fixture::with(padded(1).as_bytes());
            let transaction = RosterTransaction::begin(&probe.root).unwrap();
            let delta = transaction
                .prepare(pin("hq", &hq), pin("srv", &srv))
                .unwrap()
                .output
                .len()
                - padded(1).len();
            drop(transaction);
            let entry_len = padded(2).len() - padded(1).len();
            let fits = 1 + (ROSTER_MAX_BYTES - delta - padded(1).len()) / entry_len;

            let fixture = Fixture::with(padded(fits).as_bytes());
            let published =
                publish_pair_in_root(&fixture.root, pin("hq", &hq), pin("srv", &srv)).unwrap();
            assert!(!published.unchanged);
            assert!(fixture.bytes().len() <= ROSTER_MAX_BYTES);
            assert_eq!(
                decide(&fixture.root, &peer(2)),
                Ok(()),
                "the relay reads the largest roster the writer may publish"
            );
            assert_eq!(decide(&fixture.root, &peer(3)), Ok(()));

            // One more entry: the input still fits, the output does not.
            let over = padded(fits + 1);
            assert!(over.len() < ROSTER_MAX_BYTES);
            let fixture = Fixture::with(over.as_bytes());
            let error =
                publish_pair_in_root(&fixture.root, pin("hq", &hq), pin("srv", &srv)).unwrap_err();
            assert!(
                matches!(error, PairWriteRefusal::OutputTooLarge { len } if len > ROSTER_MAX_BYTES),
                "{error}"
            );
            assert_untouched(&fixture, over.as_bytes(), &error);
            assert!(
                decide(&fixture.root, &peer(2)).is_err(),
                "nothing was granted"
            );
        }

        #[test]
        fn an_oversized_roster_is_refused_unchanged() {
            let body = format!("{}{}", padded(1), " ".repeat(ROSTER_MAX_BYTES));
            let fixture = Fixture::with(body.as_bytes());
            let (hq, srv) = (key(2), key(3));
            let error =
                publish_pair_in_root(&fixture.root, pin("hq", &hq), pin("srv", &srv)).unwrap_err();
            assert_eq!(error, PairWriteRefusal::TooLarge);
            assert_untouched(&fixture, body.as_bytes(), &error);
        }

        /// A conflict on the *second* key must not leave the first one granted.
        /// Protects RR-262-3 (half-grant).
        #[test]
        fn a_conflict_on_either_key_grants_neither() {
            let rosters = [
                // `srv` already pins another key.
                (
                    pin_roster(&[("srv", 9)]),
                    "second key's alias pins another identity",
                ),
                // The second key is already pinned under another alias.
                (
                    pin_roster(&[("other", 3)]),
                    "second key pinned under another alias",
                ),
                // The first key conflicts the same way.
                (pin_roster(&[("hq", 9)]), "first key's alias pins another"),
                (pin_roster(&[("other", 2)]), "first key under another alias"),
                // The pair crosses: `hq` holds the key meant for `srv`.
                (pin_roster(&[("hq", 3)]), "aliases crossed"),
            ];
            let (hq, srv) = (key(2), key(3));
            for (roster, what) in rosters {
                let fixture = Fixture::with(roster.as_bytes());
                let error = publish_pair_in_root(&fixture.root, pin("hq", &hq), pin("srv", &srv))
                    .unwrap_err();
                assert!(
                    matches!(error, PairWriteRefusal::Conflict(_)),
                    "{what}: {error}"
                );
                assert_untouched(&fixture, roster.as_bytes(), &error);
            }
        }

        fn pin_roster(entries: &[(&str, u8)]) -> String {
            let agents = entries
                .iter()
                .map(|(alias, seed)| {
                    format!(
                        r#""{alias}":{{"pinnedKey":{{"alg":"EdDSA","x":"{}"}}}}"#,
                        key(*seed).x
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!(r#"{{"agents":{{{agents}}}}}"#)
        }

        #[test]
        fn two_identical_or_empty_pins_are_not_a_pair() {
            let fixture = Fixture::with(EMPTY);
            let (hq, other) = (key(2), key(3));
            for (first, second, expected) in [
                (
                    pin("hq", &hq),
                    pin("hq", &other),
                    PairWriteRefusal::NotTwoDistinctPins,
                ),
                (
                    pin("hq", &hq),
                    pin("srv", &hq),
                    PairWriteRefusal::NotTwoDistinctPins,
                ),
                (
                    pin(" ", &hq),
                    pin("srv", &other),
                    PairWriteRefusal::InvalidAlias,
                ),
            ] {
                let error = publish_pair_in_root(&fixture.root, first, second).unwrap_err();
                assert_eq!(error, expected);
                assert_untouched(&fixture, EMPTY, &error);
            }
        }

        /// Broken starting rosters fail closed: the reader's parse is the judge.
        #[test]
        fn a_roster_the_reader_would_refuse_is_never_rewritten() {
            let valid = pin_roster(&[("keep", 1)]);
            let cases: Vec<(String, &str)> = vec![
                ("{".to_owned(), "malformed json"),
                (r#"{"agents":{"x":[]}}"#.to_owned(), "array entry"),
                (
                    r#"{"agents":{"x":{"pinnedKey":[]}}}"#.to_owned(),
                    "array pin",
                ),
                (r#"{"agents":{},"mystery":1}"#.to_owned(), "unknown field"),
                (
                    valid.replacen(r#""keep""#, r#""bad":{"nonsense":1},"keep""#, 1),
                    "valid pin beside a malformed entry",
                ),
                (
                    r#"{"agents":{"a":{},"a":{}}}"#.to_owned(),
                    "duplicate alias",
                ),
            ];
            let (hq, srv) = (key(2), key(3));
            for (roster, what) in cases {
                let fixture = Fixture::with(roster.as_bytes());
                let error = publish_pair_in_root(&fixture.root, pin("hq", &hq), pin("srv", &srv))
                    .unwrap_err();
                assert!(
                    matches!(error, PairWriteRefusal::InvalidRoster(_)),
                    "{what}: {error}"
                );
                assert_untouched(&fixture, roster.as_bytes(), &error);
            }
            // Not UTF-8.
            let fixture = Fixture::with(&[0xff, 0xfe, b'{']);
            let error =
                publish_pair_in_root(&fixture.root, pin("hq", &hq), pin("srv", &srv)).unwrap_err();
            assert!(
                matches!(error, PairWriteRefusal::InvalidRoster(_)),
                "{error}"
            );
            assert_untouched(&fixture, &[0xff, 0xfe, b'{'], &error);
        }

        #[test]
        fn unsafe_files_and_directories_are_refused_without_writing() {
            let (hq, srv) = (key(2), key(3));
            let try_publish = |fixture: &Fixture| {
                publish_pair_in_root(&fixture.root, pin("hq", &hq), pin("srv", &srv)).unwrap_err()
            };

            // Writable by group: the reader refuses it, so the writer must not bless it.
            let fixture = Fixture::with(EMPTY);
            std::fs::set_permissions(fixture.roster(), std::fs::Permissions::from_mode(0o664))
                .unwrap();
            let error = try_publish(&fixture);
            assert_eq!(error, PairWriteRefusal::Unsafe);
            assert_untouched(&fixture, EMPTY, &error);

            // A symlink where the roster belongs.
            let fixture = Fixture::with(EMPTY);
            let decoy = fixture.root.join("decoy.json");
            std::fs::write(&decoy, EMPTY).unwrap();
            std::fs::remove_file(fixture.roster()).unwrap();
            symlink(&decoy, fixture.roster()).unwrap();
            let error = try_publish(&fixture);
            assert_eq!(error, PairWriteRefusal::Unsafe);
            assert_eq!(std::fs::read(&decoy).unwrap(), EMPTY);
            assert!(fixture.temporaries().is_empty());

            // A symlink where the state directory belongs.
            let fixture = Fixture::with(EMPTY);
            let moved = fixture.root.join("moved");
            std::fs::rename(fixture.root.join(".rustain"), &moved).unwrap();
            symlink(&moved, fixture.root.join(".rustain")).unwrap();
            assert_eq!(try_publish(&fixture), PairWriteRefusal::Unsafe);
            assert_eq!(std::fs::read(moved.join("p2p.json")).unwrap(), EMPTY);

            // A state directory others may write.
            let fixture = Fixture::with(EMPTY);
            std::fs::set_permissions(
                fixture.root.join(".rustain"),
                std::fs::Permissions::from_mode(0o777),
            )
            .unwrap();
            let error = try_publish(&fixture);
            assert_eq!(error, PairWriteRefusal::Unsafe);
            assert_eq!(fixture.bytes(), EMPTY);

            // A missing roster is a failed deployment, never an invitation to
            // create one.
            let fixture = Fixture::with(EMPTY);
            std::fs::remove_file(fixture.roster()).unwrap();
            assert_eq!(try_publish(&fixture), PairWriteRefusal::Missing);
            assert!(!fixture.roster().exists(), "the roster was not created");

            // A FIFO planted at the roster's name does not park the writer.
            let fixture = Fixture::with(EMPTY);
            std::fs::remove_file(fixture.roster()).unwrap();
            let name = std::ffi::CString::new(fixture.roster().to_str().unwrap()).unwrap();
            // SAFETY: NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
            assert_eq!(try_publish(&fixture), PairWriteRefusal::Unsafe);
        }

        #[test]
        fn a_roster_with_a_posix_acl_is_refused_unchanged() {
            let fixture = Fixture::with(EMPTY);
            let entry = |tag: u16, perm: u16, id: u32| {
                let mut bytes = Vec::new();
                bytes.extend(tag.to_le_bytes());
                bytes.extend(perm.to_le_bytes());
                bytes.extend(id.to_le_bytes());
                bytes
            };
            let mut acl = 2u32.to_le_bytes().to_vec();
            for (tag, perm, id) in [
                (0x01, 6, u32::MAX),
                (0x02, 4, 12_345),
                (0x04, 4, u32::MAX),
                (0x10, 4, u32::MAX),
                (0x20, 4, u32::MAX),
            ] {
                acl.extend(entry(tag, perm, id));
            }
            let path = std::ffi::CString::new(fixture.roster().to_str().unwrap()).unwrap();
            // SAFETY: NUL-terminated strings and a live buffer.
            let set = unsafe {
                libc::setxattr(
                    path.as_ptr(),
                    c"system.posix_acl_access".as_ptr(),
                    acl.as_ptr().cast(),
                    acl.len(),
                    0,
                )
            };
            assert_eq!(
                set,
                0,
                "this filesystem refuses POSIX ACL attributes: {}",
                std::io::Error::last_os_error()
            );
            let (hq, srv) = (key(2), key(3));
            let error =
                publish_pair_in_root(&fixture.root, pin("hq", &hq), pin("srv", &srv)).unwrap_err();
            assert_eq!(error, PairWriteRefusal::Acl);
            assert_untouched(&fixture, EMPTY, &error);
        }

        /// A serializer slip cannot publish: the reader's own judgement of the
        /// output is the gate, whatever produced it. Protects RR-262-3.
        #[test]
        fn an_output_that_loses_a_pin_or_misses_a_key_is_rejected() {
            let before = match parse_workspace_p2p_config(
                &pin_roster(&[("keep", 1)]),
                Path::new("p2p.json"),
            ) {
                P2pConfigState::Present(peers) => peers,
                other => panic!("{other:?}"),
            };
            let (hq, srv) = (peer(2), peer(3));
            let both = pin_roster(&[("keep", 1), ("hq", 2), ("srv", 3)]);
            assert_eq!(
                judge_output(&both, &before, [("hq", &hq), ("srv", &srv)]),
                Ok(())
            );
            let lost_existing = pin_roster(&[("hq", 2), ("srv", 3)]);
            let half = pin_roster(&[("keep", 1), ("hq", 2)]);
            let unrelated_changed = pin_roster(&[("keep", 7), ("hq", 2), ("srv", 3)]);
            for (output, what) in [
                (lost_existing, "dropped an existing pin"),
                (half, "granted only one key"),
                (unrelated_changed, "rewrote an unrelated pin"),
                ("{".to_owned(), "does not parse"),
            ] {
                assert!(
                    matches!(
                        judge_output(&output, &before, [("hq", &hq), ("srv", &srv)]),
                        Err(PairWriteRefusal::OutputRejected(_))
                    ),
                    "{what}"
                );
            }
        }

        /// The temporary and the rename go through the descriptor that was
        /// validated, not through the path again. Protects RR-262-3 and the
        /// "redirected ancestor" clause of AC2.
        #[test]
        fn the_parent_is_the_validated_descriptor_through_replacement() {
            let fixture = Fixture::with(EMPTY);
            let transaction = RosterTransaction::begin(&fixture.root).unwrap();
            let (hq, srv) = (key(2), key(3));
            let prepared = transaction
                .prepare(pin("hq", &hq), pin("srv", &srv))
                .unwrap();
            // Swap the directory under the name for a decoy after validation.
            let validated = fixture.root.join("validated");
            std::fs::rename(fixture.root.join(".rustain"), &validated).unwrap();
            let decoy = fixture.root.join(".rustain");
            std::fs::create_dir(&decoy).unwrap();
            std::fs::set_permissions(&decoy, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(decoy.join("p2p.json"), EMPTY).unwrap();
            transaction.publish(&prepared).unwrap();
            assert_eq!(std::fs::read(decoy.join("p2p.json")).unwrap(), EMPTY);
            assert_eq!(
                std::fs::read(validated.join("p2p.json")).unwrap(),
                prepared.output
            );
        }

        #[test]
        fn a_roster_changed_behind_the_lock_is_never_overwritten() {
            let fixture = Fixture::with(EMPTY);
            let transaction = RosterTransaction::begin(&fixture.root).unwrap();
            let (hq, srv) = (key(2), key(3));
            let prepared = transaction
                .prepare(pin("hq", &hq), pin("srv", &srv))
                .unwrap();
            let rogue = pin_roster(&[("rogue", 9)]);
            std::fs::write(fixture.roster(), &rogue).unwrap();
            assert_eq!(
                transaction.publish(&prepared),
                Err(PairWriteRefusal::BaseChanged)
            );
            assert_eq!(fixture.bytes(), rogue.as_bytes());
            assert!(fixture.temporaries().is_empty());
        }

        /// Manual `peer add` / `peer revoke` and a pair publication take one lock:
        /// each waits for the other and neither loses the other's change.
        /// Protects RR-262-3 and the "lost manual mutation" clause of Rule 3.
        #[test]
        fn manual_mutations_and_pair_publication_serialize_on_one_lock() {
            // 1. A pair transaction holds the lock; a manual add must wait for it.
            let fixture = Fixture::with(EMPTY);
            let path = fixture.roster();
            let transaction = RosterTransaction::begin(&fixture.root).unwrap();
            let (started_tx, started_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let manual = std::thread::spawn({
                let path = path.clone();
                move || {
                    started_tx.send(()).unwrap();
                    pin_peer_in_workspace_config(&path, "manual", &key(5)).unwrap();
                    done_tx.send(()).unwrap();
                }
            });
            started_rx.recv().unwrap();
            assert!(
                done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
                "manual add ran inside the pair transaction"
            );
            let (hq, srv) = (key(2), key(3));
            let prepared = transaction
                .prepare(pin("hq", &hq), pin("srv", &srv))
                .unwrap();
            transaction.publish(&prepared).unwrap();
            drop(transaction);
            done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            manual.join().unwrap();
            for seed in [2, 3, 5] {
                assert_eq!(decide(&fixture.root, &peer(seed)), Ok(()), "seed {seed}");
            }

            // 2. A manual writer holds the lock and changes the roster; the pair
            // transaction must wait, then read that change (serialization order)
            // before writing, so neither is lost.
            let guard = P2pConfigWriteLock::acquire(&path).unwrap();
            let (started_tx, started_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let root = fixture.root.clone();
            let pair = std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                let (hq, srv) = (key(6), key(7));
                let result = publish_pair_in_root(&root, pin("hq2", &hq), pin("srv2", &srv));
                done_tx.send(()).unwrap();
                result
            });
            started_rx.recv().unwrap();
            assert!(
                done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
                "the pair transaction ran while a manual writer held the lock"
            );
            // The manual mutation, made inside the lock the way `peer add` makes it.
            std::fs::write(&path, pin_roster(&[("manual", 5), ("extra", 8)])).unwrap();
            drop(guard);
            pair.join().unwrap().unwrap();
            for seed in [5, 8, 6, 7] {
                assert_eq!(decide(&fixture.root, &peer(seed)), Ok(()), "seed {seed}");
            }
            // And a real revoke afterwards still works on the published roster.
            remove_peer_from_workspace_config(&path, "extra").unwrap();
            assert!(decide(&fixture.root, &peer(8)).is_err());
            for seed in [5, 6, 7] {
                assert_eq!(decide(&fixture.root, &peer(seed)), Ok(()), "seed {seed}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::P2pConfigState;
    use tokio::sync::mpsc;

    fn peer(seed: u8) -> PeerId {
        PeerId::from_public_key(&[seed; 32]).expect("peer id")
    }

    fn roster_for(seeds: &[u8]) -> String {
        use base64::Engine as _;
        let agents = seeds
            .iter()
            .map(|seed| {
                let signing = ed25519_dalek::SigningKey::from_bytes(&[*seed; 32]);
                let x = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(signing.verifying_key().to_bytes());
                format!(r#""peer{seed}":{{"pinnedKey":{{"alg":"EdDSA","x":"{x}"}}}}"#)
            })
            .collect::<Vec<_>>()
            .join(",");
        format!(r#"{{"agents":{{{agents}}}}}"#)
    }

    fn peer_of_signing_seed(seed: u8) -> PeerId {
        let signing = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        PeerId::from_public_key(&signing.verifying_key().to_bytes()).expect("peer id")
    }

    #[test]
    fn a_pinned_identity_is_admitted_and_everything_else_is_classified() {
        let roster = roster_for(&[1, 2]);
        assert_eq!(judge(&peer_of_signing_seed(1), &roster), Ok(()));
        assert_eq!(judge(&peer_of_signing_seed(2), &roster), Ok(()));
        assert_eq!(
            judge(&peer_of_signing_seed(3), &roster),
            Err(ReasonClass::NotPinned)
        );
        assert_eq!(
            judge(&peer_of_signing_seed(1), r#"{"agents":{}}"#),
            Err(ReasonClass::Empty)
        );
        assert_eq!(
            judge(&peer_of_signing_seed(1), "{"),
            Err(ReasonClass::Invalid)
        );
        // An alias with no pin grants nothing.
        assert_eq!(
            judge(&peer_of_signing_seed(1), r#"{"agents":{"x":{}}}"#),
            Err(ReasonClass::NotPinned)
        );
    }

    #[test]
    fn a_roster_with_one_valid_pin_and_one_malformed_entry_admits_nobody() {
        let valid = roster_for(&[1]);
        let broken = valid.replacen(r#""peer1""#, r#""bad":{"nonsense":1},"peer1""#, 1);
        assert!(matches!(
            parse_workspace_p2p_config(&broken, Path::new("p2p.json")),
            P2pConfigState::Malformed { .. }
        ));
        assert_eq!(
            judge(&peer_of_signing_seed(1), &broken),
            Err(ReasonClass::Invalid)
        );
    }

    /// SEC-03: serde would accept an array where an object belongs and decode it
    /// as a peer with no pin, leaving a valid sibling admitted. Mutant M7 accepts
    /// arrays again.
    #[test]
    fn a_valid_pin_beside_a_non_object_boundary_admits_nobody() {
        let valid = roster_for(&[1]);
        let hq = r#""peer1""#;
        for (what, broken) in [
            (
                "array-shaped sibling entry",
                valid.replacen(hq, r#""x":[],"peer1""#, 1),
            ),
            (
                "array-shaped sibling with positional junk",
                valid.replacen(hq, r#""x":[{"alg":"EdDSA"}],"peer1""#, 1),
            ),
            (
                "array-shaped pinned key",
                valid.replacen(hq, r#""x":{"pinnedKey":[]},"peer1""#, 1),
            ),
            (
                "string-shaped sibling entry",
                valid.replacen(hq, r#""x":"nope","peer1""#, 1),
            ),
            ("array root", format!("[true,{valid}]")),
            ("agents as an array", r#"{"agents":[]}"#.to_owned()),
        ] {
            assert_eq!(
                judge(&peer_of_signing_seed(1), &broken),
                Err(ReasonClass::Invalid),
                "{what} must close admission"
            );
        }
        // Control: the same document without the broken sibling admits.
        assert_eq!(judge(&peer_of_signing_seed(1), &valid), Ok(()));
        // CE-261-07: an unpinned alias (`pinnedKey: null`, or no key at all) is
        // not broken: it loads as before, admits nobody itself, and does not
        // take a valid sibling's admission away.
        let unpinned = valid.replacen(hq, r#""idle":{"pinnedKey":null},"bare":{},"peer1""#, 1);
        assert_eq!(judge(&peer_of_signing_seed(1), &unpinned), Ok(()));
        assert_eq!(
            judge(&peer_of_signing_seed(2), &unpinned),
            Err(ReasonClass::NotPinned)
        );
    }

    /// A reporter whose lines arrive on a channel, so a test reads exactly what
    /// the operator would.
    fn capturing(window: Duration) -> (Arc<RefusalReporter>, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let reporter = RefusalReporter::with_sink(window, move |line| {
            let _ = tx.send(line.to_owned());
        });
        (reporter, rx)
    }

    fn drain(rx: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
        let mut lines = Vec::new();
        while let Ok(line) = rx.try_recv() {
            lines.push(line);
        }
        lines
    }

    #[tokio::test]
    async fn the_first_refusal_prints_then_one_detail_and_one_summary_per_window() {
        let reporter = RefusalReporter::with_sink(Duration::from_secs(1), |_| {});
        let t0 = Instant::now();
        let first = reporter.account(t0).await;
        assert!(
            first.detail,
            "a quiet relay shows its first refusal at once"
        );
        assert_eq!(first.flush_at, None);

        // Nine more inside the window: counted, one timer asked for.
        let mut timers = 0;
        for offset_ms in 1..=9u64 {
            let next = reporter
                .account(t0 + Duration::from_millis(offset_ms * 50))
                .await;
            assert!(!next.detail, "no second detail in one window");
            assert_eq!(next.late_summary, None);
            if next.flush_at.is_some() {
                timers += 1;
            }
        }
        assert_eq!(timers, 1, "exactly one summary is scheduled per window");
        assert_eq!(
            reporter.flush(first.generation).await,
            Some(9),
            "every suppressed refusal is counted"
        );
        assert_eq!(
            reporter.flush(first.generation).await,
            None,
            "a window is summarised once"
        );

        // The next window opens with a detail again.
        assert!(
            reporter
                .account(t0 + Duration::from_millis(1_500))
                .await
                .detail
        );
    }

    #[tokio::test]
    async fn a_refusal_after_an_unflushed_window_reports_the_old_count_and_opens_a_new_window() {
        let reporter = RefusalReporter::with_sink(Duration::from_secs(1), |_| {});
        let t0 = Instant::now();
        assert!(reporter.account(t0).await.detail);
        for _ in 0..4 {
            reporter.account(t0 + Duration::from_millis(10)).await;
        }
        let later = reporter.account(t0 + Duration::from_secs(2)).await;
        assert!(later.detail);
        assert_eq!(later.late_summary, Some(4));
        assert_eq!(
            reporter.flush(later.generation).await,
            None,
            "nothing is double-counted"
        );
    }

    /// SEC-05 / CE-261-01: a timer that runs late (after a newer window opened)
    /// must not clear the newer window. Mutant M6 drops the generation check.
    #[tokio::test]
    async fn a_late_timer_for_an_old_window_cannot_reopen_the_next_window() {
        let reporter = RefusalReporter::with_sink(Duration::from_secs(1), |_| {});
        let t0 = Instant::now();
        let first = reporter.account(t0).await;
        assert!(first.detail);
        // A suppressed refusal in window 1 schedules its timer.
        let suppressed = reporter.account(t0 + Duration::from_millis(100)).await;
        assert!(suppressed.flush_at.is_some());
        assert_eq!(suppressed.generation, first.generation);
        // Window 1 ends before its timer runs; the next refusal opens window 2.
        let second = reporter.account(t0 + Duration::from_millis(1_500)).await;
        assert!(second.detail);
        assert_eq!(second.late_summary, Some(1));
        assert_ne!(second.generation, first.generation);
        // The stale timer fires now: it must do nothing.
        assert_eq!(reporter.flush(suppressed.generation).await, None);
        // A refusal 100 ms after window 2 opened stays suppressed.
        let third = reporter.account(t0 + Duration::from_millis(1_600)).await;
        assert!(!third.detail, "a stale timer reopened the window");
    }

    /// SEC-01 round 2: only known local filesystems are trusted. Mutant M10
    /// accepts any filesystem.
    #[test]
    #[cfg(target_os = "linux")]
    fn only_known_local_filesystems_are_trusted_for_ownership_checks() {
        use super::safe::fs_type_trusted;
        for (name, magic) in [
            ("ext4", 0xEF53u64),
            ("xfs", 0x5846_5342),
            ("btrfs", 0x9123_683E),
            ("tmpfs", 0x0102_1994),
            ("ramfs", 0x8584_58F6),
            ("overlayfs", 0x794C_7630),
            ("f2fs", 0xF2F5_2010),
            ("zfs", 0x2FC1_2FC1),
            ("bcachefs", 0xCA45_1A4E),
        ] {
            assert!(fs_type_trusted(magic), "{name} must be trusted");
        }
        for (name, magic) in [
            ("cifs", 0xFF53_4D42u64),
            ("smb2", 0xFE53_4D42),
            ("nfs", 0x6969),
            ("fuse", 0x6573_5546),
            ("9p", 0x0102_1997),
            ("unknown", 0x1234_5678),
            ("zero", 0),
        ] {
            assert!(!fs_type_trusted(magic), "{name} must not be trusted");
        }
        // A sign-extended 32-bit magic (how some libcs report it) is the same.
        assert!(fs_type_trusted(0xFFFF_FFFF_0000_EF53));
        assert!(!fs_type_trusted(0xFFFF_FFFF_FF53_4D42));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn only_a_missing_attribute_or_an_acl_less_filesystem_counts_as_no_acl() {
        use super::safe::{Presence, presence_of};
        assert_eq!(presence_of(24, 0), Presence::Present);
        assert_eq!(presence_of(0, 0), Presence::Present);
        assert_eq!(presence_of(-1, libc::ENODATA), Presence::Absent);
        assert_eq!(presence_of(-1, libc::ENOTSUP), Presence::Absent);
        // Anything else cannot be ruled out and fails closed.
        for errno in [libc::EACCES, libc::EIO, libc::ERANGE, libc::EPERM, 0] {
            assert_eq!(presence_of(-1, errno), Presence::Unknown, "errno {errno}");
        }
    }

    #[tokio::test]
    async fn the_suppressed_counter_saturates_instead_of_wrapping() {
        let reporter = RefusalReporter::with_sink(Duration::from_secs(1), |_| {});
        let t0 = Instant::now();
        reporter.account(t0).await;
        reporter.state.lock().await.suppressed = u64::MAX;
        let again = reporter.account(t0).await;
        assert_eq!(reporter.flush(again.generation).await, Some(u64::MAX));
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_prints_one_detail_and_a_summary_after_the_last_attempt() {
        let (reporter, mut rx) = capturing(Duration::from_secs(1));
        for seed in 0..50u8 {
            reporter.refused(&peer(seed), ReasonClass::NotPinned).await;
        }
        assert_eq!(drain(&mut rx).len(), 1, "one detail for the burst");
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let seen = drain(&mut rx);
        // The first detail was drained above; only the summary is left.
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0].contains("49 more refused"), "{seen:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_detail_names_only_the_public_identity_and_the_class() {
        let (reporter, mut rx) = capturing(Duration::from_secs(1));
        reporter.refused(&peer(0), ReasonClass::NotPinned).await;
        for seed in 1..10u8 {
            reporter.refused(&peer(seed), ReasonClass::NotPinned).await;
        }
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let seen = drain(&mut rx);
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(
            seen[0],
            format!("{DENIAL_REASON}: {} (not-pinned)", peer(0).as_str())
        );
        assert_eq!(
            seen[1],
            format!("{DENIAL_REASON}: 9 more refused in the last second")
        );
        for line in &seen {
            assert!(!line.contains(peer(7).as_str()), "no per-identity flood");
        }
    }

    #[cfg(target_os = "linux")]
    mod unix_fs {
        use super::*;
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        fn trust_root() -> tempfile::TempDir {
            // `tempdir()` is 0700 and owned by this account.
            let dir = tempfile::tempdir().expect("root");
            let canonical = std::fs::canonicalize(dir.path()).expect("canonical");
            assert_eq!(canonical, dir.path(), "tempdirs here have no symlink");
            dir
        }

        fn write_roster(root: &Path, body: &str) {
            let state = root.join(".rustain");
            std::fs::create_dir_all(&state).expect("state dir");
            std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755))
                .expect("chmod dir");
            let file = state.join("p2p.json");
            std::fs::write(&file, body).expect("roster");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))
                .expect("chmod file");
        }

        #[test]
        fn a_safe_root_reads_and_every_unsafe_shape_admits_nobody() {
            let root = trust_root();
            write_roster(root.path(), &roster_for(&[1]));
            assert_eq!(decide(root.path(), &peer_of_signing_seed(1)), Ok(()));

            // Writable by group: refused.
            let file = root.path().join(".rustain/p2p.json");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o664)).unwrap();
            assert_eq!(
                decide(root.path(), &peer_of_signing_seed(1)),
                Err(ReasonClass::Invalid)
            );
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(decide(root.path(), &peer_of_signing_seed(1)), Ok(()));

            // A symlinked roster: refused, even to a valid one.
            let elsewhere = root.path().join("valid-elsewhere.json");
            std::fs::write(&elsewhere, roster_for(&[1])).unwrap();
            std::fs::remove_file(&file).unwrap();
            symlink(&elsewhere, &file).unwrap();
            assert_eq!(
                decide(root.path(), &peer_of_signing_seed(1)),
                Err(ReasonClass::Invalid)
            );

            // A symlinked state directory: refused.
            std::fs::remove_file(&file).unwrap();
            let moved = root.path().join("moved-state");
            std::fs::rename(root.path().join(".rustain"), &moved).unwrap();
            symlink(&moved, root.path().join(".rustain")).unwrap();
            assert_eq!(
                decide(root.path(), &peer_of_signing_seed(1)),
                Err(ReasonClass::Invalid)
            );
        }

        #[test]
        fn missing_oversized_and_directory_rosters_have_their_own_classes() {
            let root = trust_root();
            assert_eq!(
                decide(root.path(), &peer_of_signing_seed(1)),
                Err(ReasonClass::Absent)
            );
            write_roster(root.path(), &roster_for(&[1]));
            let file = root.path().join(".rustain/p2p.json");

            let mut oversized = roster_for(&[1]);
            oversized.push_str(&" ".repeat(ROSTER_MAX_BYTES));
            std::fs::write(&file, oversized).unwrap();
            assert_eq!(
                decide(root.path(), &peer_of_signing_seed(1)),
                Err(ReasonClass::Invalid),
                "a roster over the cap is refused, not truncated"
            );

            std::fs::remove_file(&file).unwrap();
            std::fs::create_dir(&file).unwrap();
            assert_eq!(
                decide(root.path(), &peer_of_signing_seed(1)),
                Err(ReasonClass::Invalid),
                "a non-regular roster is refused"
            );
        }

        /// An extended ACL (one named-user entry), written straight to the
        /// attribute the kernel reads, so no `setfacl` binary is needed.
        fn set_acl(path: &Path, name: &str, with_mask: bool) {
            use std::os::unix::ffi::OsStrExt as _;
            let entry = |tag: u16, perm: u16, id: u32| {
                let mut bytes = Vec::new();
                bytes.extend(tag.to_le_bytes());
                bytes.extend(perm.to_le_bytes());
                bytes.extend(id.to_le_bytes());
                bytes
            };
            let none = u32::MAX;
            let mut acl = 2u32.to_le_bytes().to_vec();
            acl.extend(entry(0x01, 7, none));
            acl.extend(entry(0x02, 4, 12_345));
            acl.extend(entry(0x04, 5, none));
            if with_mask {
                acl.extend(entry(0x10, 5, none));
            }
            acl.extend(entry(0x20, 5, none));
            let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            let name = std::ffi::CString::new(name).unwrap();
            // SAFETY: valid NUL-terminated strings and a live buffer.
            let result = unsafe {
                libc::setxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    acl.as_ptr().cast(),
                    acl.len(),
                    0,
                )
            };
            assert_eq!(
                result,
                0,
                "this filesystem refuses POSIX ACL attributes ({}); the ACL witnesses need \
                 one that supports them (ext4, xfs, btrfs, tmpfs, overlayfs)",
                std::io::Error::last_os_error()
            );
        }

        /// The real path over the filesystems this container offers: overlayfs
        /// (`/tmp`), btrfs (the build volume) and tmpfs (`/dev/shm`) all pass.
        /// A runner with none of these would fail the witness above loudly.
        #[test]
        fn roots_on_the_local_filesystems_this_host_offers_are_accepted() {
            let mut tried = Vec::new();
            for base in [std::env::temp_dir(), PathBuf::from("/dev/shm")] {
                let Ok(base) = std::fs::canonicalize(&base) else {
                    continue;
                };
                let Ok(dir) = tempfile::Builder::new().tempdir_in(&base) else {
                    continue;
                };
                write_roster(dir.path(), &roster_for(&[1]));
                assert_eq!(
                    decide(dir.path(), &peer_of_signing_seed(1)),
                    Ok(()),
                    "a root under {} must be accepted",
                    base.display()
                );
                tried.push(base);
            }
            assert!(!tried.is_empty(), "no usable local filesystem to test");
            eprintln!("roots accepted under: {tried:?}");
        }

        /// SEC-01: mode bits do not say who may write where a POSIX ACL exists.
        #[test]
        fn an_extended_acl_on_the_roster_a_directory_or_a_default_admits_nobody() {
            let root = trust_root();
            write_roster(root.path(), &roster_for(&[1]));
            assert_eq!(decide(root.path(), &peer_of_signing_seed(1)), Ok(()));
            let file = root.path().join(".rustain/p2p.json");
            let state = root.path().join(".rustain");

            // On the roster file.
            set_acl(&file, "system.posix_acl_access", true);
            assert_eq!(
                decide(root.path(), &peer_of_signing_seed(1)),
                Err(ReasonClass::Acl)
            );
            write_roster(root.path(), &roster_for(&[1]));
            std::fs::remove_file(&file).unwrap();
            write_roster(root.path(), &roster_for(&[1]));
            assert_eq!(decide(root.path(), &peer_of_signing_seed(1)), Ok(()));

            // A default ACL on the state directory (decides later files' ACLs).
            set_acl(&state, "system.posix_acl_default", true);
            assert_eq!(
                decide(root.path(), &peer_of_signing_seed(1)),
                Err(ReasonClass::Acl)
            );
        }

        #[test]
        fn an_extended_acl_on_the_root_is_refused_before_anything_binds() {
            let root = trust_root();
            assert_eq!(validate_root(root.path()), Ok(()));
            set_acl(root.path(), "system.posix_acl_access", true);
            assert!(matches!(
                validate_root(root.path()),
                Err(RootRefusal::Unsafe { .. })
            ));
        }

        #[test]
        #[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
        fn ownership_and_mode_policy_trusts_only_root_and_the_running_account() {
            use super::safe::{directory_trusted, roster_trusted};
            const DIR: u32 = libc::S_IFDIR as u32;
            const REG: u32 = libc::S_IFREG as u32;
            const STICKY: u32 = libc::S_ISVTX as u32;
            let (me, other) = (1000, 4242);
            // The account running the relay, and root, are trusted owners.
            assert!(directory_trusted(DIR | 0o755, me, me, false));
            assert!(directory_trusted(DIR | 0o755, 0, me, false));
            assert!(roster_trusted(REG | 0o644, 0, me));
            assert!(roster_trusted(REG | 0o600, me, me));
            // Another account owning either is not, whatever the mode.
            assert!(!directory_trusted(DIR | 0o755, other, me, false));
            assert!(!directory_trusted(DIR | 0o700, other, me, true));
            assert!(!roster_trusted(REG | 0o644, other, me));
            // Group or other write access is not, even for a trusted owner.
            for write in [0o020, 0o002, 0o022] {
                assert!(!directory_trusted(DIR | 0o755 | write, me, me, false));
                assert!(!roster_trusted(REG | 0o644 | write, me, me));
            }
            // Only a root-owned sticky directory ABOVE the root is tolerated.
            assert!(directory_trusted(DIR | 0o777 | STICKY, 0, me, true));
            assert!(!directory_trusted(DIR | 0o777 | STICKY, 0, me, false));
            assert!(!directory_trusted(DIR | 0o777 | STICKY, me, me, true));
            assert!(!directory_trusted(DIR | 0o777, 0, me, true));
            // Not a directory / not a regular file.
            assert!(!directory_trusted(REG | 0o644, me, me, false));
            assert!(!roster_trusted(DIR | 0o755, me, me));
            assert!(!roster_trusted(libc::S_IFLNK as u32 | 0o777, me, me));
        }

        #[test]
        fn a_root_is_validated_before_anything_binds() {
            let root = trust_root();
            assert_eq!(validate_root(root.path()), Ok(()));
            assert!(matches!(
                validate_root(&root.path().join("nope")),
                Err(RootRefusal::Missing { .. })
            ));
            assert!(matches!(
                validate_root(Path::new("relative/dir")),
                Err(RootRefusal::Unsafe { .. })
            ));
            let linked = root.path().join("link");
            symlink(root.path(), &linked).unwrap();
            assert!(matches!(
                validate_root(&linked),
                Err(RootRefusal::Unsafe { .. })
            ));
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
            assert!(matches!(
                validate_root(root.path()),
                Err(RootRefusal::Unsafe { .. })
            ));
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        #[tokio::test]
        async fn a_burst_over_the_read_cap_is_refused_busy_not_queued() {
            let root = trust_root();
            write_roster(root.path(), &roster_for(&[1]));
            let (reporter, mut lines) = capturing(Duration::from_secs(60));
            let admission = WorkspaceAdmission::new(root.path().to_path_buf(), reporter);
            let held = (0..MAX_CONCURRENT_READS)
                .map(|_| admission.reads.clone().try_acquire_owned().expect("permit"))
                .collect::<Vec<_>>();
            let key = ed25519_dalek::SigningKey::from_bytes(&[1; 32])
                .verifying_key()
                .to_bytes();
            assert!(matches!(
                admission.admit(&key).await,
                Access::Deny { reason: Some(reason) } if reason == DENIAL_REASON
            ));
            assert!(drain(&mut lines)[0].ends_with("(busy)"));
            drop(held);
            assert_eq!(admission.admit(&key).await, Access::Allow);
        }
    }
}
