//! The bodies of contributions (AD-2810, ADR-28-3-02; Story 28.3, I6): where a product's bytes
//! live, who may read them from this host, and how they arrive from the host that made them.
//!
//! A contribution's marker is in the record; its body is not. The producing host keeps the body
//! under `shared-rooms/<room>/bodies/<hash>` and serves it to a current member for exactly the
//! `content_hash` of a contribution **this host's agent posted in that room**: the request
//! names a hash, never a path, so a removed key, an unposted hash and a hash of another room
//! all end at the same refusal without a file being opened. Each serve is one line of the local
//! `served.jsonl`; the line never enters the record.
//!
//! A reader fetches the body from the producer in chunks of at most [`MAX_CHUNK_BYTES`]. The
//! chunks are frames the producer sends the reader (as pages of history are), accepted only for
//! a fetch the reader began, from the producer the marker names, in order and within the size the
//! marker declares. They are written to a private temporary file, never held in memory; the
//! total size and the SHA-256 are verified before the file takes the name of its hash, and any
//! failure deletes the temporary file. A body that is not under its hash name is not readable.
//!
//! # What is bounded
//!
//! - Memory: one chunk at a time on either side; a body is never held whole while it moves.
//! - Time: a fetch gives up at [`FETCH_DEADLINE`]; a chunk send waits [`super::link::SEND_WAIT`].
//! - Work: at most [`MAX_FETCHES_IN_FLIGHT`] fetches begun here at once and
//!   [`MAX_SERVES_IN_FLIGHT`] bodies going out, one per (room, requester); finished-and-failed
//!   fetches are remembered for the screens, at most [`MAX_TRACKED_FETCHES`] of them.
//! - Disk: the temporary files of the running fetches (each at most the declared size, itself at
//!   most [`MAX_PRODUCT_BYTES`]); the fetched bodies of a room, kept under [`BODY_QUOTA_BYTES`]
//!   by deleting the oldest (they can be fetched again), never one this host posted; the serve
//!   log, cut to its newer half beyond [`MAX_SERVED_LOG_BYTES`].

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::watch;

use super::link::{RoomLink, refusal_of};
use super::local::{RoomHost, RoomRefusal, load_signer};
use super::object::{EntryHash, Hash32, RoomId};
use super::product::{MAX_CHUNK_BYTES, MAX_PRODUCT_BYTES};
use super::store::{ROOMS_DIR, StoreError, check_dir_opt, create_private_dir, judge, open_private};
use super::sync::RoomSync;
use super::view::BodyState;
use super::wire::{LinkRefusal, RoomOp, RoomReply, RoomRequest};
use crate::domain::models::PeerId;

/// The directory of a room's bodies, inside the room's own.
pub const BODIES_DIR: &str = "bodies";
/// The local log of what this host served, inside the room's directory.
pub const SERVED_LOG: &str = "served.jsonl";
/// How long a fetch may take from its start; then it says why and offers a retry.
pub const FETCH_DEADLINE: Duration = Duration::from_secs(20);
/// Fetches this host has running at once, over all rooms.
pub const MAX_FETCHES_IN_FLIGHT: usize = 4;
/// Bodies this host sends at once, over all askers; each asker has one per room.
pub const MAX_SERVES_IN_FLIGHT: usize = 8;
/// Fetches kept in memory, running or ended without a body, for the screens.
pub const MAX_TRACKED_FETCHES: usize = 64;
/// The fetched bodies one room may hold on disk (O-3); the oldest go first.
pub const BODY_QUOTA_BYTES: u64 = 512 * 1024 * 1024;
/// The serve log, in bytes, before its older half is dropped.
pub const MAX_SERVED_LOG_BYTES: u64 = 256 * 1024;
/// A temporary file of a fetch that has not finished.
const TEMP_PREFIX: &str = ".tmp-";

/// Why a body could not be kept, read or served. No variant carries received content.
#[derive(Debug, Error)]
pub enum BodyError {
    #[error("{op}: {source}")]
    Io {
        op: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("a body file is not safe to use: {0}")]
    Unsafe(#[from] StoreError),
    #[error("the body is above the product bound")]
    TooLarge,
    #[error("the body does not match its marker")]
    Mismatch,
}

fn io(op: &'static str) -> impl FnOnce(std::io::Error) -> BodyError {
    move |source| BodyError::Io { op, source }
}

/// A body read for a screen or a model: verified text, cut at a character boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyRead {
    pub text: String,
    /// The body is longer than what was returned.
    pub truncated: bool,
}

/// One chunk of a body going out.
#[derive(Debug, PartialEq, Eq)]
pub struct Chunk {
    pub seq: u32,
    pub last: bool,
    pub bytes: Vec<u8>,
}

// ---------------------------------------------------------------------------------------------
// The files of one room's bodies
// ---------------------------------------------------------------------------------------------

/// The `bodies/` directory of one room and the `served.jsonl` beside it.
pub(super) struct BodyStore {
    room_dir: PathBuf,
}

impl BodyStore {
    pub(super) fn of(data_dir: &Path, room: &RoomId) -> Self {
        Self {
            room_dir: data_dir.join(ROOMS_DIR).join(room.to_hex()),
        }
    }

    fn dir(&self) -> PathBuf {
        self.room_dir.join(BODIES_DIR)
    }

    fn path_of(&self, hash: &Hash32) -> PathBuf {
        self.dir().join(hash.to_hex())
    }

    fn temp_of(&self, hash: &Hash32) -> PathBuf {
        self.dir().join(format!("{TEMP_PREFIX}{}", hash.to_hex()))
    }

    /// The private directory, made when it is missing.
    fn ensure(&self) -> Result<(), BodyError> {
        if !check_dir_opt(&self.room_dir)? {
            return Err(BodyError::Io {
                op: "finding the room",
                source: std::io::ErrorKind::NotFound.into(),
            });
        }
        create_private_dir(&self.dir())?;
        Ok(())
    }

    /// The size of the body held under `hash`, if a private regular file of ours is.
    pub(super) fn held(&self, hash: &Hash32) -> Option<u64> {
        let path = self.path_of(hash);
        let meta = std::fs::symlink_metadata(&path).ok()?;
        judge(&path, &meta, false).ok()?;
        Some(meta.len())
    }

    /// Keep a body this host's agent produced: written to a temporary file, then given the name
    /// of its hash.
    pub(super) fn keep(&self, bytes: &[u8]) -> Result<Hash32, BodyError> {
        if bytes.len() as u64 > MAX_PRODUCT_BYTES {
            return Err(BodyError::TooLarge);
        }
        let hash = Hash32::of(bytes);
        if self.held(&hash) == Some(bytes.len() as u64) {
            return Ok(hash);
        }
        self.ensure()?;
        let mut temp = TempBody::begin(self, hash, bytes.len() as u64)?;
        let mut seq = 0;
        let mut rest = bytes;
        loop {
            let take = rest.len().min(MAX_CHUNK_BYTES);
            let (now, later) = rest.split_at(take);
            temp.push(seq, later.is_empty(), now)?;
            if later.is_empty() {
                break;
            }
            rest = later;
            seq += 1;
        }
        temp.finish(self)?;
        Ok(hash)
    }

    /// Open the body under `hash` for sending; its size must be `size`, which the marker says.
    pub(super) fn stream(&self, hash: &Hash32, size: u64) -> Result<BodyStream, BodyError> {
        if self.held(hash) != Some(size) {
            return Err(BodyError::Mismatch);
        }
        let file = open_private(&self.path_of(hash), false, false)?;
        Ok(BodyStream {
            file,
            size,
            sent: 0,
            seq: 0,
            done: false,
        })
    }

    /// Read at most `max` bytes of the body under `hash`, after hashing all of it: what is read
    /// is the verified body or nothing, and a body that no longer matches its hash is deleted.
    pub(super) fn read(&self, hash: &Hash32, max: usize) -> Result<(Vec<u8>, bool), BodyError> {
        let path = self.path_of(hash);
        let mut file = open_private(&path, false, false)?;
        let size = file.metadata().map_err(io("reading file metadata"))?.len();
        if size > MAX_PRODUCT_BYTES {
            return Err(BodyError::TooLarge);
        }
        let mut digest = Sha256::new();
        let mut head = Vec::with_capacity(max.min(size as usize));
        let mut buffer = vec![0_u8; 64 * 1024];
        loop {
            let got = file.read(&mut buffer).map_err(io("reading a body"))?;
            if got == 0 {
                break;
            }
            digest.update(&buffer[..got]);
            let room = max.saturating_sub(head.len());
            head.extend_from_slice(&buffer[..got.min(room)]);
        }
        if hash_of(digest) != Some(*hash) {
            let _ = std::fs::remove_file(&path);
            return Err(BodyError::Mismatch);
        }
        Ok((head, size > max as u64))
    }

    /// Delete the temporary files no running fetch owns.
    pub(super) fn sweep(&self, running: &HashSet<Hash32>) {
        let Ok(entries) = std::fs::read_dir(self.dir()) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(rest) = name.to_str().and_then(|n| n.strip_prefix(TEMP_PREFIX)) else {
                continue;
            };
            if Hash32::parse(rest).is_ok_and(|hash| running.contains(&hash)) {
                continue;
            }
            let _ = std::fs::remove_file(entry.path());
        }
    }

    /// Keep the fetched bodies within `quota` by deleting the oldest that are not in `keep`.
    pub(super) fn evict(&self, keep: &HashSet<Hash32>, quota: u64) {
        let Ok(entries) = std::fs::read_dir(self.dir()) else {
            return;
        };
        let mut held: Vec<(SystemTime, u64, PathBuf, Option<Hash32>)> = Vec::new();
        let mut total = 0_u64;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with(TEMP_PREFIX) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            total = total.saturating_add(meta.len());
            held.push((
                meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                meta.len(),
                entry.path(),
                Hash32::parse(name).ok(),
            ));
        }
        held.sort_by_key(|(modified, _, path, _)| (*modified, path.clone()));
        for (_, len, path, hash) in held {
            if total <= quota {
                break;
            }
            if hash.is_some_and(|hash| keep.contains(&hash)) {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    }

    /// Append one serve to the local log, keeping its newer half when it grows past its bound.
    pub(super) fn log_serve(
        &self,
        at_ms: i64,
        peer: &PeerId,
        hash: &Hash32,
        size: u64,
    ) -> Result<(), BodyError> {
        let path = self.room_dir.join(SERVED_LOG);
        let mut file = open_append(&path)?;
        let len = file.metadata().map_err(io("reading the serve log"))?.len();
        if len > MAX_SERVED_LOG_BYTES {
            let mut text = Vec::new();
            let mut held = open_private(&path, false, false)?;
            held.read_to_end(&mut text)
                .map_err(io("reading the serve log"))?;
            let half = text.len() / 2;
            let from = text[half..]
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(text.len(), |at| half + at + 1);
            let newer = String::from_utf8_lossy(&text[from..]).into_owned();
            crate::adapters::peer_authority::write_atomically(&path, "served", &newer).map_err(
                |reason| BodyError::Io {
                    op: "cutting the serve log",
                    source: std::io::Error::other(reason),
                },
            )?;
            file = open_append(&path)?;
        }
        let line = serde_json::json!({
            "at_ms": at_ms,
            "peer": peer,
            "hash": hash,
            "size": size,
        });
        writeln!(file, "{line}").map_err(io("writing the serve log"))
    }
}

fn open_append(path: &Path) -> Result<File, BodyError> {
    let file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(io("opening the serve log"))?;
    let meta = file.metadata().map_err(io("reading file metadata"))?;
    judge(path, &meta, false)?;
    Ok(file)
}

fn hash_of(digest: Sha256) -> Option<Hash32> {
    Hash32::parse(&hex::encode(digest.finalize())).ok()
}

/// A body going out, read chunk by chunk; the file is private and was matched to its marker's size
/// when it was opened.
pub struct BodyStream {
    file: File,
    size: u64,
    sent: u64,
    seq: u32,
    done: bool,
}

impl BodyStream {
    /// The size of the whole body.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The next chunk, or `None` after the last. One chunk is in memory, no more. A file that
    /// ends early or holds more than its marker says is an error, never a short body.
    ///
    /// # Errors
    ///
    /// The file could not be read or no longer has the size of the marker.
    pub fn next_chunk(&mut self) -> Result<Option<Chunk>, BodyError> {
        if self.done {
            return Ok(None);
        }
        let take = usize::try_from((self.size - self.sent).min(MAX_CHUNK_BYTES as u64))
            .map_err(|_| BodyError::TooLarge)?;
        let mut bytes = vec![0_u8; take];
        self.file
            .read_exact(&mut bytes)
            .map_err(io("reading a body"))?;
        self.sent += take as u64;
        let last = self.sent == self.size;
        if last {
            let mut probe = [0_u8; 1];
            if self.file.read(&mut probe).map_err(io("reading a body"))? != 0 {
                return Err(BodyError::Mismatch);
            }
            self.done = true;
        }
        let chunk = Chunk {
            seq: self.seq,
            last,
            bytes,
        };
        self.seq += 1;
        Ok(Some(chunk))
    }
}

/// A body arriving: a private temporary file, the running hash and the next chunk expected.
pub(super) struct TempBody {
    file: File,
    path: PathBuf,
    hash: Hash32,
    expected: u64,
    written: u64,
    next: u32,
    digest: Sha256,
}

impl TempBody {
    fn begin(store: &BodyStore, hash: Hash32, expected: u64) -> Result<Self, BodyError> {
        if expected > MAX_PRODUCT_BYTES {
            return Err(BodyError::TooLarge);
        }
        let path = store.temp_of(&hash);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(io("creating a temporary body"))?;
        Ok(Self {
            file,
            path,
            hash,
            expected,
            written: 0,
            next: 0,
            digest: Sha256::new(),
        })
    }

    /// Take chunk `seq`: it must be the next one and must not take the body past its size.
    fn push(&mut self, seq: u32, last: bool, bytes: &[u8]) -> Result<(), BodyError> {
        let total = self.written.saturating_add(bytes.len() as u64);
        if seq != self.next
            || total > self.expected
            || (last && total != self.expected)
            || (!last && total == self.expected && self.expected != 0)
        {
            return Err(BodyError::Mismatch);
        }
        self.file
            .write_all(bytes)
            .map_err(io("writing a temporary body"))?;
        self.digest.update(bytes);
        self.written = total;
        self.next = self.next.saturating_add(1);
        Ok(())
    }

    /// Verify the hash and give the file its name. Anything else deletes it.
    fn finish(self, store: &BodyStore) -> Result<(), BodyError> {
        let Self {
            file,
            path,
            hash,
            digest,
            ..
        } = self;
        let verified = hash_of(digest) == Some(hash)
            && file
                .sync_all()
                .map_err(io("syncing a temporary body"))
                .is_ok();
        drop(file);
        if !verified {
            let _ = std::fs::remove_file(&path);
            return Err(BodyError::Mismatch);
        }
        std::fs::rename(&path, store.path_of(&hash)).map_err(|source| {
            let _ = std::fs::remove_file(&path);
            BodyError::Io {
                op: "naming a fetched body",
                source,
            }
        })
    }

    fn discard(self) {
        drop(self.file);
        let _ = std::fs::remove_file(&self.path);
    }
}

// ---------------------------------------------------------------------------------------------
// The fetches this host has begun
// ---------------------------------------------------------------------------------------------

enum Phase {
    Running {
        /// Taken out while a chunk is written, so no lock is held across the file work.
        temp: Option<TempBody>,
        /// Turns `true` once, when the fetch has ended whichever way.
        done: Arc<watch::Sender<bool>>,
    },
    Ended(BodyState),
}

struct Transfer {
    producer: PeerId,
    since_ms: i64,
    phase: Phase,
}

/// The fetches begun here, running or ended without a body.
#[derive(Default)]
pub(super) struct Fetches {
    map: HashMap<(RoomId, Hash32), Transfer>,
}

/// What beginning a fetch did.
pub(super) enum Begun {
    /// A fetch of this body is going already; this is the signal that it ends.
    Joined(watch::Receiver<bool>),
    /// A new fetch: the caller carries it to the producer.
    Started(watch::Receiver<bool>),
}

/// What taking a chunk did.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Taken {
    More,
    /// The body is complete and verified under its hash.
    Whole,
}

impl Fetches {
    fn running(&self) -> usize {
        self.map
            .values()
            .filter(|transfer| matches!(transfer.phase, Phase::Running { .. }))
            .count()
    }

    fn running_in(&self, room: &RoomId) -> HashSet<Hash32> {
        self.map
            .iter()
            .filter(|((held, _), transfer)| {
                held == room && matches!(transfer.phase, Phase::Running { .. })
            })
            .map(|((_, hash), _)| *hash)
            .collect()
    }

    /// Begin a fetch of `hash` from `producer`, or find it already going: either way the signal
    /// that it has ended. `Err` when too many are going. The temporary file is made here.
    pub(super) fn begin(
        &mut self,
        store: &BodyStore,
        room: RoomId,
        hash: Hash32,
        size: u64,
        producer: PeerId,
        now_ms: i64,
    ) -> Result<Begun, RoomRefusal> {
        let key = (room, hash);
        if let Some(Transfer {
            phase: Phase::Running { done, .. },
            ..
        }) = self.map.get(&key)
        {
            return Ok(Begun::Joined(done.subscribe()));
        }
        if self.running() >= MAX_FETCHES_IN_FLIGHT {
            return Err(RoomRefusal::FetchBusy);
        }
        self.map.remove(&key);
        if self.map.len() >= MAX_TRACKED_FETCHES {
            let oldest = self
                .map
                .iter()
                .filter(|(_, transfer)| matches!(transfer.phase, Phase::Ended(_)))
                .min_by_key(|(_, transfer)| transfer.since_ms)
                .map(|(key, _)| *key);
            match oldest {
                Some(oldest) => {
                    self.map.remove(&oldest);
                }
                None => return Err(RoomRefusal::FetchBusy),
            }
        }
        store.ensure().map_err(|_| RoomRefusal::BodyStorage)?;
        store.sweep(&self.running_in(&room));
        let temp = TempBody::begin(store, hash, size).map_err(|_| RoomRefusal::BodyStorage)?;
        let done = Arc::new(watch::channel(false).0);
        let ended = done.subscribe();
        self.map.insert(
            key,
            Transfer {
                producer,
                since_ms: now_ms,
                phase: Phase::Running {
                    temp: Some(temp),
                    done,
                },
            },
        );
        Ok(Begun::Started(ended))
    }

    /// The signal a running fetch ends with.
    pub(super) fn done_of(&self, room: &RoomId, hash: &Hash32) -> Option<watch::Receiver<bool>> {
        match &self.map.get(&(*room, *hash))?.phase {
            Phase::Running { done, .. } => Some(done.subscribe()),
            Phase::Ended(_) => None,
        }
    }

    /// End a running fetch without a body: its temporary file goes, the screen says why.
    pub(super) fn end(&mut self, room: &RoomId, hash: &Hash32, state: BodyState) {
        let Some(transfer) = self.map.get_mut(&(*room, *hash)) else {
            return;
        };
        let Phase::Running { temp, done } = &mut transfer.phase else {
            return;
        };
        if let Some(temp) = temp.take() {
            temp.discard();
        }
        let done = Arc::clone(done);
        transfer.phase = Phase::Ended(state);
        done.send_replace(true);
    }

    /// The operator took the fetch back: nothing is kept of it.
    pub(super) fn cancel(&mut self, room: &RoomId, hash: &Hash32) {
        self.end(room, hash, BodyState::NotFetched);
        let key = (*room, *hash);
        let cancelled = matches!(
            self.map.get(&key),
            Some(Transfer {
                phase: Phase::Ended(BodyState::NotFetched),
                ..
            })
        );
        if cancelled {
            self.map.remove(&key);
        }
    }

    pub(super) fn state_of(&self, room: &RoomId, hash: &Hash32) -> Option<BodyState> {
        let transfer = self.map.get(&(*room, *hash))?;
        Some(match &transfer.phase {
            Phase::Running { .. } => BodyState::Fetching,
            Phase::Ended(state) => *state,
        })
    }

    /// Take the temporary file of the running fetch `chunk` belongs to, if the chunk is for it:
    /// the fetch is the reader's own, from this producer.
    fn lend(&mut self, room: &RoomId, hash: &Hash32, from: &PeerId) -> Option<TempBody> {
        let transfer = self.map.get_mut(&(*room, *hash))?;
        if transfer.producer != *from {
            return None;
        }
        match &mut transfer.phase {
            Phase::Running { temp, .. } => temp.take(),
            Phase::Ended(_) => None,
        }
    }

    fn give_back(&mut self, room: &RoomId, hash: &Hash32, temp: TempBody) {
        if let Some(Transfer {
            phase: Phase::Running { temp: slot, .. },
            ..
        }) = self.map.get_mut(&(*room, *hash))
            && slot.is_none()
        {
            *slot = Some(temp);
            return;
        }
        temp.discard();
    }

    /// The fetch got its whole body: it is no longer a fetch, the file says so.
    fn complete(&mut self, room: &RoomId, hash: &Hash32) {
        if let Some(Transfer {
            phase: Phase::Running { done, .. },
            ..
        }) = self.map.remove(&(*room, *hash))
        {
            done.send_replace(true);
        }
    }
}

/// Take one chunk of a body for a fetch this host began. The chunk is written to the temporary
/// file only when the fetch is running, from this producer, in order and within its size; any
/// other chunk stores nothing, and one that breaks the order, the size or the hash ends the fetch
/// with its file deleted.
pub(super) fn take_chunk(
    bodies: &parking_lot::Mutex<Fetches>,
    store: &BodyStore,
    room: &RoomId,
    from: &PeerId,
    hash: &Hash32,
    chunk: (u32, bool, &[u8]),
) -> Result<Taken, LinkRefusal> {
    let (seq, last, bytes) = chunk;
    let Some(mut temp) = bodies.lock().lend(room, hash, from) else {
        return Err(LinkRefusal::NotAuthorized);
    };
    if temp.push(seq, last, bytes).is_err() {
        temp.discard();
        bodies.lock().end(room, hash, BodyState::Mismatch);
        return Err(LinkRefusal::Malformed);
    }
    if !last {
        bodies.lock().give_back(room, hash, temp);
        return Ok(Taken::More);
    }
    match temp.finish(store) {
        Ok(()) => {
            bodies.lock().complete(room, hash);
            Ok(Taken::Whole)
        }
        Err(_) => {
            bodies.lock().end(room, hash, BodyState::Mismatch);
            Err(LinkRefusal::Malformed)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The host's side
// ---------------------------------------------------------------------------------------------

/// Whoever carries a fetch to the producer: the sync half, which owns the link.
pub trait BodyAsk: Send + Sync {
    /// Send the producer the fetch of `hash` of the room at `version`, wait for the body to be
    /// whole or for [`FETCH_DEADLINE`], and end the fetch as unavailable when it is not. Never
    /// blocks.
    fn ask(&self, room: RoomId, version: u16, producer: PeerId, hash: Hash32);
}

impl RoomHost {
    /// Bind the carrier of fetches, once. Absent, a fetch ends at once as unavailable.
    pub fn bind_body_ask(&self, ask: Weak<dyn BodyAsk>) -> bool {
        self.body_ask.set(ask).is_ok()
    }

    /// The contribution `entry` of `room`: its producer, body hash and size, and the room's
    /// version, on the projection as the files hold it now; and this host's own peer.
    fn marker_of(
        &self,
        room: &RoomId,
        entry: &EntryHash,
    ) -> Result<(PeerId, Hash32, u64, u16, PeerId), RoomRefusal> {
        let me = load_signer(self.data_dir())?.identity().peer_id.clone();
        let found = self.read_room(room, |store| {
            let projection = store.projected();
            projection.current_member(&me)?;
            let held = projection
                .contributions()
                .iter()
                .find(|held| held.entry == *entry)?;
            Some((
                held.author.clone(),
                held.content_hash,
                held.size,
                projection.version(),
            ))
        })?;
        let (author, hash, size, version) = found.ok_or(RoomRefusal::UnknownEntry)?;
        Ok((author, hash, size, version, me))
    }

    /// Fetch the body of the contribution `entry` from its producer and wait until it is whole
    /// and verified under its hash, or the fetch ends: the producer cannot give it, what came
    /// did not match, or [`FETCH_DEADLINE`] passed. A body already held verified is not asked
    /// for again. Blocking, for a thread of its own; the state of a running fetch is
    /// [`Self::body_state`].
    ///
    /// # Errors
    ///
    /// Rooms are off, the room or the contribution is not here, this host's agent is no current
    /// member, too many fetches are going ([`RoomRefusal::FetchBusy`]), the producer could not
    /// give the body ([`RoomRefusal::BodyUnavailable`]) or it did not match
    /// ([`RoomRefusal::BodyMismatch`]).
    pub fn fetch_body(&self, room: &RoomId, entry: &EntryHash) -> Result<(), RoomRefusal> {
        let (producer, hash, size, version, me) = self.marker_of(room, entry)?;
        let store = BodyStore::of(self.data_dir(), room);
        if producer == me || store.held(&hash) == Some(size) {
            return Ok(());
        }
        let begun =
            self.bodies
                .lock()
                .begin(&store, *room, hash, size, producer.clone(), self.now_ms())?;
        let mut ended = match begun {
            Begun::Joined(ended) => ended,
            Begun::Started(ended) => {
                match self.body_ask.get().and_then(Weak::upgrade) {
                    Some(ask) => ask.ask(*room, version, producer, hash),
                    None => self.fail_fetch(room, &hash),
                }
                self.invites_changed();
                ended
            }
        };
        // The carrier ends the fetch at the deadline; this wait is only the caller's own bound.
        let waited = tokio::runtime::Handle::try_current()
            .map_err(|_| RoomRefusal::Unavailable)?
            .block_on(tokio::time::timeout(
                FETCH_DEADLINE + Duration::from_secs(5),
                async { ended.wait_for(|done| *done).await.is_ok() },
            ));
        if waited.is_err() {
            self.fail_fetch(room, &hash);
        }
        if store.held(&hash) == Some(size) {
            return Ok(());
        }
        Err(match self.bodies.lock().state_of(room, &hash) {
            Some(BodyState::Mismatch) => RoomRefusal::BodyMismatch,
            _ => RoomRefusal::BodyUnavailable,
        })
    }

    /// Take a running fetch back: its temporary file is deleted, the waiting [`Self::fetch_body`]
    /// ends as unavailable, and the body reads as not fetched.
    ///
    /// # Errors
    ///
    /// As [`Self::fetch_body`] for the room and the contribution.
    pub fn abort_fetch(&self, room: &RoomId, entry: &EntryHash) -> Result<(), RoomRefusal> {
        let (_, hash, ..) = self.marker_of(room, entry)?;
        self.bodies.lock().cancel(room, &hash);
        self.invites_changed();
        Ok(())
    }

    /// The state of the body of `hash`, whose marker says `size`, on this host.
    #[must_use]
    pub fn body_state(&self, room: &RoomId, hash: &Hash32, size: u64) -> BodyState {
        if let Some(state) = self.bodies.lock().state_of(room, hash) {
            return state;
        }
        if BodyStore::of(self.data_dir(), room).held(hash) == Some(size) {
            BodyState::Matches
        } else {
            BodyState::NotFetched
        }
    }

    /// Keep the body of a contribution this host's agent is about to post, under its hash, so
    /// that it can be served. Blocking.
    ///
    /// # Errors
    ///
    /// The room is not here, the body is above the product bound, or the disk refuses it.
    pub fn keep_body(&self, room: &RoomId, bytes: &[u8]) -> Result<Hash32, RoomRefusal> {
        let store = BodyStore::of(self.data_dir(), room);
        let hash = store.keep(bytes).map_err(|error| match error {
            BodyError::TooLarge => RoomRefusal::ProductTooLarge,
            _ => RoomRefusal::BodyStorage,
        })?;
        Ok(hash)
    }

    /// Open the body `hash` of `room` for `requester`: a current member on a fresh projection,
    /// asking for the `content_hash` of a contribution this host's agent posted in this room.
    /// The serve is logged locally. Blocking.
    ///
    /// # Errors
    ///
    /// Rooms are off ([`LinkRefusal::RoomsOff`]), the requester is no current member
    /// ([`LinkRefusal::NotMember`]), or the hash is not one this host posted and holds
    /// ([`LinkRefusal::UnknownBody`]).
    pub fn serve_body(
        &self,
        room: &RoomId,
        requester: &PeerId,
        hash: &Hash32,
    ) -> Result<BodyStream, LinkRefusal> {
        let me = load_signer(self.data_dir())
            .map_err(refusal_of)?
            .identity()
            .peer_id
            .clone();
        let found = self
            .read_room(room, |store| {
                let projection = store.projected();
                if projection.current_member(requester).is_none()
                    || projection.current_member(&me).is_none()
                {
                    return Err(LinkRefusal::NotMember);
                }
                projection
                    .contributions()
                    .iter()
                    .find(|held| held.author == me && held.content_hash == *hash)
                    .map(|held| held.size)
                    .ok_or(LinkRefusal::UnknownBody)
            })
            .map_err(refusal_of)??;
        let store = BodyStore::of(self.data_dir(), room);
        let stream = store
            .stream(hash, found)
            .map_err(|_| LinkRefusal::UnknownBody)?;
        // A serve that cannot be logged is not made: the operator sees each one.
        store
            .log_serve(self.now_ms(), requester, hash, found)
            .map_err(|_| LinkRefusal::UnknownBody)?;
        Ok(stream)
    }

    /// Read the body of `hash` for a screen or a model, at most `max` bytes, after hashing all
    /// of it. Blocking.
    ///
    /// # Errors
    ///
    /// The room has no such contribution, no verified body is held, the body is not text, or
    /// it no longer matches its hash.
    pub fn read_body(
        &self,
        room: &RoomId,
        hash: &Hash32,
        max: usize,
    ) -> Result<BodyRead, RoomRefusal> {
        let known = self.read_room(room, |store| {
            store
                .projected()
                .contributions()
                .iter()
                .any(|held| held.content_hash == *hash)
        })?;
        if !known {
            return Err(RoomRefusal::UnknownEntry);
        }
        let (mut bytes, truncated) = BodyStore::of(self.data_dir(), room)
            .read(hash, max)
            .map_err(|error| match error {
                BodyError::Mismatch => {
                    self.bodies.lock().end(room, hash, BodyState::Mismatch);
                    RoomRefusal::BodyMismatch
                }
                BodyError::Io { .. } | BodyError::Unsafe(_) => RoomRefusal::BodyNotHeld,
                BodyError::TooLarge => RoomRefusal::ProductTooLarge,
            })?;
        let text = loop {
            match String::from_utf8(bytes) {
                Ok(text) => break text,
                // A cut inside a character: back off to the boundary. A body that is not text
                // fails at its start.
                Err(error) if truncated && error.utf8_error().error_len().is_none() => {
                    let valid = error.utf8_error().valid_up_to();
                    bytes = error.into_bytes();
                    bytes.truncate(valid);
                }
                Err(_) => return Err(RoomRefusal::BodyNotText),
            }
        };
        Ok(BodyRead { text, truncated })
    }

    /// End the fetch of `hash` as the sync half found it: unavailable (the producer did not
    /// answer or would not give it) or timed out. A fetch that is already over is left alone.
    pub(super) fn fail_fetch(&self, room: &RoomId, hash: &Hash32) {
        self.bodies.lock().end(room, hash, BodyState::Unavailable);
        self.invites_changed();
    }

    /// Take one chunk of a body for a fetch this host began. Blocking.
    pub(super) fn take_body_chunk(
        &self,
        room: &RoomId,
        from: &PeerId,
        hash: &Hash32,
        chunk: (u32, bool, &[u8]),
    ) -> Result<Taken, LinkRefusal> {
        let store = BodyStore::of(self.data_dir(), room);
        let taken = take_chunk(&self.bodies, &store, room, from, hash, chunk);
        if matches!(taken, Ok(Taken::Whole)) {
            // What this host posted is never evicted; nor is the body that just arrived.
            let mut keep: HashSet<Hash32> = HashSet::from([*hash]);
            if let Ok(me) = load_signer(self.data_dir()) {
                let me = me.identity().peer_id.clone();
                if let Ok(own) = self.read_room(room, |store| {
                    store
                        .projected()
                        .contributions()
                        .iter()
                        .filter(|held| held.author == me)
                        .map(|held| held.content_hash)
                        .collect::<Vec<_>>()
                }) {
                    keep.extend(own);
                }
            }
            store.evict(&keep, BODY_QUOTA_BYTES);
        }
        if taken.is_err() || matches!(taken, Ok(Taken::Whole)) {
            self.invites_changed();
        }
        taken
    }
}

// ---------------------------------------------------------------------------------------------
// The sync half's side: fetch frames in, chunks out and in
// ---------------------------------------------------------------------------------------------

impl RoomSync {
    /// A member asked for a body. Judged on fresh state; the answer is a token, and the chunks
    /// follow as frames of their own, in order, each sent when the last one was taken. At most
    /// one body goes to each (room, asker) and [`MAX_SERVES_IN_FLIGHT`] over all.
    pub(super) async fn on_fetch(
        self: &Arc<Self>,
        from: PeerId,
        room: RoomId,
        version: u16,
        hash: Hash32,
    ) -> RoomReply {
        let ticket = {
            let mut serving = self.serving.lock();
            if serving.len() >= MAX_SERVES_IN_FLIGHT || !serving.insert((room, from.clone())) {
                return RoomReply::Refused(LinkRefusal::Busy);
            }
            Ticket {
                sync: Arc::clone(self),
                key: (room, from.clone()),
            }
        };
        let host = Arc::clone(&self.host);
        let asker = from.clone();
        let opened = tokio::task::spawn_blocking(move || host.serve_body(&room, &asker, &hash))
            .await
            .unwrap_or(Err(LinkRefusal::NotAuthorized));
        let mut stream = match opened {
            Ok(stream) => stream,
            Err(refusal) => return RoomReply::Refused(refusal),
        };
        let this = Arc::clone(self);
        self.tasks.spawn(async move {
            let _ticket = ticket;
            loop {
                let (next, back) = match tokio::task::spawn_blocking(move || {
                    let next = stream.next_chunk();
                    (next, stream)
                })
                .await
                {
                    Ok(pair) => pair,
                    Err(_) => return,
                };
                stream = back;
                let chunk = match next {
                    Ok(Some(chunk)) => chunk,
                    Ok(None) => return,
                    Err(error) => {
                        tracing::debug!(%error, "shared room: a body could not be read");
                        return;
                    }
                };
                let last = chunk.last;
                let request = RoomRequest {
                    version,
                    room,
                    to: from.clone(),
                    op: RoomOp::Body {
                        hash,
                        seq: chunk.seq,
                        last,
                        bytes: chunk.bytes,
                    },
                };
                let sent = match this.link.route(&request).await {
                    Ok(route) => this.link.send(&route, request).await,
                    Err(error) => Err(error),
                };
                match sent {
                    Ok(RoomReply::Accepted) if !last => {}
                    Ok(RoomReply::Accepted) => return,
                    other => {
                        tracing::debug!(?other, "shared room: a body chunk was not taken");
                        return;
                    }
                }
            }
        });
        RoomReply::Accepted
    }

    /// A member sent a chunk of a body. It is taken only for a fetch this host began, from the
    /// producer it asked.
    pub(super) async fn on_body(
        self: &Arc<Self>,
        from: PeerId,
        room: RoomId,
        hash: Hash32,
        seq: u32,
        last: bool,
        bytes: Vec<u8>,
    ) -> RoomReply {
        let host = Arc::clone(&self.host);
        let taken = tokio::task::spawn_blocking(move || {
            host.take_body_chunk(&room, &from, &hash, (seq, last, &bytes))
        })
        .await
        .unwrap_or(Err(LinkRefusal::NotAuthorized));
        match taken {
            Ok(_) => RoomReply::Accepted,
            Err(refusal) => RoomReply::Refused(refusal),
        }
    }
}

/// The slot of one body going out, freed whichever way the serve ends.
struct Ticket {
    sync: Arc<RoomSync>,
    key: (RoomId, PeerId),
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.sync.serving.lock().remove(&self.key);
    }
}

impl BodyAsk for RoomSync {
    fn ask(&self, room: RoomId, version: u16, producer: PeerId, hash: Hash32) {
        let host = Arc::clone(&self.host);
        let link: Arc<RoomLink> = Arc::clone(&self.link);
        self.tasks.spawn(async move {
            let Some(mut done) = host.bodies.lock().done_of(&room, &hash) else {
                return;
            };
            let exchange = async {
                let request = RoomRequest {
                    version,
                    room,
                    to: producer,
                    op: RoomOp::Fetch { hash },
                };
                let sent = match link.route(&request).await {
                    Ok(route) => link.send(&route, request).await,
                    Err(error) => Err(error),
                };
                if matches!(sent, Ok(RoomReply::Accepted)) {
                    done.wait_for(|ended| *ended).await.is_ok()
                } else {
                    false
                }
            };
            // The deadline covers the whole fetch, the asking included.
            let whole = tokio::time::timeout(FETCH_DEADLINE, exchange)
                .await
                .unwrap_or(false);
            if !whole {
                host.fail_fetch(&room, &hash);
            }
        });
    }
}

#[cfg(test)]
#[path = "body_tests.rs"]
mod tests;
