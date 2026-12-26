//! The issuing host's side of the reader's feed (Story 26.4, slice S2): the first load cut
//! into chunks, the live entries behind it, and the credit that moves one item at a time.
//!
//! One [`Feed`] holds what the session produced lately; each holder has a [`HolderFeed`], its
//! own snapshot and position. The stream a holder is owed is one numbered run of *items*: the
//! snapshot's chunks, then the live entries after the snapshot's watermark. The holder's
//! cursor is the number of items it has contiguously, so a repeat of the same cursor repeats
//! the same item (a lost acknowledgement costs one duplicate), and no cursor can ask for more
//! than one item beyond what was sent: the credit is the cursor itself.
//!
//! Nothing here sends. The caller turns a [`Pull::Send`] into a signed frame and hands it to a
//! [`ShareSend`]; a holder that is waiting is served by [`HolderFeed::poll`] after the feed
//! took a new entry.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::clock::Tick;
use super::link::LinkId;
use super::projection::{PeerRow, encode_delta, encode_snapshot, project_peer_delta};
use super::wire::{ChunkBody, ChunkData, Cursor, DeltaBody, MAX_CHUNK_BYTES, ShareOp};
use crate::domain::models::PeerId;
use crate::infrastructure::runtime::event_bus::RawEvent;

/// Live entries kept for a holder that is behind; older ones are gone and a holder past them
/// starts again from a new snapshot.
pub const MAX_LIVE_ENTRIES: usize = 512;
/// Bytes of live entries kept.
pub const MAX_LIVE_BYTES: usize = 1024 * 1024;
/// A first load that goes this long without a pull is over: the holder starts again.
pub const LOAD_STALL: Duration = Duration::from_secs(20);

/// How the issuer's frames reach a holder: signed, as a `MessageKind::Share` envelope to the
/// paired peer. `false`: it was not sent.
#[async_trait]
pub trait ShareSend: Send + Sync {
    async fn send(&self, to: &PeerId, op: ShareOp) -> bool;
}

struct Entry {
    seq: u64,
    data: Arc<Vec<u8>>,
}

/// What the session produced lately.
pub struct Feed {
    next_seq: u64,
    next_snapshot: u64,
    entries: VecDeque<Entry>,
    bytes: usize,
}

impl Default for Feed {
    fn default() -> Self {
        Self::new()
    }
}

impl Feed {
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_seq: 1,
            next_snapshot: 1,
            entries: VecDeque::new(),
            bytes: 0,
        }
    }

    /// Take what one event of the bus adds, if it adds anything a guest may see. Returns how
    /// many entries it made.
    pub fn publish(&mut self, event: &RawEvent) -> usize {
        let Some(delta) = project_peer_delta(event) else {
            return 0;
        };
        let parts = encode_delta(&delta);
        let made = parts.len();
        for data in parts {
            self.bytes += data.len();
            self.entries.push_back(Entry {
                seq: self.next_seq,
                data: Arc::new(data),
            });
            self.next_seq += 1;
        }
        while self.entries.len() > MAX_LIVE_ENTRIES || self.bytes > MAX_LIVE_BYTES {
            let Some(old) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= old.data.len();
        }
        made
    }

    /// The sequence number of the oldest entry kept (or the next one when none is).
    fn first_seq(&self) -> u64 {
        self.entries
            .front()
            .map_or(self.next_seq, |entry| entry.seq)
    }

    fn entry(&self, seq: u64) -> Option<&Entry> {
        let first = self.entries.front()?.seq;
        self.entries
            .get(usize::try_from(seq.checked_sub(first)?).ok()?)
    }

    /// A first load of `rows` as of now: the live entries after it are those numbered above
    /// its watermark.
    pub fn snapshot(&mut self, rows: Vec<PeerRow>, already_omitted: bool) -> Snapshot {
        let id = self.next_snapshot;
        self.next_snapshot += 1;
        let bytes = encode_snapshot(rows, already_omitted);
        let mut chunks: Vec<Vec<u8>> = bytes.chunks(MAX_CHUNK_BYTES).map(<[u8]>::to_vec).collect();
        if chunks.is_empty() {
            chunks.push(Vec::new());
        }
        Snapshot {
            id,
            watermark: self.next_seq - 1,
            chunks: Arc::new(chunks),
        }
    }
}

/// One first load, cut into chunks.
#[derive(Clone)]
pub struct Snapshot {
    id: u64,
    watermark: u64,
    chunks: Arc<Vec<Vec<u8>>>,
}

impl Snapshot {
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    #[must_use]
    pub fn watermark(&self) -> u64 {
        self.watermark
    }

    #[must_use]
    pub fn chunk_count(&self) -> u64 {
        self.chunks.len() as u64
    }
}

/// What a pull decided.
#[derive(Debug, PartialEq, Eq)]
pub enum Pull {
    /// Send this frame, and no other until the holder's next pull.
    Send(ShareOp),
    /// Nothing is owed yet: the holder is caught up and will be sent the next entry by
    /// [`HolderFeed::poll`].
    Wait,
    /// The holder's position is not in this stream (another snapshot, entries gone, a load that
    /// stalled): it starts again from a new snapshot ([`HolderFeed::restart`]).
    Reset,
    /// The cursor claims more than was sent. Nothing is sent.
    Invalid,
}

/// One holder's position in the stream.
pub struct HolderFeed {
    link: LinkId,
    snapshot: Snapshot,
    /// Items sent so far (the highest index sent, plus one).
    sent: u64,
    /// The item index a waiting holder is owed next.
    waiting: Option<u64>,
    last_pull: Tick,
}

impl HolderFeed {
    #[must_use]
    pub fn new(link: LinkId, snapshot: Snapshot, now: Tick) -> Self {
        Self {
            link,
            snapshot,
            sent: 0,
            waiting: None,
            last_pull: now,
        }
    }

    /// The snapshot this holder is on.
    #[must_use]
    pub fn snapshot_id(&self) -> u64 {
        self.snapshot.id
    }

    /// Begin again from a new first load: the holder's next pull names it.
    pub fn restart(&mut self, snapshot: Snapshot, now: Tick) {
        self.snapshot = snapshot;
        self.sent = 0;
        self.waiting = None;
        self.last_pull = now;
    }

    /// The holder acknowledges the `cursor.seq` items it has and asks for the next.
    pub fn pull(&mut self, feed: &Feed, cursor: Cursor, now: Tick) -> Pull {
        let load = self.snapshot.chunk_count();
        let stalled = cursor.seq < load
            && self
                .last_pull
                .until(now)
                .is_some_and(|idle| idle >= LOAD_STALL);
        self.last_pull = now;
        if cursor.snapshot != self.snapshot.id || stalled {
            self.waiting = None;
            return Pull::Reset;
        }
        if cursor.seq > self.sent {
            return Pull::Invalid;
        }
        self.serve(feed, cursor.seq)
    }

    /// The same, for a holder returning over a new connection.
    pub fn resume(&mut self, feed: &Feed, cursor: Cursor, now: Tick) -> Pull {
        self.waiting = None;
        self.pull(feed, cursor, now)
    }

    /// Serve a waiting holder, if the feed has taken the entry it waits for.
    pub fn poll(&mut self, feed: &Feed) -> Pull {
        match self.waiting {
            Some(index) => self.serve(feed, index),
            None => Pull::Wait,
        }
    }

    fn serve(&mut self, feed: &Feed, index: u64) -> Pull {
        let load = self.snapshot.chunk_count();
        let op = if index < load {
            let Ok(position) = usize::try_from(index) else {
                return Pull::Invalid;
            };
            let Some(data) = self
                .snapshot
                .chunks
                .get(position)
                .and_then(|bytes| ChunkData::new(bytes.clone()).ok())
            else {
                return Pull::Invalid;
            };
            ShareOp::Chunk(ChunkBody {
                link: self.link,
                snapshot: self.snapshot.id,
                index: u32::try_from(index).unwrap_or(u32::MAX),
                last: index + 1 == load,
                data,
            })
        } else {
            let seq = self.snapshot.watermark + 1 + (index - load);
            if seq < feed.first_seq() {
                self.waiting = None;
                return Pull::Reset;
            }
            let Some(entry) = feed.entry(seq) else {
                self.waiting = Some(index);
                return Pull::Wait;
            };
            let Ok(data) = ChunkData::new(entry.data.as_ref().clone()) else {
                return Pull::Invalid;
            };
            ShareOp::Delta(DeltaBody {
                link: self.link,
                snapshot: self.snapshot.id,
                seq,
                data,
            })
        };
        self.waiting = None;
        self.sent = self.sent.max(index + 1);
        Pull::Send(op)
    }
}

#[cfg(test)]
#[path = "feed_tests.rs"]
mod tests;
