//! The on-disk room store (AD-2812, ADR-28-1-07): `<data_dir>/shared-rooms/<room-id>/`.
//!
//! ```text
//! shared-rooms/.bindings.lock          binding lock (data-dir wide)
//! shared-rooms/<room-id>/local.json    bound session, protocol version
//! shared-rooms/<room-id>/room.lock     per-room lock
//! shared-rooms/<room-id>/feeds/<peer-id>.<membership>.jsonl
//! shared-rooms/<room-id>/pending/
//! ```
//!
//! Directories are `0700` and files `0600`, owned by this user, and judged without following a
//! link: a wrong mode, a foreign owner or a symbolic link is refused, never repaired. A room
//! appears all at once: it is staged in `.staging`, synced, renamed into place and the parent
//! synced, so the binding to its session is durable when [`RoomStore::create`] returns.
//!
//! [`RoomStore::open_verified`] rebuilds the room from its feed files and verifies every entry
//! and every chain link. Only a final line without its line feed (a torn append, never
//! acknowledged) is dropped, under the room lock. Anything else wrong closes the room with an
//! error and leaves every byte as it was.

use std::collections::BTreeMap;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use thiserror::Error;

use super::binding::{BINDING_LOCK, LOCAL_FILE, LocalState, check_session, lock, read_local, scan};
use super::object::{EntryHash, FeedKey, RoomId, VerifiedEntry, verify_entry};
use super::profile::{
    Kind, MAX_ENTRY_BYTES, MAX_FEED_BYTES, MAX_ROOM_BYTES, MAX_ROOM_ENTRIES, Profile,
};
use crate::adapters::peer_authority::write_atomically;

pub(super) const ROOMS_DIR: &str = "shared-rooms";
const FEEDS_DIR: &str = "feeds";
const PENDING_DIR: &str = "pending";
const ROOM_LOCK: &str = "room.lock";
const STAGING: &str = ".staging";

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
    #[error("room {0} is not in this data directory")]
    NotFound(RoomId),
    #[error("only a genesis entry creates a room")]
    NotGenesis,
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
fn create_private_dir(path: &Path) -> Result<(), StoreError> {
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

fn sync_dir(path: &Path) -> Result<(), StoreError> {
    File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(io("syncing a directory"))
}

/// A room opened and verified from disk.
#[derive(Debug)]
pub struct RoomStore {
    room: RoomId,
    session: String,
    profile: Profile,
    genesis: VerifiedEntry,
    feeds: BTreeMap<FeedKey, Vec<VerifiedEntry>>,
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
        let room = genesis.room_id();
        let target = rooms.join(room.to_hex());
        if std::fs::symlink_metadata(&target).is_ok() {
            return Err(StoreError::RoomExists(room));
        }
        let staging = rooms.join(STAGING);
        remove_stale(&staging)?;
        stage(&staging, session, genesis)?;
        std::fs::rename(&staging, &target).map_err(io("publishing the room"))?;
        sync_dir(&rooms)?;
        Ok(room)
    }

    /// Open `room` and verify every entry in its feeds.
    ///
    /// # Errors
    ///
    /// The room is missing, unsafe, locked by another owner, or corrupt. Corruption closes the
    /// room and leaves its files unchanged; only a torn final line is dropped.
    pub fn open_verified(data_dir: &Path, room: &RoomId) -> Result<Self, StoreError> {
        let rooms = data_dir.join(ROOMS_DIR);
        let room_dir = rooms.join(room.to_hex());
        if !check_dir_opt(&rooms)? || !check_dir_opt(&room_dir)? {
            return Err(StoreError::NotFound(*room));
        }
        let _room_lock = lock(&room_dir.join(ROOM_LOCK))?;
        let local = read_local(&room_dir)?;
        let feeds_dir = room_dir.join(FEEDS_DIR);
        check_dir(&feeds_dir)?;
        check_dir(&room_dir.join(PENDING_DIR))?;
        let files = list_feeds(&feeds_dir)?;
        let creator = files
            .iter()
            .filter(|(key, _)| key.membership == *room.as_hash())
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        let [creator] = creator.as_slice() else {
            return Err(corrupt("feeds", 0, "the room has no single creator feed"));
        };

        let mut reader = FeedReader {
            room: *room,
            version: None,
            entries: 0,
            bytes: 0,
        };
        let mut feeds = BTreeMap::new();
        feeds.insert(
            creator.clone(),
            reader.read(creator, &feeds_dir.join(creator.file_name()))?,
        );
        let genesis = feeds
            .get(creator)
            .and_then(|entries| entries.first())
            .filter(|first| first.entry().kind == Kind::Genesis)
            .cloned()
            .ok_or_else(|| corrupt(&creator.file_name(), 1, "no genesis in the creator feed"))?;
        for (key, name) in &files {
            if key != creator {
                feeds.insert(key.clone(), reader.read(key, &feeds_dir.join(name))?);
            }
        }
        let profile = Profile::for_genesis(genesis.entry().v)
            .map_err(|error| corrupt("genesis", 1, error.to_string()))?;
        if local.version != profile.version() {
            return Err(corrupt(
                LOCAL_FILE,
                0,
                "the version differs from the genesis",
            ));
        }
        Ok(Self {
            room: *room,
            session: local.session,
            profile,
            genesis,
            feeds,
        })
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

    /// Every feed, each in sequence order.
    #[must_use]
    pub fn feeds(&self) -> &BTreeMap<FeedKey, Vec<VerifiedEntry>> {
        &self.feeds
    }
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

/// Reads feeds one after the other, carrying the room's totals and its version.
struct FeedReader {
    room: RoomId,
    version: Option<u16>,
    entries: u64,
    bytes: u64,
}

impl FeedReader {
    /// Verify one feed file and return its entries. A final line without a line feed is a torn
    /// append and is cut off; every other defect is an error and changes nothing.
    fn read(&mut self, key: &FeedKey, path: &Path) -> Result<Vec<VerifiedEntry>, StoreError> {
        let name = key.file_name();
        let file = open_private(path, true, false)?;
        let len = file.metadata().map_err(io("reading file metadata"))?.len();
        self.bytes = self.bytes.saturating_add(len);
        if len > MAX_FEED_BYTES || self.bytes > MAX_ROOM_BYTES {
            return Err(corrupt(&name, 0, "above its size bound"));
        }

        let mut entries: Vec<VerifiedEntry> = Vec::new();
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
            let number = entries.len() + 1;
            if line.last() != Some(&b'\n') {
                if read as u64 == limit {
                    return Err(corrupt(&name, number, "a line above the entry bound"));
                }
                torn = true;
                break;
            }
            line.pop();
            let entry =
                verify_entry(&line).map_err(|error| corrupt(&name, number, error.to_string()))?;
            self.link(key, entries.last(), &entry)
                .map_err(|reason| corrupt(&name, number, reason))?;
            self.version = Some(entry.entry().v);
            entries.push(entry);
            good_len += read as u64;
            self.entries += 1;
            if self.entries > MAX_ROOM_ENTRIES {
                return Err(corrupt(&name, number, "above the room's entry bound"));
            }
        }
        drop(reader);
        if torn {
            file.set_len(good_len)
                .map_err(io("cutting a torn final line"))?;
            file.sync_all().map_err(io("syncing a feed"))?;
        }
        Ok(entries)
    }

    /// The rules a feed adds to a verified entry: its place, its chain, its room and version.
    fn link(
        &self,
        key: &FeedKey,
        previous: Option<&VerifiedEntry>,
        entry: &VerifiedEntry,
    ) -> Result<(), &'static str> {
        let body = entry.entry();
        if entry.feed_key() != *key {
            return Err("the entry belongs to another feed");
        }
        if entry.room_id() != self.room {
            return Err("the entry belongs to another room");
        }
        if self.version.is_some_and(|version| version != body.v) {
            return Err("the entry is outside the room's version");
        }
        let index = previous.map_or(0, |last| last.entry().seq + 1);
        if body.seq != index {
            return Err("the sequence number does not follow the feed");
        }
        let expected_prev: Option<EntryHash> = previous.map(VerifiedEntry::hash);
        if body.prev != expected_prev {
            return Err("the entry does not chain to its predecessor");
        }
        let creator_start = key.membership == *self.room.as_hash() && index == 0;
        if creator_start != (body.kind == Kind::Genesis) {
            return Err("genesis is the first entry of the creator feed and only there");
        }
        Ok(())
    }
}
