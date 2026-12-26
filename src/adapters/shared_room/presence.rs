//! Who is reachable from here, and what that says about a room's attendance (Story 28.8, A6).
//!
//! Presence is this host's own observation, kept in memory only: a frame from a member, or an
//! answer to one of this host's sends, is a sighting; a send that did not reach the member
//! (the transport failed, the wait ran out, no answer came) is a failure. Nothing here is
//! signed, stored or forwarded, and **nothing reads it but the surfaces**: not the fold, not the
//! store, not admission, not the join half. A room is never given or denied a right because a
//! member was or was not seen. That is the whole point of keeping it apart from the record
//! (AD-2802: authority is the record's alone).
//!
//! # What is shown
//!
//! [`Reach`] per member: `Unknown` before a first observation and after a restart (a restart
//! forgets everything, so no elapsed time is ever claimed that was not watched); `Reachable`
//! after a sighting; `Unreachable` only after [`FAILED_PROBES_TO_FLIP`] failures in a row, so
//! one lost frame flips nothing.
//!
//! [`standing`] folds that into one band for the viewing host: `Normal`, `Acting` (the
//! creator is away and a co-operator is there: the room is attended) or `Unattended` (no
//! authority holder is reachable from here). A member nobody has observed is given the
//! benefit of the doubt: `Unknown` is never "away".
//!
//! Rooms of a profile that has no co-operators never leave `Normal`: their screens are what
//! they were.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::fold::{MemberState, Phase, Projection, Role};
use super::object::RoomId;
use super::profile::{Kind, Profile};
use crate::domain::models::PeerId;

/// How long an authority holder may go unheard before this host asks it something.
pub const PROBE_INTERVAL: Duration = Duration::from_secs(30);
/// Failures in a row after which a member counts unreachable: two probes.
pub const FAILED_PROBES_TO_FLIP: u32 = 2;

/// Whether one member can be reached from this host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Never observed since this host started.
    Unknown,
    Reachable,
    /// The sends failed [`FAILED_PROBES_TO_FLIP`] times or more in a row, the first `for_` ago.
    Unreachable {
        for_: Duration,
    },
}

/// The band a viewing host shows for a room's attendance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Standing {
    #[default]
    Normal,
    /// The creator is away and a co-operator is there; the room keeps working.
    Acting,
    /// No authority holder is reachable from here.
    Unattended,
}

#[derive(Clone, Copy, Debug, Default)]
struct Seen {
    heard: Option<Instant>,
    /// When the current run of failures began, and how many there have been.
    failing: Option<(Instant, u32)>,
}

/// What this host has observed of each member of each room. Memory only.
#[derive(Debug, Default)]
pub struct Presence {
    seen: Mutex<HashMap<(RoomId, PeerId), Seen>>,
}

impl Presence {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `peer` was seen: a frame from it arrived, or a send to it was answered.
    pub fn heard(&self, room: &RoomId, peer: &PeerId, now: Instant) {
        let mut seen = self.seen.lock();
        let held = seen.entry((*room, peer.clone())).or_default();
        held.heard = Some(now);
        held.failing = None;
    }

    /// A send to `peer` did not reach it.
    pub fn failed(&self, room: &RoomId, peer: &PeerId, now: Instant) {
        let mut seen = self.seen.lock();
        let held = seen.entry((*room, peer.clone())).or_default();
        held.failing = Some(match held.failing {
            Some((since, count)) => (since, count.saturating_add(1)),
            None => (now, 1),
        });
    }

    #[must_use]
    pub fn reach(&self, room: &RoomId, peer: &PeerId, now: Instant) -> Reach {
        let seen = self.seen.lock();
        let Some(held) = seen.get(&(*room, peer.clone())) else {
            return Reach::Unknown;
        };
        match held.failing {
            Some((since, count)) if count >= FAILED_PROBES_TO_FLIP => Reach::Unreachable {
                for_: now.saturating_duration_since(since),
            },
            // One failure after a sighting is a lost frame, not an absence.
            _ if held.heard.is_some() => Reach::Reachable,
            _ => Reach::Unknown,
        }
    }

    /// When `peer` was last seen, if it was.
    #[must_use]
    pub fn last_heard(&self, room: &RoomId, peer: &PeerId) -> Option<Instant> {
        self.seen
            .lock()
            .get(&(*room, peer.clone()))
            .and_then(|held| held.heard)
    }

    /// Forget everything: rooms went off, so no observation is kept.
    pub fn clear(&self) {
        self.seen.lock().clear();
    }
}

/// Whether rooms of `version` have co-operators, and so have attendance at all.
#[must_use]
pub fn has_attendance(version: u16) -> bool {
    Profile::for_genesis(version).is_ok_and(|profile| profile.has(Kind::CoopAppoint))
}

/// The band for a host holding `role`, given what it can see of the authority holders.
///
/// The creator is never anything but `Normal`; a co-operator acts for the room while the
/// creator is away; a member sees the room acting while a co-operator is there and unattended
/// while none is.
#[must_use]
pub fn standing_for(role: Role, creator_away: bool, co_operator_present: bool) -> Standing {
    match role {
        Role::Creator => Standing::Normal,
        _ if !creator_away => Standing::Normal,
        Role::CoOperator => Standing::Acting,
        Role::Member if co_operator_present => Standing::Acting,
        Role::Member => Standing::Unattended,
    }
}

/// The band `me` shows for the room `projection` folds, from what `presence` observed at `now`.
/// Read by surfaces only.
#[must_use]
pub fn standing(
    projection: &Projection,
    me: &PeerId,
    presence: &Presence,
    now: Instant,
) -> Standing {
    if !has_attendance(projection.version()) || !matches!(projection.phase(), Phase::Active) {
        return Standing::Normal;
    }
    let Some(role) = projection.role_of(me) else {
        return Standing::Normal;
    };
    let room = projection.room();
    let away = |peer: &PeerId| matches!(presence.reach(room, peer, now), Reach::Unreachable { .. });
    let co_operator_present = projection.members().iter().any(|member| {
        member.state == MemberState::Current
            && member.peer != *me
            && matches!(projection.role_of(&member.peer), Some(Role::CoOperator))
            && !away(&member.peer)
    });
    // The creator the room has now: the one after the last succession.
    standing_for(role, away(projection.creator()), co_operator_present)
}

/// The current members other than `me` that are unreachable from here, in roster order.
#[must_use]
pub fn unreachable_members(
    projection: &Projection,
    me: &PeerId,
    presence: &Presence,
    now: Instant,
) -> Vec<PeerId> {
    if !has_attendance(projection.version()) {
        return Vec::new();
    }
    projection
        .members()
        .iter()
        .filter(|member| member.state == MemberState::Current && member.peer != *me)
        .filter(|member| {
            matches!(
                presence.reach(projection.room(), &member.peer, now),
                Reach::Unreachable { .. }
            )
        })
        .map(|member| member.peer.clone())
        .collect()
}

/// The authority holders of a room other than `me`: the creator and the co-operators that are
/// current members. Empty for a room of a profile without co-operators or one that is not
/// active.
#[must_use]
pub fn authority_holders(projection: &Projection, me: &PeerId) -> Vec<PeerId> {
    if !has_attendance(projection.version()) || !matches!(projection.phase(), Phase::Active) {
        return Vec::new();
    }
    projection
        .members()
        .iter()
        .filter(|member| member.state == MemberState::Current && member.peer != *me)
        .filter(|member| {
            matches!(
                projection.role_of(&member.peer),
                Some(Role::Creator | Role::CoOperator)
            )
        })
        .map(|member| member.peer.clone())
        .collect()
}

#[cfg(test)]
#[path = "presence_tests.rs"]
mod tests;
