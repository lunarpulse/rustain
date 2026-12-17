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

use crate::adapters::p2p_config::parse_workspace_p2p_config;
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
mod safe {
    use std::ffi::{CStr, c_int};
    use std::io::Read as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::{Component, Path};

    use super::ROSTER_MAX_BYTES;

    /// A filesystem failure, classified without carrying any text.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Fault {
        Missing,
        Unsafe,
        Unreadable,
        /// An extended POSIX ACL (or one that could not be ruled out).
        Acl,
        /// A filesystem not known to enforce local ownership and modes.
        Fs,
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

    fn fs_trusted(fd: &OwnedFd) -> Result<(), Fault> {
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
    fn acl_free(fd: &OwnedFd, directory: bool) -> Result<(), Fault> {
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

    fn fstat(fd: &OwnedFd) -> Result<libc::stat, Fault> {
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
    pub(super) fn open_root(root: &Path) -> Result<OwnedFd, Fault> {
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
        for (index, name) in names.iter().enumerate() {
            let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| Fault::Unsafe)?;
            let child = open_at(Some(&dir), &name, DIR)?;
            if !directory_ok(&fstat(&child)?, index + 1 < names.len()) {
                return Err(Fault::Unsafe);
            }
            fs_trusted(&child)?;
            acl_free(&child, true)?;
            dir = child;
        }
        Ok(dir)
    }

    /// Read one capped snapshot of `.rustain/p2p.json` under an opened root.
    pub(super) fn read_roster(root: &OwnedFd) -> Result<Vec<u8>, Fault> {
        let state_dir = open_at(Some(root), c".rustain", DIR)?;
        if !directory_ok(&fstat(&state_dir)?, false) {
            return Err(Fault::Unsafe);
        }
        fs_trusted(&state_dir)?;
        acl_free(&state_dir, true)?;
        // `O_NONBLOCK` so that a FIFO planted at the roster's name cannot park
        // this thread; the type check below refuses it.
        let file = open_at(
            Some(&state_dir),
            c"p2p.json",
            libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )?;
        let stat = fstat(&file)?;
        if !roster_trusted(mode_of(&stat), stat.st_uid, euid()) {
            return Err(Fault::Unsafe);
        }
        fs_trusted(&file)?;
        acl_free(&file, false)?;
        let mut bytes = Vec::new();
        std::fs::File::from(file)
            .take(ROSTER_MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Fault::Unreadable)?;
        if bytes.len() > ROSTER_MAX_BYTES {
            return Err(Fault::Unsafe);
        }
        Ok(bytes)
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
            safe::Fault::Unreadable => ReasonClass::Unavailable,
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
