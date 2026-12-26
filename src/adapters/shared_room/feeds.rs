//! The in-memory index of the entries a host stores (AD-2801 rules 1 to 3, the record model),
//! and every decision about where an arriving entry goes. It does no I/O: the store asks,
//! writes, and then commits.
//!
//! An arriving entry is one of
//!
//! - already held, or already waiting: nothing changes;
//! - missing a cause (`prev` or an entry of `deps`): it waits in the bounded pending area and
//!   is not projected until its causal past is complete;
//! - complete, and the next entry of its feed: it extends the feed's chain;
//! - complete, and in a slot its feed already filled (or continuing such an entry): fork
//!   evidence. Both branches are kept, and the fold voids the feed from the fork on.
//!
//! The bounds are checked before anything is allocated or written. Ordinary entries stop at
//! the bound less a reserve. The reserve is for authority entries and for the entries an
//! authority entry waits on, so that a removal can still be stored in a full room (AD-2802).
//! Nothing here ever drops a cause to fit a bound: an entry that does not fit is refused
//! with an error and stays the sender's.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use super::fold::{Projection, Role, SetError, VerifiedSet, fold};
use super::object::{EntryHash, FeedKey, JoinBody, RoomId, VerifiedEntry};
use super::profile::Profile;
use super::profile::{
    FEED_RESERVE_BYTES, FEED_RESERVE_ENTRIES, Kind, MAX_DEPS, MAX_FEED_BYTES, MAX_FEED_ENTRIES,
    MAX_PENDING_BYTES, MAX_PENDING_OBJECTS, MAX_PENDING_PER_AUTHOR, MAX_ROOM_BYTES,
    MAX_ROOM_ENTRIES, PENDING_RESERVE_BYTES, PENDING_RESERVE_OBJECTS, ROOM_RESERVE_BYTES,
    ROOM_RESERVE_ENTRIES,
};
use super::store::StoreError;
use crate::domain::models::PeerId;

/// The storage bounds of one room. [`Limits::DEFAULT`] is the plan's; tests use smaller ones.
#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    pub feed_entries: u64,
    pub feed_bytes: u64,
    pub room_entries: u64,
    pub room_bytes: u64,
    pub feed_reserve_entries: u64,
    pub feed_reserve_bytes: u64,
    pub room_reserve_entries: u64,
    pub room_reserve_bytes: u64,
    pub pending_objects: usize,
    pub pending_bytes: u64,
    pub pending_reserve_objects: usize,
    pub pending_reserve_bytes: u64,
    pub pending_per_author: usize,
}

impl Limits {
    pub(super) const DEFAULT: Self = Self {
        feed_entries: MAX_FEED_ENTRIES,
        feed_bytes: MAX_FEED_BYTES,
        room_entries: MAX_ROOM_ENTRIES,
        room_bytes: MAX_ROOM_BYTES,
        feed_reserve_entries: FEED_RESERVE_ENTRIES,
        feed_reserve_bytes: FEED_RESERVE_BYTES,
        room_reserve_entries: ROOM_RESERVE_ENTRIES,
        room_reserve_bytes: ROOM_RESERVE_BYTES,
        pending_objects: MAX_PENDING_OBJECTS,
        pending_bytes: MAX_PENDING_BYTES,
        pending_reserve_objects: PENDING_RESERVE_OBJECTS,
        pending_reserve_bytes: PENDING_RESERVE_BYTES,
        pending_per_author: MAX_PENDING_PER_AUTHOR,
    };
}

/// Where a complete entry is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    /// The next entry of its feed's chain.
    Main,
    /// Off the chain: the other half of a fork, or an entry continuing one.
    Fork,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Held already.
    Repeat,
    /// A cause is missing.
    Wait,
    Place(Place),
}

#[derive(Clone, Copy, Debug, Default)]
struct Count {
    entries: u64,
    bytes: u64,
}

/// The size of an entry's line in a feed file.
fn line_size(entry: &VerifiedEntry) -> u64 {
    entry.bytes().len() as u64 + 1
}

#[derive(Debug)]
pub(super) struct Feeds {
    limits: Limits,
    room: RoomId,
    version: u16,
    creator: FeedKey,
    set: VerifiedSet,
    main: BTreeMap<FeedKey, Vec<EntryHash>>,
    off_chain: BTreeSet<EntryHash>,
    pending: BTreeMap<EntryHash, VerifiedEntry>,
    pending_bytes: u64,
    per_feed: BTreeMap<FeedKey, Count>,
    total: Count,
    /// The creator and every key a join by the creator names: who may attest heads, in a
    /// profile with one authority holder.
    peers: BTreeSet<PeerId>,
    /// The genesis author, the only author of a join that starts a feed in a profile with one
    /// authority holder.
    founder: PeerId,
    /// Whether the profile has co-operators and succession. Then the fold, not an order in which
    /// entries were stored, says who may back a feed, claim the reserve or attest heads: a key
    /// the creator named once never counts for good, and the feeds a withdrawn co-operator can
    /// start are only those of joins the fold finds valid.
    multi: bool,
    /// The fold of the stored entries, made when first asked for and dropped when an entry is
    /// stored. Only a profile with co-operators asks.
    standing: OnceLock<Projection>,
    profile: Profile,
}

impl Feeds {
    /// A room holding its genesis.
    pub(super) fn new(genesis: &VerifiedEntry, limits: Limits) -> Result<Self, SetError> {
        let set = VerifiedSet::new(genesis)?;
        let profile = Profile::for_genesis(genesis.entry().v).map_err(|_| SetError::NotGenesis)?;
        let key = genesis.feed_key();
        let size = line_size(genesis);
        let mut main = BTreeMap::new();
        main.insert(key.clone(), vec![genesis.hash()]);
        let mut per_feed = BTreeMap::new();
        per_feed.insert(
            key,
            Count {
                entries: 1,
                bytes: size,
            },
        );
        let mut peers = BTreeSet::new();
        peers.insert(genesis.entry().author.clone());
        Ok(Self {
            limits,
            room: genesis.room_id(),
            version: genesis.entry().v,
            creator: genesis.feed_key(),
            set,
            main,
            off_chain: BTreeSet::new(),
            pending: BTreeMap::new(),
            pending_bytes: 0,
            per_feed,
            total: Count {
                entries: 1,
                bytes: size,
            },
            peers,
            founder: genesis.entry().author.clone(),
            multi: profile.has(Kind::CoopAppoint),
            standing: OnceLock::new(),
            profile,
        })
    }

    pub(super) fn set(&self) -> &VerifiedSet {
        &self.set
    }

    pub(super) fn set_mut(&mut self) -> &mut VerifiedSet {
        &mut self.set
    }

    /// The fold of the entries held now (profile with co-operators only).
    fn standing(&self) -> &Projection {
        self.standing.get_or_init(|| fold(&self.set, self.profile))
    }

    /// Whether `peer` is the creator or named by a held join: someone whose head statement
    /// counts. With co-operators it is someone the fold gave a membership, in any order the
    /// entries were read.
    pub(super) fn knows(&self, peer: &PeerId) -> bool {
        if self.multi {
            self.standing()
                .members()
                .iter()
                .any(|member| member.peer == *peer)
        } else {
            self.peers.contains(peer)
        }
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &FeedKey> {
        self.main.keys()
    }

    /// The chain of `key`, in sequence order.
    pub(super) fn chain<'a>(
        &'a self,
        key: &FeedKey,
    ) -> impl Iterator<Item = &'a VerifiedEntry> + use<'a> {
        self.main
            .get(key)
            .into_iter()
            .flatten()
            .filter_map(|hash| self.set.get(hash))
    }

    /// The chain of `key` from sequence `from` on.
    pub(super) fn chain_from<'a>(
        &'a self,
        key: &FeedKey,
        from: u64,
    ) -> impl Iterator<Item = &'a VerifiedEntry> + use<'a> {
        let skip = usize::try_from(from).unwrap_or(usize::MAX);
        self.main
            .get(key)
            .into_iter()
            .flat_map(move |hashes| hashes.iter().skip(skip))
            .filter_map(|hash| self.set.get(hash))
    }

    /// The last entry of `key`'s chain.
    pub(super) fn tip(&self, key: &FeedKey) -> Option<&VerifiedEntry> {
        self.main
            .get(key)
            .and_then(|hashes| hashes.last())
            .and_then(|hash| self.set.get(hash))
    }

    /// The causes of pending entries that are neither stored nor waiting: what a pull by hash
    /// asks for.
    pub(super) fn missing_causes(&self) -> Vec<EntryHash> {
        let mut missing = BTreeSet::new();
        for entry in self.pending.values() {
            let head = entry.entry();
            for cause in head.prev.iter().chain(head.deps.iter()) {
                if !self.holds(cause) && !self.pending.contains_key(cause) {
                    missing.insert(*cause);
                }
            }
        }
        missing.into_iter().collect()
    }

    /// The entries held off their chains: fork evidence.
    pub(super) fn off_chain(&self) -> impl Iterator<Item = &VerifiedEntry> {
        self.off_chain.iter().filter_map(|hash| self.set.get(hash))
    }

    pub(super) fn holds(&self, hash: &EntryHash) -> bool {
        self.set.get(hash).is_some()
    }

    pub(super) fn is_pending(&self, hash: &EntryHash) -> bool {
        self.pending.contains_key(hash)
    }

    pub(super) fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub(super) fn pending_hashes(&self) -> Vec<EntryHash> {
        self.pending.keys().copied().collect()
    }

    pub(super) fn pending_entry(&self, hash: &EntryHash) -> Option<&VerifiedEntry> {
        self.pending.get(hash)
    }

    /// The entry must belong to this room and to this room's version.
    pub(super) fn check(&self, entry: &VerifiedEntry) -> Result<(), StoreError> {
        if entry.room_id() != self.room || entry.entry().v != self.version {
            return Err(StoreError::OutsideRoom);
        }
        Ok(())
    }

    /// What to do with `entry`, judged on what is held; nothing changes.
    pub(super) fn classify(&self, entry: &VerifiedEntry) -> Result<Verdict, StoreError> {
        if self.holds(&entry.hash()) {
            return Ok(Verdict::Repeat);
        }
        let head = entry.entry();
        let key = entry.feed_key();
        let mut waiting = false;
        if let Some(cause) = &head.prev {
            match self.set.get(cause) {
                Some(held) => {
                    if held.feed_key() != key || held.entry().seq + 1 != head.seq {
                        return Err(StoreError::BadChain(
                            "the predecessor is not the previous entry of this feed",
                        ));
                    }
                }
                None => waiting = true,
            }
        }
        for cause in &head.deps {
            match self.set.get(cause) {
                Some(held) => {
                    if held.feed_key() == key {
                        return Err(StoreError::BadChain(
                            "a dependency names the entry's own feed",
                        ));
                    }
                }
                None => waiting = true,
            }
        }
        if head.seq == 0 && head.kind != Kind::Genesis {
            // A feed starts at a join by an issuer that names its author. While that join is not
            // held the entry waits like for any missing cause.
            match self.backed(&key) {
                None => waiting = true,
                Some(false) => {
                    return Err(StoreError::BadChain(
                        "a feed starts at a join by an issuer that names its author",
                    ));
                }
                Some(true) => {}
            }
        }
        if waiting {
            return Ok(Verdict::Wait);
        }
        let chain = self.main.get(&key);
        let length = chain.map_or(0, Vec::len) as u64;
        let tip = chain.and_then(|hashes| hashes.last());
        Ok(Verdict::Place(
            if head.seq == length && head.prev.as_ref() == tip {
                Place::Main
            } else {
                Place::Fork
            },
        ))
    }

    /// Whether the feed `key` stands on a join: `None` while the join its membership names is
    /// not held, `Some(true)` for a `join` that names the feed's author and, in a profile with
    /// one authority holder, is the creator's.
    fn backed(&self, key: &FeedKey) -> Option<bool> {
        let join = self.set.get(&EntryHash::from_hash(key.membership))?;
        // Whatever the fold makes of the join: its verdict changes as entries arrive (a
        // withdrawal, an archive or a joiner for the last place can come later), and a host
        // stores every structurally valid entry. What a feed costs the fold is bounded there.
        let standing = self.multi || join.entry().author == self.founder;
        Some(
            join.entry().kind == Kind::Join
                && standing
                && JoinBody::from_verified(&join.entry().body)
                    .is_ok_and(|body| body.acceptance.joiner == key.author),
        )
    }

    /// Whether `entry` fits in the feed and the room: up to the bound less the reserve for an
    /// ordinary entry, up to the bound for one with a claim on the reserve.
    fn fits(&self, entry: &VerifiedEntry, reserve: bool) -> Result<(), &'static str> {
        let size = line_size(entry);
        let feed = self
            .per_feed
            .get(&entry.feed_key())
            .copied()
            .unwrap_or_default();
        let limits = &self.limits;
        let (feed_entries, feed_bytes, room_entries, room_bytes) = if reserve {
            (
                limits.feed_entries,
                limits.feed_bytes,
                limits.room_entries,
                limits.room_bytes,
            )
        } else {
            (
                limits
                    .feed_entries
                    .saturating_sub(limits.feed_reserve_entries),
                limits.feed_bytes.saturating_sub(limits.feed_reserve_bytes),
                limits
                    .room_entries
                    .saturating_sub(limits.room_reserve_entries),
                limits.room_bytes.saturating_sub(limits.room_reserve_bytes),
            )
        };
        if feed.entries + 1 > feed_entries || feed.bytes + size > feed_bytes {
            return Err("feed");
        }
        if self.total.entries + 1 > room_entries || self.total.bytes + size > room_bytes {
            return Err("room");
        }
        Ok(())
    }

    /// Whether `entry` is an authority entry of a holder: the creator's feed, or the authority
    /// kinds of someone the fold gives the creator's or a co-operator's role.
    fn issuer_authority(&self, entry: &VerifiedEntry) -> bool {
        entry.feed_key() == self.creator
            || (self.multi
                && entry.entry().kind.is_authority()
                && matches!(
                    self.standing().role_of(&entry.entry().author),
                    Some(Role::Creator | Role::CoOperator)
                ))
    }

    /// The entries some pending authority entry of an issuer waits on, and what those wait on in
    /// turn: the causal dependencies that share the authority reserve.
    fn needed(&self) -> BTreeSet<EntryHash> {
        let mut needed = BTreeSet::new();
        let mut grew = true;
        while grew {
            grew = false;
            for (hash, entry) in &self.pending {
                if self.issuer_authority(entry) || needed.contains(hash) {
                    let head = entry.entry();
                    for cause in head.prev.iter().chain(head.deps.iter()) {
                        grew |= needed.insert(*cause);
                    }
                }
            }
        }
        needed
    }

    /// Whether `entry` is the first `leave` of its feed, stored or waiting.
    fn first_leave(&self, entry: &VerifiedEntry) -> bool {
        let key = entry.feed_key();
        let leaves = |other: &VerifiedEntry| {
            other.entry().kind == Kind::Leave
                && other.hash() != entry.hash()
                && other.feed_key() == key
        };
        !self.chain(&key).any(|other| leaves(other))
            && !self.off_chain().any(|other| leaves(other))
            && !self.pending.values().any(|other| leaves(other))
    }

    /// Whether `entry` may use the reserve: it is on the creator's feed, it is an authority kind
    /// of an issuer, it is the first `leave` of a feed that stands on a join, or a pending
    /// authority entry waits on it. No member can use up the room of a removal.
    fn claims_reserve(&self, entry: &VerifiedEntry) -> bool {
        let key = entry.feed_key();
        if self.issuer_authority(entry) {
            return true;
        }
        if entry.entry().kind == Kind::Leave
            && self.backed(&key) == Some(true)
            && self.first_leave(entry)
        {
            return true;
        }
        self.needed().contains(&entry.hash())
    }

    /// Check the storage bounds for putting `entry` in a feed file.
    pub(super) fn admit(&self, entry: &VerifiedEntry) -> Result<(), StoreError> {
        if self.fits(entry, false).is_ok() {
            return Ok(());
        }
        let scope = if self.claims_reserve(entry) {
            match self.fits(entry, true) {
                Ok(()) => return Ok(()),
                Err(scope) => scope,
            }
        } else {
            self.fits(entry, false).err().unwrap_or("room")
        };
        Err(StoreError::Quota(scope))
    }

    /// Check the pending area's bounds for parking `entry`.
    ///
    /// An entry that claims no reserve also counts against its author: one key cannot hold
    /// more than `pending_per_author` places, which nothing ever frees but the cause arriving.
    /// This is storage policy only: pending entries are not projected, so hosts that differ
    /// here still fold the same room.
    pub(super) fn admit_pending(&self, entry: &VerifiedEntry) -> Result<(), StoreError> {
        let size = entry.bytes().len() as u64;
        let limits = &self.limits;
        let author = &entry.entry().author;
        let held = self
            .pending
            .values()
            .filter(|other| other.entry().author == *author)
            .count();
        if held >= limits.pending_per_author && !self.claims_reserve(entry) {
            return Err(StoreError::Quota("pending author"));
        }
        let ordinary = self.pending.len()
            < limits
                .pending_objects
                .saturating_sub(limits.pending_reserve_objects)
            && self.pending_bytes + size
                <= limits
                    .pending_bytes
                    .saturating_sub(limits.pending_reserve_bytes);
        if ordinary {
            return Ok(());
        }
        if self.claims_reserve(entry)
            && self.pending.len() < limits.pending_objects
            && self.pending_bytes + size <= limits.pending_bytes
        {
            return Ok(());
        }
        Err(StoreError::Quota("pending area"))
    }

    /// Whether the pending area is above its hard bounds: what a reopened store must not exceed.
    /// The admission policy (reserve) is not asked again: it depended on arrival order.
    pub(super) fn pending_over_bounds(&self) -> bool {
        self.pending.len() > self.limits.pending_objects
            || self.pending_bytes > self.limits.pending_bytes
    }

    /// Record a stored entry. The caller has written it; nothing is checked here.
    pub(super) fn commit(&mut self, entry: VerifiedEntry, place: Place) -> Result<(), StoreError> {
        self.check(&entry)?;
        let key = entry.feed_key();
        let hash = entry.hash();
        let size = line_size(&entry);
        let count = self.per_feed.entry(key.clone()).or_default();
        count.entries += 1;
        count.bytes += size;
        self.total.entries += 1;
        self.total.bytes += size;
        match place {
            Place::Main => self.main.entry(key).or_default().push(hash),
            Place::Fork => {
                self.off_chain.insert(hash);
            }
        }
        if entry.entry().author == self.founder
            && entry.entry().kind == Kind::Join
            && let Ok(join) = JoinBody::from_verified(&entry.entry().body)
        {
            self.peers.insert(join.acceptance.joiner);
        }
        self.standing = OnceLock::new();
        self.set
            .insert(entry)
            .map_err(|_| StoreError::OutsideRoom)?;
        Ok(())
    }

    pub(super) fn park(&mut self, entry: VerifiedEntry) {
        self.pending_bytes += entry.bytes().len() as u64;
        self.pending.insert(entry.hash(), entry);
    }

    pub(super) fn unpark(&mut self, hash: &EntryHash) {
        if let Some(entry) = self.pending.remove(hash) {
            self.pending_bytes = self
                .pending_bytes
                .saturating_sub(entry.bytes().len() as u64);
        }
    }

    /// Every stored entry has its causes stored, and they are what the entry says they are.
    pub(super) fn close_check(&self) -> Result<(), &'static str> {
        for entry in self.set.iter() {
            let head = entry.entry();
            if let Some(cause) = &head.prev {
                match self.set.get(cause) {
                    Some(held)
                        if held.feed_key() == entry.feed_key()
                            && held.entry().seq + 1 == head.seq => {}
                    _ => return Err("an entry's predecessor is not stored"),
                }
            }
            for cause in &head.deps {
                match self.set.get(cause) {
                    Some(held) if held.feed_key() != entry.feed_key() => {}
                    _ => return Err("an entry's dependency is not stored"),
                }
            }
        }
        Ok(())
    }

    /// The next `seq` and `prev` of `key`'s chain.
    pub(super) fn next_of(&self, key: &FeedKey) -> (u64, Option<EntryHash>) {
        let chain = self.main.get(key);
        (
            chain.map_or(0, Vec::len) as u64,
            chain.and_then(|hashes| hashes.last()).copied(),
        )
    }

    /// The `deps` of the next entry of `key`: the head of every other feed that changed in the
    /// author's copy since its previous entry, and `join` when the entry is a member's first.
    ///
    /// It never fails. A member's first entry measures change from the join's causal past, not
    /// from nothing. If more than [`MAX_DEPS`] heads remain the join comes first, then the
    /// creator's head, then the heads of memberships that still hold a place, lowest hash
    /// first, then those of `departed` memberships.
    ///
    /// What an honest reader loses when heads are dropped: the entry does not cite them, so
    /// those entries are not in its causal past. Validity never depends on that for them: an
    /// entry is judged against the creator's entries only, and the creator keeps every
    /// current member's head (at most 15 beside its own feed). What is dropped first is the
    /// newest entries of members who left or were removed, which are void or already judged,
    /// and only then the heads of the highest-hash current members, which a peer still gets
    /// from head statements and by pulling.
    pub(super) fn deps_for(
        &self,
        key: &FeedKey,
        join: Option<EntryHash>,
        departed: &BTreeSet<FeedKey>,
    ) -> Vec<EntryHash> {
        let tip = self.main.get(key).and_then(|hashes| hashes.last()).copied();
        let seen = tip
            .or(join)
            .map(|basis| self.past_counts(&basis))
            .unwrap_or_default();
        let mut creator_head = None;
        let mut others: Vec<(bool, EntryHash)> = Vec::new();
        for (other, chain) in &self.main {
            let known = seen.get(other).copied().unwrap_or(0);
            if other == key || chain.len() as u64 <= known {
                continue;
            }
            if let Some(head) = chain.last() {
                if *other == self.creator {
                    creator_head = Some(*head);
                } else {
                    others.push((departed.contains(other), *head));
                }
            }
        }
        others.sort();
        let mut deps: Vec<EntryHash> = join.into_iter().chain(creator_head).collect();
        let room = MAX_DEPS.saturating_sub(deps.len());
        deps.extend(others.into_iter().take(room).map(|(_, head)| head));
        deps.sort();
        deps.dedup();
        deps
    }

    /// For every feed, how many of its entries lie in the causal past of `from`.
    fn past_counts(&self, from: &EntryHash) -> BTreeMap<FeedKey, u64> {
        let mut seen = BTreeSet::new();
        let mut stack = vec![*from];
        let mut counts: BTreeMap<FeedKey, u64> = BTreeMap::new();
        while let Some(hash) = stack.pop() {
            if !seen.insert(hash) {
                continue;
            }
            let Some(entry) = self.set.get(&hash) else {
                continue;
            };
            let head = entry.entry();
            let slot = counts.entry(entry.feed_key()).or_insert(0);
            *slot = (*slot).max(head.seq + 1);
            stack.extend(head.prev.iter().copied());
            stack.extend(head.deps.iter().copied());
        }
        counts
    }
}
