//! The on-disk room store (AD-2812, ADR-28-1-07): `<data_dir>/shared-rooms/<room-id>/`.
//!
//! ```text
//! shared-rooms/.bindings.lock          binding lock (data-dir wide)
//! shared-rooms/<room-id>/local.json    bound session, protocol version
//! shared-rooms/<room-id>/room.lock     per-room lock
//! shared-rooms/<room-id>/feeds/<peer-id>.<membership>.jsonl   one chain per feed
//! shared-rooms/<room-id>/forks.jsonl   fork evidence: entries held off their chains
//! shared-rooms/<room-id>/pending/<entry-hash>.json   entries waiting for their causes
//! shared-rooms/<room-id>/heads.jsonl   the latest head statement of each member
//! ```
//!
//! Directories are `0700` and files `0600`, owned by this user, and judged without following a
//! link: a wrong mode, a foreign owner or a symbolic link is refused, never repaired. A room
//! appears all at once: it is staged in `.staging`, synced, renamed into place and the parent
//! synced, so the binding to its session is durable when [`RoomStore::create`] returns.
//!
//! [`RoomStore::open_verified`] rebuilds the room from its files and verifies every entry and
//! every chain link. Only a final line without its line feed (a torn append, never
//! acknowledged) is dropped, under the room lock. Anything else wrong closes the room with an
//! error and leaves every byte as it was.
//!
//! Writes. [`RoomStore::ingest`] takes anybody's verified entry and [`RoomStore::append_local`]
//! signs this host's own. Both run under the room lock, after checking that no other owner
//! changed the files since this store read them, and both return only after `fsync`: an entry
//! that was acknowledged is on disk, and one that was not may or may not be, never half. A
//! repeated entry changes nothing. An entry that stays in the pending area is promoted, in
//! hash order, as soon as its causes are stored, also at open, so a crash between two steps of
//! a cascade is finished by the next open.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

use serde_json::Value;
use thiserror::Error;

use super::approval_clock::{ApprovalClocks, Now, may_change_waits};
use super::binding::{
    BINDING_LOCK, LOCAL_FILE, LocalState, LockGuard, check_session, lock, read_local, scan,
};
use super::evidence::{HeadRef, MAX_HEAD_REFS, VerifiedHeads, covering, verify_heads};
use super::feeds::{Feeds, Limits, Place, Verdict};
use super::fold::{EntryStatus, Projection, VerifiedSet, VoidReason, fold};
use super::invites::reserved_sessions;
use super::object::{
    Actor, EntryHash, FeedKey, ObjectError, RoomId, UnsignedEntry, VerifiedEntry, sign_entry,
    verify_entry,
};
use super::profile::{Kind, MAX_ENTRY_BYTES, Profile};
use super::wire::{FeedWant, MAX_PAGE_BYTES, MAX_PAGE_OBJECTS, MAX_PULL_HASHES, Pull};
use crate::adapters::peer_authority::write_atomically;
use crate::adapters::rap::AgentSigner;
use crate::domain::models::PeerId;

pub(super) const ROOMS_DIR: &str = "shared-rooms";
const FEEDS_DIR: &str = "feeds";
const PENDING_DIR: &str = "pending";
const ROOM_LOCK: &str = "room.lock";
const STAGING: &str = ".staging";
const FORKS_FILE: &str = "forks.jsonl";
const HEADS_FILE: &str = "heads.jsonl";
/// The head statements of one room: one per member, each at most 16 KiB.
const MAX_HEADS_FILE: u64 = 4 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("{op}: {source}")]
    Io {
        op: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("{} is not private to this user: {reason}", .path.display())]
    Unsafe { path: PathBuf, reason: &'static str },
    #[error("writing the local state: {0}")]
    Write(String),
    #[error("this session is already bound to room {0}")]
    AlreadyBound(RoomId),
    #[error("room {0} already exists in this data directory")]
    RoomExists(RoomId),
    #[error("this session has accepted an invite and waits for its confirmation")]
    SessionReserved,
    #[error("room {0} is not in this data directory")]
    NotFound(RoomId),
    #[error("only a genesis entry creates a room")]
    NotGenesis,
    #[error("the caller withdrew the new room while the binding was locked")]
    Withdrawn,
    #[error("a session identifier is a short, nonempty line")]
    BadSession,
    #[error("{} stayed locked by another owner", .0.display())]
    Busy(PathBuf),
    #[error(
        "the room store is corrupt ({file}, line {line}): {reason}; the room is closed and its files are untouched"
    )]
    Corrupt {
        file: String,
        line: usize,
        reason: String,
    },
    #[error("the entry belongs to another room or to another protocol version")]
    OutsideRoom,
    #[error("the entry cannot be built or signed: {0}")]
    Object(#[from] ObjectError),
    #[error("the entry's chain is inconsistent: {0}")]
    BadChain(&'static str),
    #[error("the {0} bound is reached")]
    Quota(&'static str),
    #[error("the room changed on disk since this store read it; open it again")]
    Stale,
    #[error("this host's agent is not a current member of the room")]
    NotMember,
    #[error("the room's own record refuses the entry: {0:?}")]
    Refused(VoidReason),
}

pub(super) fn io(op: &'static str) -> impl FnOnce(std::io::Error) -> StoreError {
    move |source| StoreError::Io { op, source }
}

fn unsafe_at(path: &Path, reason: &'static str) -> StoreError {
    StoreError::Unsafe {
        path: path.to_owned(),
        reason,
    }
}

fn corrupt(file: &str, line: usize, reason: impl Into<String>) -> StoreError {
    StoreError::Corrupt {
        file: file.to_owned(),
        line,
        reason: reason.into(),
    }
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Whether `meta`, read without following a link, is a private directory (`dir`) or file of
/// this user: not a link, the right type, owned by us, mode exactly `0700` or `0600`.
pub(super) fn judge(path: &Path, meta: &Metadata, dir: bool) -> Result<(), StoreError> {
    let kind = meta.file_type();
    if kind.is_symlink() {
        return Err(unsafe_at(path, "is a symbolic link"));
    }
    if dir && !kind.is_dir() {
        return Err(unsafe_at(path, "is not a directory"));
    }
    if !dir && !kind.is_file() {
        return Err(unsafe_at(path, "is not a regular file"));
    }
    if meta.uid() != effective_uid() {
        return Err(unsafe_at(path, "is owned by another user"));
    }
    let wanted = if dir { 0o700 } else { 0o600 };
    if meta.mode() & 0o777 != wanted {
        return Err(unsafe_at(path, "has the wrong mode"));
    }
    Ok(())
}

/// Whether the private directory `path` exists; a link, wrong mode or foreign owner is an error.
pub(super) fn check_dir_opt(path: &Path) -> Result<bool, StoreError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => judge(path, &meta, true).map(|()| true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io("reading directory metadata")(error)),
    }
}

fn check_dir(path: &Path) -> Result<(), StoreError> {
    let meta = std::fs::symlink_metadata(path).map_err(io("reading directory metadata"))?;
    judge(path, &meta, true)
}

/// Make the directory `0700`, or accept one that already is.
pub(super) fn create_private_dir(path: &Path) -> Result<(), StoreError> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(io("creating a room directory")(error)),
    }
    check_dir(path)
}

/// Open a private file of ours without following a link; `create` makes it `0600` when missing.
pub(super) fn open_private(path: &Path, write: bool, create: bool) -> Result<File, StoreError> {
    let file = OpenOptions::new()
        .read(true)
        .write(write)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| {
            if error.raw_os_error() == Some(libc::ELOOP) {
                unsafe_at(path, "is a symbolic link")
            } else {
                io("opening a room file")(error)
            }
        })?;
    let meta = file.metadata().map_err(io("reading file metadata"))?;
    judge(path, &meta, false)?;
    Ok(file)
}

/// Read a private file of at most `max` bytes; the size is judged before it is allocated.
pub(super) fn read_private(path: &Path, max: u64) -> Result<Vec<u8>, StoreError> {
    let file = open_private(path, false, false)?;
    let len = file.metadata().map_err(io("reading file metadata"))?.len();
    if len > max {
        let name = path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        return Err(corrupt(&name, 0, "above its size bound"));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.take(max)
        .read_to_end(&mut bytes)
        .map_err(io("reading a room file"))?;
    Ok(bytes)
}

#[cfg(test)]
thread_local! {
    static SYNCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Count one `fsync` on this thread: a test hook to show how many a write costs.
fn note_sync() {
    #[cfg(test)]
    SYNCS.with(|taken| taken.set(taken.get() + 1));
}

/// The `fsync`s this thread's store calls have made since it started: a test hook.
#[cfg(test)]
pub(super) fn syncs_taken() -> usize {
    SYNCS.with(std::cell::Cell::get)
}

fn sync_file(file: &File, what: &'static str) -> Result<(), StoreError> {
    note_sync();
    file.sync_all().map_err(io(what))
}

pub(super) fn sync_dir(path: &Path) -> Result<(), StoreError> {
    note_sync();
    File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(io("syncing a directory"))
}

/// One line to append to a file, and what must be durable before it may be.
#[derive(Debug)]
struct Append {
    dir: PathBuf,
    name: String,
    line: Vec<u8>,
    hash: EntryHash,
    causes: Vec<EntryHash>,
}

/// The writes of a batch, in the order the entries were stored in memory.
#[derive(Debug, Default)]
struct Journal {
    appends: Vec<Append>,
    parks: Vec<VerifiedEntry>,
    unparks: Vec<EntryHash>,
}

/// The result of [`RoomStore::ingest_batch`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Batch {
    /// Every entry that became stored, in the order they were.
    pub stored: Vec<EntryHash>,
    /// Entries that wait for a cause.
    pub parked: usize,
}

impl Batch {
    /// Whether the stored set grew.
    #[must_use]
    pub fn changed(&self) -> bool {
        !self.stored.is_empty()
    }
}

/// What an arriving entry turned out to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    /// Stored as the next entry of its feed.
    Stored,
    /// Stored as fork evidence: its feed's slot was taken by another entry.
    Forked,
    /// A cause is missing: it waits in the pending area and is not projected yet.
    Pending,
    /// Held or waiting already: nothing changed.
    Repeat,
}

/// The result of [`RoomStore::ingest`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delta {
    pub arrival: Arrival,
    /// Every entry that became stored by this call, in the order written: the arriving entry,
    /// if it was stored, then the pending entries it completed.
    pub stored: Vec<EntryHash>,
}

impl Delta {
    /// Whether the stored set grew, so heads changed and a new head statement is due.
    #[must_use]
    pub fn changed(&self) -> bool {
        !self.stored.is_empty()
    }
}

/// An entry this host's agent wants to write; the store adds the position and the signature.
#[derive(Clone, Debug)]
pub struct Draft {
    pub actor: Actor,
    pub at_ms: u64,
    pub kind: Kind,
    pub body: Value,
}

/// The names, sizes and modification times of the files the store keeps, as it last saw them.
/// A different answer means another owner wrote since, and this store's memory is out of date.
#[derive(Debug, PartialEq, Eq)]
struct Fingerprint(Vec<(String, u64, u128)>);

/// The length of a regular file, or `None` when there is no such file.
fn len_opt(path: &Path) -> Result<Option<u64>, StoreError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta.len())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io("reading file metadata")(error)),
    }
}

fn stamp(meta: &Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_nanos())
}

fn fingerprint(room_dir: &Path) -> Result<Fingerprint, StoreError> {
    let mut files = Vec::new();
    for dir in [FEEDS_DIR, PENDING_DIR] {
        let listing =
            std::fs::read_dir(room_dir.join(dir)).map_err(io("listing a room directory"))?;
        for item in listing {
            let item = item.map_err(io("listing a room directory"))?;
            let meta = item.metadata().map_err(io("reading file metadata"))?;
            files.push((
                format!("{dir}/{}", item.file_name().to_string_lossy()),
                meta.len(),
                stamp(&meta),
            ));
        }
    }
    for name in [FORKS_FILE, HEADS_FILE] {
        match std::fs::symlink_metadata(room_dir.join(name)) {
            Ok(meta) => files.push((name.to_owned(), meta.len(), stamp(&meta))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io("reading file metadata")(error)),
        }
    }
    files.sort();
    Ok(Fingerprint(files))
}

/// A room opened and verified from disk.
#[derive(Debug)]
pub struct RoomStore {
    room: RoomId,
    room_dir: PathBuf,
    session: String,
    profile: Profile,
    genesis: VerifiedEntry,
    feeds: Feeds,
    fingerprint: Fingerprint,
    /// The fold of `feeds`, computed on first use and dropped by every change of the stored
    /// set, so a read that follows no write folds nothing.
    projected: OnceLock<Projection>,
    /// Set while a batch is stored: the writes it would make, kept to be made together.
    journal: Option<Journal>,
    /// This host's own switch for the approval fallback, read from `local.json` (missing: off).
    fallback: bool,
    /// The host's clocks of the approval fallback, in a room whose profile has waits and only
    /// when the host injected its time: memory only, lost with the store.
    clocks: Option<ApprovalClocks>,
}

impl RoomStore {
    /// Create the room whose signed `genesis` is given, bound to `session`, under
    /// `<data_dir>/shared-rooms/`. Everything is durable when this returns.
    ///
    /// # Errors
    ///
    /// `genesis` is not a genesis; `session` is invalid or already bound to a room; the room
    /// already exists; the store is unsafe, locked by another owner or cannot be written.
    pub fn create(
        data_dir: &Path,
        session: &str,
        genesis: &VerifiedEntry,
    ) -> Result<RoomId, StoreError> {
        Self::create_while(data_dir, session, genesis, || true)
    }

    /// [`Self::create`], asking `still_wanted` once the binding lock is held and the session is
    /// known to be unbound: the last moment before anything is written. When it answers
    /// `false` nothing is written and the error is [`StoreError::Withdrawn`]. The lock can
    /// make a caller wait, so a fact that may have changed during the wait is asked here.
    ///
    /// # Errors
    ///
    /// Those of [`Self::create`], and `Withdrawn`.
    pub fn create_while(
        data_dir: &Path,
        session: &str,
        genesis: &VerifiedEntry,
        still_wanted: impl FnOnce() -> bool,
    ) -> Result<RoomId, StoreError> {
        Self::create_inner(data_dir, session, genesis, None, still_wanted)
    }

    /// Create the room of a confirmed join: `session` accepted `invite`, so the reservation
    /// that invite holds on the session is the one thing allowed to stand in the way.
    ///
    /// # Errors
    ///
    /// Those of [`Self::create`]; another invite's reservation of the session is
    /// [`StoreError::SessionReserved`].
    pub(super) fn create_joined(
        data_dir: &Path,
        session: &str,
        genesis: &VerifiedEntry,
        invite: &EntryHash,
    ) -> Result<RoomId, StoreError> {
        Self::create_inner(data_dir, session, genesis, Some(invite), || true)
    }

    /// Bind the kept copy of `room` to `session`, which accepted `invite`: the room of an
    /// earlier membership, taken over by a new one. The session must be free or already this
    /// room's, and no other invite may hold a reservation on it. The copy's record is not
    /// touched.
    ///
    /// # Errors
    ///
    /// The session is invalid, bound to another room or reserved by another invite; the room
    /// is not here or cannot be read; the binding cannot be written.
    pub(super) fn rebind(
        data_dir: &Path,
        room: &RoomId,
        session: &str,
        invite: &EntryHash,
    ) -> Result<(), StoreError> {
        check_session(session)?;
        let rooms = data_dir.join(ROOMS_DIR);
        let _binding = lock(&rooms.join(BINDING_LOCK))?;
        match scan(&rooms, session)? {
            Some(held) if held != *room => return Err(StoreError::AlreadyBound(held)),
            _ => {}
        }
        let reserved = reserved_sessions(&rooms)?
            .into_iter()
            .any(|(held, waiting)| held == session && waiting != *invite);
        if reserved {
            return Err(StoreError::SessionReserved);
        }
        let room_dir = rooms.join(room.to_hex());
        if !check_dir_opt(&room_dir)? {
            return Err(StoreError::NotFound(*room));
        }
        let _room_lock = lock(&room_dir.join(ROOM_LOCK))?;
        let local = read_local(&room_dir)?;
        if local.session == session {
            return Ok(());
        }
        let body = serde_json::to_string(&LocalState {
            session: session.to_owned(),
            version: local.version,
            fallback: false,
        })
        .map_err(|error| StoreError::Write(error.to_string()))?;
        write_atomically(&room_dir.join(LOCAL_FILE), "local", &body).map_err(StoreError::Write)?;
        sync_dir(&room_dir)
    }

    /// Release `session` from the kept copy of `room`: the copy stays on disk, verified and
    /// readable by its room ID, but no session is bound to it any more, so the session may
    /// join another room. The copy's record is not touched. Releasing a session the room is not
    /// bound to does nothing.
    ///
    /// # Errors
    ///
    /// The session is invalid; the room is not here or cannot be read; the binding cannot be
    /// written.
    pub(super) fn release(data_dir: &Path, room: &RoomId, session: &str) -> Result<(), StoreError> {
        check_session(session)?;
        let rooms = data_dir.join(ROOMS_DIR);
        let _binding = lock(&rooms.join(BINDING_LOCK))?;
        let room_dir = rooms.join(room.to_hex());
        if !check_dir_opt(&room_dir)? {
            return Err(StoreError::NotFound(*room));
        }
        let _room_lock = lock(&room_dir.join(ROOM_LOCK))?;
        let local = read_local(&room_dir)?;
        if local.session != session {
            return Ok(());
        }
        let body = serde_json::to_string(&LocalState {
            session: released_session(room),
            version: local.version,
            fallback: false,
        })
        .map_err(|error| StoreError::Write(error.to_string()))?;
        write_atomically(&room_dir.join(LOCAL_FILE), "local", &body).map_err(StoreError::Write)?;
        sync_dir(&room_dir)
    }

    fn create_inner(
        data_dir: &Path,
        session: &str,
        genesis: &VerifiedEntry,
        accepted: Option<&EntryHash>,
        still_wanted: impl FnOnce() -> bool,
    ) -> Result<RoomId, StoreError> {
        check_session(session)?;
        if genesis.entry().kind != Kind::Genesis {
            return Err(StoreError::NotGenesis);
        }
        let rooms = data_dir.join(ROOMS_DIR);
        if !check_dir_opt(&rooms)? {
            create_private_dir(&rooms)?;
            sync_dir(data_dir)?;
        }
        let _binding = lock(&rooms.join(BINDING_LOCK))?;
        if let Some(room) = scan(&rooms, session)? {
            return Err(StoreError::AlreadyBound(room));
        }
        let reserved = reserved_sessions(&rooms)?
            .into_iter()
            .any(|(held, invite)| held == session && Some(&invite) != accepted);
        if reserved {
            return Err(StoreError::SessionReserved);
        }
        let room = genesis.room_id();
        let target = rooms.join(room.to_hex());
        if std::fs::symlink_metadata(&target).is_ok() {
            return Err(StoreError::RoomExists(room));
        }
        if !still_wanted() {
            return Err(StoreError::Withdrawn);
        }
        let staging = rooms.join(STAGING);
        remove_stale(&staging)?;
        stage(&staging, session, genesis)?;
        std::fs::rename(&staging, &target).map_err(io("publishing the room"))?;
        sync_dir(&rooms)?;
        Ok(room)
    }

    /// Open `room` and verify every entry in its files.
    ///
    /// # Errors
    ///
    /// The room is missing, unsafe, locked by another owner, or corrupt. Corruption closes the
    /// room and leaves its files unchanged; only a torn final line is dropped.
    pub fn open_verified(data_dir: &Path, room: &RoomId) -> Result<Self, StoreError> {
        Self::open_with(data_dir, room, Limits::DEFAULT)
    }

    /// [`Self::open_verified`] with the host's monotonic time given to the approval clocks, which
    /// start from the room as it is now.
    ///
    /// # Errors
    ///
    /// Those of [`Self::open_verified`].
    pub(super) fn open_clocked(
        data_dir: &Path,
        room: &RoomId,
        now: Now,
    ) -> Result<Self, StoreError> {
        let mut store = Self::open_with(data_dir, room, Limits::DEFAULT)?;
        if store.profile.has(Kind::ApprovalWait) {
            store.clocks = Some(ApprovalClocks::new(now));
            store.observe_approvals();
        }
        Ok(store)
    }

    pub(super) fn open_with(
        data_dir: &Path,
        room: &RoomId,
        limits: Limits,
    ) -> Result<Self, StoreError> {
        let rooms = data_dir.join(ROOMS_DIR);
        let room_dir = rooms.join(room.to_hex());
        if !check_dir_opt(&rooms)? || !check_dir_opt(&room_dir)? {
            return Err(StoreError::NotFound(*room));
        }
        let _room_lock = lock(&room_dir.join(ROOM_LOCK))?;
        let local = read_local(&room_dir)?;
        let feeds_dir = room_dir.join(FEEDS_DIR);
        check_dir(&feeds_dir)?;
        let pending_dir = room_dir.join(PENDING_DIR);
        check_dir(&pending_dir)?;
        let files = list_feeds(&feeds_dir)?;
        let creator = files
            .iter()
            .filter(|(key, _)| key.membership == *room.as_hash())
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        let [creator] = creator.as_slice() else {
            return Err(corrupt("feeds", 0, "the room has no single creator feed"));
        };

        let mut totals = Totals::default();
        let mut version = None;
        let creator_entries = read_feed(
            &feeds_dir,
            creator,
            room,
            &limits,
            &mut totals,
            &mut version,
        )?;
        let genesis = creator_entries
            .first()
            .filter(|first| first.entry().kind == Kind::Genesis)
            .cloned()
            .ok_or_else(|| corrupt(&creator.file_name(), 1, "no genesis in the creator feed"))?;
        let profile = Profile::for_genesis(genesis.entry().v)
            .map_err(|error| corrupt("genesis", 1, error.to_string()))?;
        if local.version != profile.version() {
            return Err(corrupt(
                LOCAL_FILE,
                0,
                "the version differs from the genesis",
            ));
        }
        let mut feeds = Feeds::new(&genesis, limits)
            .map_err(|error| corrupt("genesis", 1, error.to_string()))?;
        for entry in creator_entries.into_iter().skip(1) {
            feeds
                .commit(entry, Place::Main)
                .map_err(|error| corrupt(&creator.file_name(), 0, error.to_string()))?;
        }
        for (key, _) in files.iter().filter(|(key, _)| key != creator) {
            let entries = read_feed(&feeds_dir, key, room, &limits, &mut totals, &mut version)?;
            for entry in entries {
                feeds
                    .commit(entry, Place::Main)
                    .map_err(|error| corrupt(&key.file_name(), 0, error.to_string()))?;
            }
        }

        let forks = room_dir.join(FORKS_FILE);
        if len_opt(&forks)?.is_some() {
            read_lines(
                &forks,
                FORKS_FILE,
                limits.room_bytes,
                &mut totals,
                &limits,
                |entry, _| {
                    if entry.room_id() != *room {
                        return Err("the entry belongs to another room");
                    }
                    if version != Some(entry.entry().v) {
                        return Err("the entry is outside the room's version");
                    }
                    if feeds.holds(&entry.hash()) {
                        return Err("the entry is stored twice");
                    }
                    feeds
                        .commit(entry, Place::Fork)
                        .map_err(|_| "the entry belongs to another room")
                },
            )?;
        }
        feeds
            .close_check()
            .map_err(|reason| corrupt("feeds", 0, reason))?;
        load_pending(&pending_dir, &mut feeds, room, profile)?;
        load_heads(&room_dir, &mut feeds, room)?;

        let mut store = Self {
            room: *room,
            room_dir,
            session: local.session,
            profile,
            genesis,
            feeds,
            fingerprint: Fingerprint(Vec::new()),
            projected: OnceLock::new(),
            journal: None,
            fallback: local.fallback,
            clocks: None,
        };
        // A crash between two steps of a promotion leaves entries whose causes are stored.
        store.promote(&mut Delta {
            arrival: Arrival::Repeat,
            stored: Vec::new(),
        })?;
        store.fingerprint = fingerprint(&store.room_dir)?;
        Ok(store)
    }

    #[must_use]
    pub fn room(&self) -> &RoomId {
        &self.room
    }

    /// The session this room is bound to.
    #[must_use]
    pub fn session(&self) -> &str {
        &self.session
    }

    #[must_use]
    pub fn profile(&self) -> Profile {
        self.profile
    }

    #[must_use]
    pub fn genesis(&self) -> &VerifiedEntry {
        &self.genesis
    }

    /// The feeds that have a chain, in key order.
    pub fn feed_keys(&self) -> impl Iterator<Item = &FeedKey> {
        self.feeds.keys()
    }

    /// The chain of `key`, in sequence order.
    pub fn feed<'a>(&'a self, key: &FeedKey) -> impl Iterator<Item = &'a VerifiedEntry> + use<'a> {
        self.feeds.chain(key)
    }

    /// The chain of `key` from sequence `from` on.
    pub fn feed_from<'a>(
        &'a self,
        key: &FeedKey,
        from: u64,
    ) -> impl Iterator<Item = &'a VerifiedEntry> + use<'a> {
        self.feeds.chain_from(key, from)
    }

    /// Whether `peer` is the creator or named by a held join: someone whose head statement
    /// this copy keeps.
    #[must_use]
    pub fn knows(&self, peer: &PeerId) -> bool {
        self.feeds.knows(peer)
    }

    /// The head of every feed this copy holds, current members' feeds first, at most
    /// [`MAX_HEAD_REFS`] of them: what this host's own head statement attests.
    #[must_use]
    pub fn head_refs(&self) -> Vec<HeadRef> {
        let projection = self.projected();
        let mut refs: Vec<(bool, HeadRef)> = self
            .feeds
            .keys()
            .filter_map(|key| {
                let tip = self.feeds.tip(key)?;
                Some((
                    projection.current_member(&key.author).is_none(),
                    HeadRef {
                        author: key.author.clone(),
                        membership: key.membership,
                        seq: tip.entry().seq,
                        entry: tip.hash(),
                    },
                ))
            })
            .collect();
        refs.sort_by_key(|(former, _)| *former);
        refs.truncate(MAX_HEAD_REFS);
        refs.into_iter().map(|(_, head)| head).collect()
    }

    /// What this copy lacks, judged by what `theirs` says its attester holds and by the causes
    /// of the entries waiting here: the pull that asks for it. `None` when nothing is lacking.
    #[must_use]
    pub fn pull_for(&self, theirs: Option<&VerifiedHeads>) -> Option<Pull> {
        let mut feeds = Vec::new();
        let mut hashes = Vec::new();
        for head in theirs.map_or(&[][..], VerifiedHeads::refs) {
            let key = FeedKey {
                author: head.author.clone(),
                membership: head.membership,
            };
            let (next, _) = self.feeds.next_of(&key);
            if head.seq >= next {
                feeds.push(FeedWant {
                    feed: key,
                    from_seq: next,
                    locator: Vec::new(),
                });
            } else if !self.feeds.holds(&head.entry) && hashes.len() < MAX_PULL_HASHES {
                hashes.push(head.entry);
            }
        }
        for cause in self.feeds.missing_causes() {
            if hashes.len() >= MAX_PULL_HASHES {
                break;
            }
            if !hashes.contains(&cause) {
                hashes.push(cause);
            }
        }
        if feeds.is_empty() && hashes.is_empty() {
            return None;
        }
        Some(Pull {
            feeds,
            hashes,
            max_objects: u16::try_from(MAX_PAGE_OBJECTS).unwrap_or(u16::MAX),
            max_bytes: u32::try_from(MAX_PAGE_BYTES).unwrap_or(u32::MAX),
        })
    }

    /// Whether this copy holds something `theirs` does not cover: its attester is behind.
    #[must_use]
    pub fn behind(&self, theirs: &VerifiedHeads) -> bool {
        self.head_refs()
            .iter()
            .any(|ours| !covering(theirs, self.feeds.set(), ours.entry))
    }

    /// Entries held off their chains: the proof of every fork.
    pub fn fork_evidence(&self) -> impl Iterator<Item = &VerifiedEntry> {
        self.feeds.off_chain()
    }

    /// Entries waiting for their causes. They are not in [`Self::set`].
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.feeds.pending_len()
    }

    /// Everything stored, which is what the fold sees.
    #[must_use]
    pub fn set(&self) -> &VerifiedSet {
        self.feeds.set()
    }

    /// The room as this host's stored set shows it: a pure fold, computed once per change of
    /// the stored set.
    #[must_use]
    pub fn projected(&self) -> &Projection {
        self.projected
            .get_or_init(|| fold(self.feeds.set(), self.profile))
    }

    /// How many feeds this copy stores: a test hook for the bound on feeds.
    #[cfg(test)]
    pub(super) fn feed_count(&self) -> usize {
        self.feeds.keys().count()
    }

    /// Whether the fold is cached: a test hook for "a repeat does not drop it".
    #[cfg(test)]
    pub(super) fn is_folded(&self) -> bool {
        self.projected.get().is_some()
    }

    /// Look at the room now and tell the approval clocks. Called after each stored entry that
    /// can change what they watch, so a catch-up batch is seen one entry at a time.
    fn observe_approvals(&mut self) {
        let Some(clocks) = self.clocks.as_mut() else {
            return;
        };
        let projection = self
            .projected
            .get_or_init(|| fold(self.feeds.set(), self.profile));
        clocks.observe(projection);
    }

    /// Keep the clocks of `old`, the copy this one replaces after another owner changed the
    /// files, and look at the room as it is: the deadlock clock is reset only by the room
    /// getting out of the condition, never by reading the files again.
    pub(super) fn inherit_approval_clocks(&mut self, old: &mut Self) {
        if let Some(clocks) = old.clocks.take() {
            self.clocks = Some(clocks);
            self.observe_approvals();
        }
    }

    /// This host's own switch for the approval fallback: missing means off.
    #[must_use]
    pub fn fallback_local(&self) -> bool {
        self.fallback
    }

    /// Write this host's own switch for the approval fallback into `local.json`, durable.
    ///
    /// # Errors
    ///
    /// Another owner changed the room, or the file cannot be written.
    pub(super) fn set_fallback_local(&mut self, on: bool) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        let local = read_local(&self.room_dir)?;
        let body = serde_json::to_string(&LocalState {
            session: local.session,
            version: local.version,
            fallback: on,
        })
        .map_err(|error| StoreError::Write(error.to_string()))?;
        write_atomically(&self.room_dir.join(LOCAL_FILE), "local", &body)
            .map_err(StoreError::Write)?;
        sync_dir(&self.room_dir)?;
        self.fallback = on;
        Ok(())
    }

    /// Whether the room has been stuck here, unbroken, long enough at `now`.
    #[must_use]
    pub fn deadlock_eligible_at(&self, now: Instant) -> bool {
        self.clocks
            .as_ref()
            .is_some_and(|clocks| clocks.deadlock().eligible_at(now))
    }

    /// How long the room has been stuck here at `now`; `None` while it is not.
    #[must_use]
    pub fn deadlock_held(&self, now: Instant) -> Option<std::time::Duration> {
        self.clocks
            .as_ref()
            .and_then(|clocks| clocks.deadlock().held(now))
    }

    /// The next instant the deadlock rule changes by itself, for scheduling a refresh.
    #[must_use]
    pub fn approval_boundary(&self) -> Option<Instant> {
        self.clocks.as_ref().and_then(ApprovalClocks::next_boundary)
    }

    /// An owned copy of [`Self::projected`].
    #[must_use]
    pub fn projection(&self) -> Projection {
        self.projected().clone()
    }

    /// Whether no other owner changed the room's files since this store read them. A store
    /// that is not current is out of date: open the room again before reading it.
    ///
    /// # Errors
    ///
    /// The room's directory cannot be listed.
    pub fn is_current(&self) -> Result<bool, StoreError> {
        Ok(fingerprint(&self.room_dir)? == self.fingerprint)
    }

    /// Take the room lock and confirm that nobody else changed the files since this store
    /// read them.
    fn begin(&self) -> Result<LockGuard, StoreError> {
        let guard = lock(&self.room_dir.join(ROOM_LOCK))?;
        if fingerprint(&self.room_dir)? != self.fingerprint {
            return Err(StoreError::Stale);
        }
        Ok(guard)
    }

    /// Store a page or a proof: every entry as [`Self::ingest`] would, in the order given, but
    /// with the writes made together. The entries are classified first and nothing is made
    /// durable before they all were; then each touched feed file is appended once and synced
    /// once, the directory once, and the room's files are listed once.
    ///
    /// The guarantee of [`Self::ingest`] holds entry by entry: nothing is acknowledged before it
    /// is durable, and an entry is never durable before its causes. A file takes the entries
    /// whose causes are on disk already or earlier in the same file, in one write, and the
    /// files with entries that wait for another file's are written in later rounds. A crash
    /// leaves a prefix of every file, and what the closure check needs is there.
    ///
    /// # Errors
    ///
    /// Those of [`Self::ingest`]. An entry that is refused ends the batch: the ones before it
    /// are made durable first and stay stored.
    pub fn ingest_batch(&mut self, entries: &[VerifiedEntry]) -> Result<Batch, StoreError> {
        let _guard = self.begin()?;
        self.journal = Some(Journal::default());
        let mut batch = Batch::default();
        let mut refused = None;
        for entry in entries {
            match self.offer(entry.clone()) {
                Ok(delta) => {
                    batch.stored.extend(delta.stored);
                    if delta.arrival == Arrival::Pending {
                        batch.parked += 1;
                    }
                }
                Err(error) => {
                    refused = Some(error);
                    break;
                }
            }
        }
        if let Err(error) = self.flush_journal() {
            // Memory is ahead of the disk: no later call may trust it.
            self.fingerprint = Fingerprint(Vec::new());
            return Err(error);
        }
        self.fingerprint = fingerprint(&self.room_dir)?;
        match refused {
            Some(error) => Err(error),
            None => Ok(batch),
        }
    }

    /// Make the queued writes durable: pending files, then the appends in rounds, then the
    /// removal of the pending files that were promoted.
    fn flush_journal(&mut self) -> Result<(), StoreError> {
        let Some(journal) = self.journal.take() else {
            return Ok(());
        };
        let pending_dir = self.room_dir.join(PENDING_DIR);
        for entry in &journal.parks {
            let body = std::str::from_utf8(entry.bytes())
                .map_err(|_| StoreError::Write("an entry is not UTF-8".to_owned()))?;
            write_atomically(
                &pending_dir.join(format!("{}.json", entry.hash())),
                "pending",
                body,
            )
            .map_err(StoreError::Write)?;
        }
        if !journal.parks.is_empty() {
            sync_dir(&pending_dir)?;
        }

        let mut waiting = journal.appends;
        let mut unflushed: BTreeSet<EntryHash> = waiting.iter().map(|op| op.hash).collect();
        while !waiting.is_empty() {
            // One round: for each file the longest run of its entries whose causes are durable
            // or in the same run. A file with an entry that waits is closed for the round, so
            // its later entries never overtake it.
            type FileKey = (PathBuf, String);
            let mut run: BTreeMap<FileKey, Vec<u8>> = BTreeMap::new();
            let mut in_round: BTreeMap<EntryHash, FileKey> = BTreeMap::new();
            let mut closed: BTreeSet<FileKey> = BTreeSet::new();
            let mut rest = Vec::new();
            for op in waiting {
                let file = (op.dir.clone(), op.name.clone());
                let ready = !closed.contains(&file)
                    && op.causes.iter().all(|cause| {
                        !unflushed.contains(cause) || in_round.get(cause) == Some(&file)
                    });
                if ready {
                    run.entry(file.clone())
                        .or_default()
                        .extend_from_slice(&op.line);
                    in_round.insert(op.hash, file);
                } else {
                    closed.insert(file);
                    rest.push(op);
                }
            }
            if run.is_empty() {
                return Err(StoreError::Write(
                    "a stored entry waits for a cause that is never written".to_owned(),
                ));
            }
            let mut fresh_dirs: BTreeSet<PathBuf> = BTreeSet::new();
            for ((dir, name), bytes) in &run {
                if append_unsynced(dir, name, bytes)? {
                    fresh_dirs.insert(dir.clone());
                }
            }
            for dir in &fresh_dirs {
                sync_dir(dir)?;
            }
            for hash in in_round.keys() {
                unflushed.remove(hash);
            }
            waiting = rest;
        }

        for hash in &journal.unparks {
            match std::fs::remove_file(pending_dir.join(format!("{hash}.json"))) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(io("removing a pending entry")(error)),
            }
        }
        if !journal.unparks.is_empty() {
            sync_dir(&pending_dir)?;
        }
        Ok(())
    }

    /// Store `entry`, whoever wrote it. The author's current membership is not a condition
    /// here: the fold judges every stored entry, and a departed author's history is kept.
    ///
    /// The entry is stored, held as fork evidence, or parked until its causes arrive; a
    /// repeat changes nothing. Entries that were waiting for it are promoted in the same call.
    /// Everything is on disk when this returns `Ok`.
    ///
    /// # Errors
    ///
    /// The entry is of another room or version, its chain contradicts what is held, a storage
    /// bound is reached (authority entries and their dependencies keep a reserve), another
    /// owner changed the room, or a file cannot be written.
    pub fn ingest(&mut self, entry: VerifiedEntry) -> Result<Delta, StoreError> {
        let _guard = self.begin()?;
        // A failure after a write leaves the fingerprint behind the files: the next call says
        // `Stale` and the room is opened again from what is on disk.
        let delta = self.offer(entry)?;
        self.fingerprint = fingerprint(&self.room_dir)?;
        Ok(delta)
    }

    /// Write `draft` as the next entry of this host's own feed, signed by `signer`.
    ///
    /// The entry is judged against this copy of the record first (AD-2802: the host that acts
    /// checks the action against its own copy), so a creator-target removal, a creator leave,
    /// a non-creator's invite or any other entry the fold would void is refused and nothing is
    /// written.
    ///
    /// # Errors
    ///
    /// `signer` is not the room's creator or a current member; the entry would be void; it
    /// cannot be built, signed or stored (see [`Self::ingest`]).
    pub fn append_local(
        &mut self,
        signer: &AgentSigner,
        draft: Draft,
    ) -> Result<VerifiedEntry, StoreError> {
        let _guard = self.begin()?;
        let author = signer.identity().peer_id.clone();
        // The founder writes its own feed while its membership stands. After a `succession`, or
        // a `leave` of an archived room, only a join it is invited to again gives it a feed.
        let (membership, join) =
            if author == self.genesis.entry().author && self.projected().creator_feed_open() {
                (*self.room.as_hash(), None)
            } else {
                let member = self
                    .projected()
                    .current_member(&author)
                    .ok_or(StoreError::NotMember)?;
                let join = member.joined.ok_or(StoreError::NotMember)?;
                (*join.as_hash(), Some(join))
            };
        let key = FeedKey {
            author: author.clone(),
            membership,
        };
        let (seq, prev) = self.feeds.next_of(&key);
        let departed: BTreeSet<FeedKey> = self
            .projected()
            .members()
            .iter()
            .filter(|member| !member.holds_place)
            .filter_map(|member| {
                member
                    .joined
                    .map(|join| FeedKey::member(member.peer.clone(), &join))
            })
            .collect();
        let deps = self
            .feeds
            .deps_for(&key, if seq == 0 { join } else { None }, &departed);
        let signed = sign_entry(
            signer,
            UnsignedEntry {
                v: self.profile.version(),
                room: Some(self.room),
                author,
                membership: Some(membership),
                seq,
                prev,
                deps,
                actor: draft.actor,
                at_ms: draft.at_ms,
                kind: draft.kind,
                body: draft.body,
            },
        )?;
        let entry = verify_entry(signed.as_bytes())?;
        let hash = entry.hash();
        let added = self
            .feeds
            .set_mut()
            .insert(entry.clone())
            .map_err(|_| StoreError::OutsideRoom)?;
        let status = fold(self.feeds.set(), self.profile).status(&hash);
        if added {
            self.feeds.set_mut().remove(&hash);
        }
        match status {
            Some(EntryStatus::Valid) => {}
            Some(EntryStatus::Void(found)) => return Err(StoreError::Refused(found.reason)),
            None => {
                return Err(StoreError::BadChain(
                    "a cause of the new entry is not stored",
                ));
            }
        }
        self.offer(entry.clone())?;
        self.fingerprint = fingerprint(&self.room_dir)?;
        Ok(entry)
    }

    /// Keep `heads` as a head statement of its attester, ranked by the positions it names and
    /// never by its clock (see [`VerifiedSet::insert_heads`]). `true` when it was kept.
    /// Durable when this returns.
    ///
    /// # Errors
    ///
    /// The statement is of another room, its attester is not the creator or named by a stored
    /// join, the statements would pass their bound, or the file cannot be written.
    pub fn record_heads(&mut self, heads: VerifiedHeads) -> Result<bool, StoreError> {
        let _guard = self.begin()?;
        if *heads.room() != self.room {
            return Err(StoreError::OutsideRoom);
        }
        if !self.feeds.knows(heads.attester()) {
            return Err(StoreError::NotMember);
        }
        let attester = heads.attester().clone();
        let Some(kept) = self
            .feeds
            .set()
            .heads_after(&heads)
            .map_err(|_| StoreError::OutsideRoom)?
        else {
            return Ok(false);
        };
        // A statement that changes nothing the fold reads (it names positions this copy does
        // not hold yet, which only sync needs) is kept in memory: the file is not rewritten
        // and the cached fold stays.
        let reads_change = self.feeds.set().attested_tips(kept.as_slice())
            != self
                .feeds
                .set()
                .attested_tips(self.feeds.set().heads_of(&attester));
        if !reads_change {
            self.feeds.set_mut().set_heads(attester, kept);
            return Ok(true);
        }
        let mut all: Vec<&VerifiedHeads> = self
            .feeds
            .set()
            .heads()
            .filter(|held| *held.attester() != attester)
            .collect();
        all.extend(kept.iter());
        all.sort_by(|a, b| (a.attester(), a.hash()).cmp(&(b.attester(), b.hash())));
        let mut text = String::new();
        for statement in all {
            let line = std::str::from_utf8(statement.bytes())
                .map_err(|_| StoreError::Write("a head statement is not UTF-8".to_owned()))?;
            text.push_str(line);
            text.push('\n');
        }
        if text.len() as u64 > MAX_HEADS_FILE {
            return Err(StoreError::Quota("head statements"));
        }
        write_atomically(&self.room_dir.join(HEADS_FILE), "heads", &text)
            .map_err(StoreError::Write)?;
        sync_dir(&self.room_dir)?;
        self.projected = OnceLock::new();
        self.feeds.set_mut().set_heads(attester, kept);
        self.fingerprint = fingerprint(&self.room_dir)?;
        Ok(true)
    }

    /// Classify, store or park one entry, then promote what it completed. No lock, no
    /// fingerprint: the callers hold the room lock.
    fn offer(&mut self, entry: VerifiedEntry) -> Result<Delta, StoreError> {
        self.feeds.check(&entry)?;
        let mut delta = Delta {
            arrival: Arrival::Repeat,
            stored: Vec::new(),
        };
        if self.feeds.is_pending(&entry.hash()) {
            return Ok(delta);
        }
        match self.feeds.classify(&entry)? {
            Verdict::Repeat => return Ok(delta),
            Verdict::Wait => {
                self.feeds.admit_pending(&entry)?;
                self.park_file(&entry)?;
                self.feeds.park(entry);
                delta.arrival = Arrival::Pending;
                return Ok(delta);
            }
            Verdict::Place(place) => {
                self.feeds.admit(&entry)?;
                self.persist(&entry, place)?;
                delta.arrival = match place {
                    Place::Main => Arrival::Stored,
                    Place::Fork => Arrival::Forked,
                };
                delta.stored.push(entry.hash());
                // Only a changed stored set makes the cached fold out of date: a repeat, and
                // an entry that waits, change nothing the fold sees.
                self.projected = OnceLock::new();
                let watch = may_change_waits(entry.entry().kind, place == Place::Fork);
                self.feeds.commit(entry, place)?;
                if watch {
                    self.observe_approvals();
                }
            }
        }
        self.promote(&mut delta)?;
        Ok(delta)
    }

    /// Store every pending entry whose causes are stored now, lowest hash first, until none
    /// is left. An entry that no longer fits stays pending; one whose chain contradicts a
    /// stored cause can never be stored and is dropped.
    fn promote(&mut self, delta: &mut Delta) -> Result<(), StoreError> {
        loop {
            let mut progressed = false;
            for hash in self.feeds.pending_hashes() {
                let Some(entry) = self.feeds.pending_entry(&hash).cloned() else {
                    continue;
                };
                match self.feeds.classify(&entry) {
                    Ok(Verdict::Wait) => continue,
                    Ok(Verdict::Place(place)) => {
                        match self.feeds.admit(&entry) {
                            Ok(()) => {}
                            Err(StoreError::Quota(_)) => continue,
                            Err(other) => return Err(other),
                        }
                        self.persist(&entry, place)?;
                        self.unpark_file(&hash)?;
                        self.feeds.unpark(&hash);
                        delta.stored.push(hash);
                        self.projected = OnceLock::new();
                        let watch = may_change_waits(entry.entry().kind, place == Place::Fork);
                        self.feeds.commit(entry, place)?;
                        if watch {
                            self.observe_approvals();
                        }
                    }
                    Ok(Verdict::Repeat) | Err(StoreError::BadChain(_)) => {
                        self.unpark_file(&hash)?;
                        self.feeds.unpark(&hash);
                    }
                    Err(other) => return Err(other),
                }
                progressed = true;
                break;
            }
            if !progressed {
                return Ok(());
            }
        }
    }

    /// Append `entry` to its chain file or to the fork file, durable; in a batch, queued.
    fn persist(&mut self, entry: &VerifiedEntry, place: Place) -> Result<(), StoreError> {
        let mut line = entry.bytes().to_vec();
        line.push(b'\n');
        let (dir, name) = match place {
            Place::Main => (self.room_dir.join(FEEDS_DIR), entry.feed_key().file_name()),
            Place::Fork => (self.room_dir.clone(), FORKS_FILE.to_owned()),
        };
        if let Some(journal) = &mut self.journal {
            let head = entry.entry();
            journal.appends.push(Append {
                dir,
                name,
                line,
                hash: entry.hash(),
                causes: head.prev.iter().chain(head.deps.iter()).copied().collect(),
            });
            return Ok(());
        }
        append_to(&dir, &name, &line)
    }

    fn park_file(&mut self, entry: &VerifiedEntry) -> Result<(), StoreError> {
        if let Some(journal) = &mut self.journal {
            journal.parks.push(entry.clone());
            return Ok(());
        }
        let dir = self.room_dir.join(PENDING_DIR);
        let body = std::str::from_utf8(entry.bytes())
            .map_err(|_| StoreError::Write("an entry is not UTF-8".to_owned()))?;
        write_atomically(&dir.join(format!("{}.json", entry.hash())), "pending", body)
            .map_err(StoreError::Write)?;
        sync_dir(&dir)
    }

    fn unpark_file(&mut self, hash: &EntryHash) -> Result<(), StoreError> {
        if let Some(journal) = &mut self.journal {
            // A file that was never written needs no removal.
            match journal.parks.iter().position(|held| held.hash() == *hash) {
                Some(at) => {
                    journal.parks.remove(at);
                }
                None => journal.unparks.push(*hash),
            }
            return Ok(());
        }
        let dir = self.room_dir.join(PENDING_DIR);
        match std::fs::remove_file(dir.join(format!("{hash}.json"))) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io("removing a pending entry")(error)),
        }
        sync_dir(&dir)
    }
}

/// Append one line to `dir/name` and make it durable. A file that did not exist is made
/// reachable by syncing its directory.
fn append_to(dir: &Path, name: &str, line: &[u8]) -> Result<(), StoreError> {
    let path = dir.join(name);
    let fresh = len_opt(&path)?.is_none();
    let mut file = open_private(&path, true, true)?;
    file.seek(SeekFrom::End(0))
        .map_err(io("seeking to the end of a feed"))?;
    file.write_all(line).map_err(io("appending to a feed"))?;
    sync_file(&file, "syncing a feed")?;
    if fresh {
        sync_dir(dir)?;
    }
    Ok(())
}

/// Append `bytes` to `dir/name` and sync the file; `true` when the file is new, so its
/// directory still has to be synced.
fn append_unsynced(dir: &Path, name: &str, bytes: &[u8]) -> Result<bool, StoreError> {
    let path = dir.join(name);
    let fresh = len_opt(&path)?.is_none();
    let mut file = open_private(&path, true, true)?;
    file.seek(SeekFrom::End(0))
        .map_err(io("seeking to the end of a feed"))?;
    file.write_all(bytes).map_err(io("appending to a feed"))?;
    sync_file(&file, "syncing a feed")?;
    Ok(fresh)
}

/// The binding a released copy holds in place of a session: no session has this name, so a copy
/// bound to it is bound to nobody.
fn released_session(room: &RoomId) -> String {
    format!("released:{}", room.to_hex())
}

fn remove_stale(staging: &Path) -> Result<(), StoreError> {
    match std::fs::symlink_metadata(staging) {
        Ok(meta) if meta.is_dir() => {
            std::fs::remove_dir_all(staging).map_err(io("removing a stale staging directory"))
        }
        Ok(_) => std::fs::remove_file(staging).map_err(io("removing a stale staging file")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io("reading directory metadata")(error)),
    }
}

/// Build the whole room under `staging`, durable, before it is renamed into place.
fn stage(staging: &Path, session: &str, genesis: &VerifiedEntry) -> Result<(), StoreError> {
    create_private_dir(staging)?;
    let feeds = staging.join(FEEDS_DIR);
    create_private_dir(&feeds)?;
    create_private_dir(&staging.join(PENDING_DIR))?;

    let feed = feeds.join(genesis.feed_key().file_name());
    let mut line = genesis.bytes().to_vec();
    line.push(b'\n');
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&feed)
        .map_err(io("creating the creator feed"))?;
    file.write_all(&line).map_err(io("writing the genesis"))?;
    file.sync_all().map_err(io("syncing the creator feed"))?;
    let meta = file.metadata().map_err(io("reading file metadata"))?;
    judge(&feed, &meta, false)?;

    open_private(&staging.join(ROOM_LOCK), true, true)?;
    let local = LocalState {
        session: session.to_owned(),
        version: genesis.entry().v,
        fallback: false,
    };
    let body =
        serde_json::to_string(&local).map_err(|error| StoreError::Write(error.to_string()))?;
    write_atomically(&staging.join(LOCAL_FILE), "local", &body).map_err(StoreError::Write)?;
    sync_dir(&feeds)?;
    sync_dir(staging)
}

/// The feed files of a room, by key. A name that is not a feed's, a link or a loose mode is
/// refused: the store holds nothing else there.
fn list_feeds(feeds_dir: &Path) -> Result<Vec<(FeedKey, String)>, StoreError> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(feeds_dir).map_err(io("listing the feeds"))? {
        let entry = entry.map_err(io("listing the feeds"))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| corrupt("feeds", 0, "a file name is not UTF-8"))?;
        let meta = entry.metadata().map_err(io("reading file metadata"))?;
        judge(&entry.path(), &meta, false)?;
        let key = FeedKey::parse_file_name(&name)
            .ok_or_else(|| corrupt(&name, 0, "not a feed file name"))?;
        files.push((key, name));
    }
    files.sort();
    Ok(files)
}

/// The room's running totals while its files are read.
#[derive(Default)]
struct Totals {
    entries: u64,
    bytes: u64,
}

/// Verify the entry lines of one file and hand each to `accept` with its line number. A final
/// line without its line feed is a torn append and is cut off; every other defect is an error
/// and changes nothing.
fn read_lines(
    path: &Path,
    name: &str,
    max_len: u64,
    totals: &mut Totals,
    limits: &Limits,
    mut accept: impl FnMut(VerifiedEntry, usize) -> Result<(), &'static str>,
) -> Result<(), StoreError> {
    let file = open_private(path, true, false)?;
    let len = file.metadata().map_err(io("reading file metadata"))?.len();
    totals.bytes = totals.bytes.saturating_add(len);
    if len > max_len || totals.bytes > limits.room_bytes {
        return Err(corrupt(name, 0, "above its size bound"));
    }

    let mut number = 0usize;
    let mut good_len = 0u64;
    let mut torn = false;
    let mut reader = BufReader::new(&file);
    let limit = MAX_ENTRY_BYTES as u64 + 1;
    loop {
        let mut line = Vec::new();
        let read = reader
            .by_ref()
            .take(limit)
            .read_until(b'\n', &mut line)
            .map_err(io("reading a feed"))?;
        if read == 0 {
            break;
        }
        number += 1;
        if line.last() != Some(&b'\n') {
            if read as u64 == limit {
                return Err(corrupt(name, number, "a line above the entry bound"));
            }
            torn = true;
            break;
        }
        line.pop();
        let entry =
            verify_entry(&line).map_err(|error| corrupt(name, number, error.to_string()))?;
        accept(entry, number).map_err(|reason| corrupt(name, number, reason))?;
        good_len += read as u64;
        totals.entries += 1;
        if totals.entries > limits.room_entries {
            return Err(corrupt(name, number, "above the room's entry bound"));
        }
    }
    drop(reader);
    if torn {
        file.set_len(good_len)
            .map_err(io("cutting a torn final line"))?;
        file.sync_all().map_err(io("syncing a feed"))?;
    }
    Ok(())
}

/// Read one chain file: every entry of `key`, each linked to the one before it.
fn read_feed(
    feeds_dir: &Path,
    key: &FeedKey,
    room: &RoomId,
    limits: &Limits,
    totals: &mut Totals,
    version: &mut Option<u16>,
) -> Result<Vec<VerifiedEntry>, StoreError> {
    let name = key.file_name();
    let mut entries: Vec<VerifiedEntry> = Vec::new();
    let mut previous: Option<(EntryHash, u64)> = None;
    read_lines(
        &feeds_dir.join(&name),
        &name,
        limits.feed_bytes,
        totals,
        limits,
        |entry, _| {
            link(room, key, version, previous, &entry)?;
            previous = Some((entry.hash(), entry.entry().seq));
            entries.push(entry);
            Ok(())
        },
    )?;
    Ok(entries)
}

/// The rules a chain file adds to a verified entry: its place, its chain, its room and version.
fn link(
    room: &RoomId,
    key: &FeedKey,
    version: &mut Option<u16>,
    previous: Option<(EntryHash, u64)>,
    entry: &VerifiedEntry,
) -> Result<(), &'static str> {
    let body = entry.entry();
    if entry.feed_key() != *key {
        return Err("the entry belongs to another feed");
    }
    if entry.room_id() != *room {
        return Err("the entry belongs to another room");
    }
    if version.is_some_and(|held| held != body.v) {
        return Err("the entry is outside the room's version");
    }
    let index = previous.map_or(0, |(_, seq)| seq + 1);
    if body.seq != index {
        return Err("the sequence number does not follow the feed");
    }
    if body.prev != previous.map(|(hash, _)| hash) {
        return Err("the entry does not chain to its predecessor");
    }
    let creator_start = key.membership == *room.as_hash() && index == 0;
    if creator_start != (body.kind == Kind::Genesis) {
        return Err("genesis is the first entry of the creator feed and only there");
    }
    *version = Some(body.v);
    Ok(())
}

/// Read the pending area. A temporary file of an interrupted write was never acknowledged and
/// is removed; a pending entry that was stored in the meantime (a crash between the two
/// steps of a promotion) is removed too; every other defect closes the room.
fn load_pending(
    dir: &Path,
    feeds: &mut Feeds,
    room: &RoomId,
    profile: Profile,
) -> Result<(), StoreError> {
    let mut found: Vec<VerifiedEntry> = Vec::new();
    for item in std::fs::read_dir(dir).map_err(io("listing the pending area"))? {
        let item = item.map_err(io("listing the pending area"))?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| corrupt("pending", 0, "a file name is not UTF-8"))?;
        let path = item.path();
        let meta = item.metadata().map_err(io("reading file metadata"))?;
        judge(&path, &meta, false)?;
        if name.starts_with("pending") && name.ends_with(".tmp") {
            std::fs::remove_file(&path).map_err(io("removing an interrupted write"))?;
            continue;
        }
        let hash = name
            .strip_suffix(".json")
            .and_then(|stem| EntryHash::parse(stem).ok())
            .ok_or_else(|| corrupt(&name, 0, "not a pending entry name"))?;
        let bytes = read_private(&path, MAX_ENTRY_BYTES as u64)?;
        let entry = verify_entry(&bytes).map_err(|error| corrupt(&name, 0, error.to_string()))?;
        if entry.hash() != hash {
            return Err(corrupt(&name, 0, "the name is not the entry's hash"));
        }
        if entry.room_id() != *room || entry.entry().v != profile.version() {
            return Err(corrupt(
                &name,
                0,
                "the entry belongs to another room or version",
            ));
        }
        if feeds.holds(&hash) {
            std::fs::remove_file(&path).map_err(io("removing a stored pending entry"))?;
            continue;
        }
        found.push(entry);
    }
    found.sort_by_key(VerifiedEntry::hash);
    for entry in found {
        feeds.park(entry);
    }
    if feeds.pending_over_bounds() {
        return Err(corrupt("pending", 0, "above the pending area's bounds"));
    }
    sync_dir(dir)
}

/// Read the kept head statements. Their attesters must be the creator or named by a stored
/// join, as when they were written.
fn load_heads(room_dir: &Path, feeds: &mut Feeds, room: &RoomId) -> Result<(), StoreError> {
    let path = room_dir.join(HEADS_FILE);
    if len_opt(&path)?.is_none() {
        return Ok(());
    }
    let bytes = read_private(&path, MAX_HEADS_FILE)?;
    for (index, line) in bytes.split(|byte| *byte == b'\n').enumerate() {
        if line.is_empty() {
            continue;
        }
        let number = index + 1;
        let heads =
            verify_heads(line).map_err(|error| corrupt(HEADS_FILE, number, error.to_string()))?;
        if heads.room() != room {
            return Err(corrupt(HEADS_FILE, number, "a statement of another room"));
        }
        // Written when its attester was a member by the fold; the fold may have changed since
        // (a join a withdrawal voided). The statement then counts for nothing and is dropped.
        if !feeds.knows(heads.attester()) {
            continue;
        }
        feeds
            .set_mut()
            .insert_heads(heads)
            .map_err(|error| corrupt(HEADS_FILE, number, error.to_string()))?;
    }
    Ok(())
}
