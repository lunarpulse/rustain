//! The host's own clocks of the approval fallback (Story 28.5, unit F2).
//!
//! The record carries no time that matters for authority. Two clocks run on **this** host, on
//! its injected monotonic time, and answer for this host alone:
//!
//! - [`DeadlockClock`]: how long the whole room has been stuck. The room is stuck when some item
//!   is taken and every holder of a taken item has at least one uncleared wait, of any class
//!   ([`all_taken_wait`]). The clock starts when that turns true, stops only when it turns
//!   false, and is lost on restart: nothing is persisted. 1,800 s after the start the host
//!   treats the room as stuck for good ([`DEADLOCK_AFTER`]).
//! - [`WaitClocks`]: the instant this host first saw each uncleared wait.
//!
//! [`ApprovalClocks::observe`] is called by the store after each stored entry that can change
//! the answer, so a transition inside one catch-up batch is seen as it happens and a break
//! between two ingests is never skipped by looking only at the final state. The clock is not
//! polled: [`ApprovalClocks::next_boundary`] names the instant the rule next changes, for
//! whoever schedules a refresh in a silent room.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::fold::{ItemState, Projection};
use super::local::RoomHost;
use super::object::{EntryHash, RoomId};
use super::profile::Kind;
use super::store::{RoomStore, StoreError};
use super::view::RoomView;
use crate::domain::models::PeerId;

/// How long the deadlock condition must hold, unbroken, on this host.
pub const DEADLOCK_AFTER: Duration = Duration::from_secs(1_800);

/// `now` as the approval clocks read it. A debug build moves it forward by the whole seconds the
/// file named by `RUSTAIN_DEBUG_APPROVAL_CLOCK_FILE` holds, so a terminal test can pass five
/// minutes without waiting them; a release build never reads the variable.
#[must_use]
pub fn skewed_now(now: Instant) -> Instant {
    #[cfg(debug_assertions)]
    if let Some(offset) = debug_offset() {
        return now + offset;
    }
    now
}

#[cfg(debug_assertions)]
fn debug_offset() -> Option<Duration> {
    let path = std::env::var_os("RUSTAIN_DEBUG_APPROVAL_CLOCK_FILE")?;
    let text = std::fs::read_to_string(path).ok()?;
    text.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// The host's monotonic time, injected.
pub(super) type Now = Arc<dyn Fn() -> Instant + Send + Sync>;

/// How long the deadlock condition has held, as one host observed it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeadlockClock {
    since: Option<Instant>,
}

impl DeadlockClock {
    /// Record whether the condition holds at `now`. It starts on the first `true` after a
    /// `false` (or at the beginning) and is reset by any `false`.
    pub fn observe(&mut self, now: Instant, d: bool) {
        if d {
            self.since.get_or_insert(now);
        } else {
            self.since = None;
        }
    }

    /// Whether the condition has held for [`DEADLOCK_AFTER`] at `now`.
    #[must_use]
    pub fn eligible_at(&self, now: Instant) -> bool {
        self.since
            .is_some_and(|since| now.saturating_duration_since(since) >= DEADLOCK_AFTER)
    }

    /// How long the condition has held at `now`; `None` while it does not.
    #[must_use]
    pub fn held(&self, now: Instant) -> Option<Duration> {
        self.since.map(|since| now.saturating_duration_since(since))
    }

    /// The instant the clock becomes eligible, while it runs and is not eligible yet.
    #[must_use]
    pub fn boundary(&self) -> Option<Instant> {
        self.since
            .and_then(|since| since.checked_add(DEADLOCK_AFTER))
    }
}

/// The instant this host first saw each uncleared wait.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaitClocks {
    first: BTreeMap<EntryHash, Instant>,
}

impl WaitClocks {
    /// Keep exactly the waits in `live`: a new one is first seen at `now`, one that is gone
    /// is forgotten, and a wait still there keeps its first instant.
    pub fn observe(&mut self, now: Instant, live: &BTreeSet<EntryHash>) {
        self.first.retain(|wait, _| live.contains(wait));
        for wait in live {
            self.first.entry(*wait).or_insert(now);
        }
    }

    /// When this host first saw `wait`.
    #[must_use]
    pub fn first_seen(&self, wait: &EntryHash) -> Option<Instant> {
        self.first.get(wait).copied()
    }

    /// How long this host has seen `wait`.
    #[must_use]
    pub fn age(&self, wait: &EntryHash, now: Instant) -> Option<Duration> {
        self.first_seen(wait)
            .map(|first| now.saturating_duration_since(first))
    }
}

/// Whether `peer` is a current member with a wait of its current membership that is not
/// cleared. One wait covers every item the member holds.
fn holds_wait(projection: &Projection, peer: &PeerId) -> bool {
    let Some(member) = projection.current_member(peer) else {
        return false;
    };
    projection
        .approval_waits()
        .iter()
        .any(|wait| !wait.cleared && wait.owner == *peer && wait.membership == member.membership)
}

/// The deadlock condition: some item is taken, and every holder of a taken item has at least
/// one uncleared wait. An empty set of taken items is never a deadlock.
#[must_use]
pub fn all_taken_wait(projection: &Projection) -> bool {
    let holders: BTreeSet<&PeerId> = projection
        .items()
        .iter()
        .filter_map(|item| match &item.state {
            ItemState::Taken { holder, .. } => Some(holder),
            _ => None,
        })
        .collect();
    !holders.is_empty() && holders.iter().all(|holder| holds_wait(projection, holder))
}

/// The uncleared waits of current members.
fn live_waits(projection: &Projection) -> BTreeSet<EntryHash> {
    projection
        .approval_waits()
        .iter()
        .filter(|wait| {
            !wait.cleared
                && projection
                    .current_member(&wait.owner)
                    .is_some_and(|member| member.membership == wait.membership)
        })
        .map(|wait| wait.entry)
        .collect()
}

/// Whether a stored entry of `kind` can change [`all_taken_wait`] or the live waits. A
/// `forked` placement always can: it voids a feed from the fork on.
#[must_use]
pub(super) fn may_change_waits(kind: Kind, forked: bool) -> bool {
    forked
        || !matches!(
            kind,
            Kind::Genesis
                | Kind::Invite
                | Kind::Terms
                | Kind::Refused
                | Kind::Chat
                | Kind::Mediator
                | Kind::Summary
                | Kind::CloseProposal
                | Kind::Wake
                | Kind::Item
                | Kind::DiscussionClose
                | Kind::Bundle
                | Kind::BundleAccept
                | Kind::Decision
                | Kind::FallbackPermission
                | Kind::FallbackApplied
                | Kind::Spend
                | Kind::Limit
                | Kind::LimitReached
                | Kind::ForceClose
                | Kind::Reopen
                | Kind::Hold
                | Kind::HoldRelease
        )
}

/// Both clocks of one room on this host, with the time they read.
pub(super) struct ApprovalClocks {
    now: Now,
    deadlock: DeadlockClock,
    waits: WaitClocks,
}

impl std::fmt::Debug for ApprovalClocks {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("ApprovalClocks")
            .field("deadlock", &self.deadlock)
            .field("waits", &self.waits)
            .finish_non_exhaustive()
    }
}

impl ApprovalClocks {
    pub(super) fn new(now: Now) -> Self {
        Self {
            now,
            deadlock: DeadlockClock::default(),
            waits: WaitClocks::default(),
        }
    }

    /// Observe one accepted state of the room at the clock's time now.
    pub(super) fn observe(&mut self, projection: &Projection) {
        let now = (self.now)();
        self.deadlock.observe(now, all_taken_wait(projection));
        self.waits.observe(now, &live_waits(projection));
    }

    pub(super) fn deadlock(&self) -> &DeadlockClock {
        &self.deadlock
    }

    /// The next instant the deadlock rule changes by itself.
    pub(super) fn next_boundary(&self) -> Option<Instant> {
        self.deadlock
            .boundary()
            .filter(|boundary| *boundary > (self.now)())
    }
}

impl RoomHost {
    /// Open `room` with this host's monotonic clock injected into its approval clocks.
    pub(super) fn open_store(&self, room: &RoomId) -> Result<RoomStore, StoreError> {
        let clock = Arc::clone(&self.clock);
        RoomStore::open_clocked(
            self.data_dir(),
            room,
            Arc::new(move || skewed_now(clock.now())),
        )
    }

    /// Whether the deadlock condition of `room` has held here for [`DEADLOCK_AFTER`] at `now`.
    /// `false` for a room this host has not opened or whose profile has no approvals. Takes the
    /// host's room lock: never call it while holding that lock.
    pub(super) fn approval_clock_eligible(&self, room: &RoomId, now: Instant) -> bool {
        self.stores
            .lock()
            .get(room)
            .is_some_and(|store| store.deadlock_eligible_at(now))
    }

    /// The instant the deadlock rule of `room` next changes by itself, after `now`: when the
    /// clock reaches its threshold. `None` while the clock does not run or the room is not open.
    /// Takes the host's room lock.
    pub fn approval_boundary(&self, room: &RoomId, now: Instant) -> Option<Instant> {
        self.stores
            .lock()
            .get(room)
            .and_then(|store| store.approval_boundary())
            .filter(|boundary| *boundary > now)
    }

    /// This host's own fallback setting for `room`, kept beside its binding. Missing is off.
    /// Takes the host's room lock and may open the room: never call it while holding that lock.
    pub fn local_fallback_on(&self, room: &RoomId) -> bool {
        let mut stores = self.stores.lock();
        self.open_cached(&mut stores, room)
            .is_ok_and(|store| store.fallback_local())
    }

    /// `view` with what this host itself holds of the fallback: its own switch and how long it
    /// has watched the room stuck. Local observation, never a record fact. A room not open here
    /// keeps the record's part alone. Takes the host's room lock.
    pub(super) fn with_approvals(&self, mut view: RoomView) -> RoomView {
        let now = skewed_now(self.mono_now());
        if let Some(store) = self.stores.lock().get(&view.room) {
            view.approvals.local = store.fallback_local();
            let held = store.deadlock_held(now);
            view.approvals.deadlock_secs = held.map(|held| held.as_secs());
            view.approvals.deadlock_eligible = store.deadlock_eligible_at(now);
        }
        view
    }
}
