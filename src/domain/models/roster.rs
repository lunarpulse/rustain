//! The roster one operator reads (Story 26.5, U3): every agent, local and remote, and which of
//! them needs the operator.
//!
//! A roster is a *join* of facts that different sources own: who is paired, what the local
//! children are doing, what a paired host reported about its session (a word, never an
//! authority), the asks and held messages the paired conversation holds for the operator, and
//! the dialogs a guest link really offered. Each source is replaced as a whole at its own
//! watermark, so one source resetting never erases or duplicates another's facts.
//!
//! Two rules decide everything the operator is told:
//!
//! * **Status is not authority.** A reported `blocked` is shown as waiting. Only a target the
//!   operator can really act on (an ask, a held message, an offered dialog, an uninspected
//!   failure, a local child's own ask) puts an agent under NEEDS YOU, and an agent counts once
//!   however many targets it owns.
//! * **Targets are exact.** A target names the one thing to open or answer, by a key that does
//!   not move when rows reorder, with the generation it was seen at.
//!
//! This module is pure: no clock, no I/O, no wire. The daemon feeds it and sends its view.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::AgentId;

/// The most rows a writer's view lists; the tally always counts everything.
pub const MAX_ROWS: usize = 256;
/// The most targets a view carries (so a target past the row cap can still be jumped to).
pub const MAX_TARGETS: usize = 1024;

/// Who a row is. A remote row is one paired host (its session instance when known).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum RosterKey {
    Local {
        agent_id: AgentId,
    },
    Remote {
        peer: String,
        incarnation: Option<u64>,
    },
    /// One actionable item of a shared room (Story 28.6): its own row, so the item is counted
    /// and jumped to once and an agent's row is never moved by it.
    Room {
        room: String,
        entry: String,
        /// On the wire `item`: `kind` is the tag of the enum.
        #[serde(rename = "item")]
        kind: RoomTargetKind,
    },
}

/// What a room item is, in the order the operator's attention goes to them: an approval of the
/// operator's own agent first, an invite last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RoomTargetKind {
    /// A call of this operator's own agent waits for its approval (`entry` is the call's id).
    OwnApproval,
    Bundle,
    Conflict,
    Disagreement,
    /// The creator may answer a member's waiting call.
    Fallback,
    /// A mediator proposes closing a discussion this operator opened.
    CloseProposal,
    Invite,
}

impl RoomTargetKind {
    /// The word a row says of this kind.
    #[must_use]
    pub const fn status(self) -> &'static str {
        match self {
            Self::OwnApproval => "your agent waits for approval",
            Self::Bundle => "bundle to decide",
            Self::Conflict => "conflict to decide",
            Self::Disagreement => "disagreement to decide",
            Self::Fallback => "a member's call waits for you",
            Self::CloseProposal => "close this discussion?",
            Self::Invite => "room invite",
        }
    }

    /// A short token for keys and row ids.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::OwnApproval => "approval",
            Self::Bundle => "bundle",
            Self::Conflict => "conflict",
            Self::Disagreement => "disagreement",
            Self::Fallback => "fallback",
            Self::CloseProposal => "proposal",
            Self::Invite => "invite",
        }
    }
}

/// The stable identity of one thing to act on. It does not change when rows reorder.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TargetKey(pub String);

/// What a target is, exactly.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum TargetRef {
    /// A local child (its window), or one failed attempt of it.
    Child {
        agent_id: AgentId,
        attempt: Option<String>,
    },
    /// An ask a paired peer is waiting on this operator to answer.
    Thread { peer: String, ask: String },
    /// A message a paired peer sent that waits for this operator's release or discard.
    Held { peer: String, message: String },
    /// One dialog a guest link really offered this operator (the ordinary offer, not a status).
    Decision {
        request_id: String,
        offer_id: String,
    },
    /// A paired peer's conversation, opened from its row when nothing in it waits for the
    /// operator.
    Conversation { peer: String },
    /// One item of a shared room that waits for this operator: opened as the room's own card.
    /// `entry` names the exact thing (a hash; for an own approval, the call's id), so a
    /// replacement is another target.
    Room {
        room: String,
        entry: String,
        /// On the wire `item`: `kind` is the tag of the enum.
        #[serde(rename = "item")]
        kind: RoomTargetKind,
    },
}

/// One part of a key, length first, so no two different part lists make the same key text
/// whatever characters the parts hold.
fn part(text: &str) -> String {
    format!("{}:{text}", text.len())
}

impl TargetRef {
    #[must_use]
    pub fn key(&self) -> TargetKey {
        TargetKey(match self {
            Self::Child { agent_id, attempt } => format!(
                "child|{}|{}",
                part(agent_id.as_str()),
                part(attempt.as_deref().unwrap_or(""))
            ),
            Self::Thread { peer, ask } => format!("ask|{}|{}", part(peer), part(ask)),
            Self::Held { peer, message } => format!("held|{}|{}", part(peer), part(message)),
            Self::Decision {
                request_id,
                offer_id,
            } => format!("offer|{}|{}", part(request_id), part(offer_id)),
            Self::Conversation { peer } => format!("talk|{}", part(peer)),
            Self::Room { room, entry, kind } => {
                format!("room|{}|{}|{}", kind.token(), part(room), part(entry))
            }
        })
    }
}

/// One thing an agent waits on the operator for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RosterTarget {
    pub key: TargetKey,
    pub target: TargetRef,
    pub owner: RosterKey,
    pub label: String,
    /// Unix millis the wait began (not the last refresh).
    pub since: Option<i64>,
    /// The version the target was seen at; an act names it and is refused when it moved.
    pub generation: u64,
}

/// The groups of the roster, in display order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RosterGroup {
    NeedsYou,
    Waiting,
    Working,
    Finished,
    /// A paired host that is not reporting (never did, or not heard from in time): listed
    /// below the four groups, counted in none of them.
    Unreported,
}

/// One agent of the roster.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RosterRow {
    pub key: RosterKey,
    pub label: String,
    pub remote: bool,
    pub group: RosterGroup,
    /// One word: `working`, `waiting`, `finished`, `failed`, `blocked`, `paired`.
    pub status: String,
    /// A reported reason word, for a remote row; never an ask or a path.
    pub reason: Option<String>,
    pub spend: Option<String>,
    pub waiting_since: Option<i64>,
    /// The name of the shared room a paired peer's agent is a member of (no row of its own:
    /// the row only says it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_room: Option<String>,
    /// A remote report no fresh subscription confirms: labelled history, asks for nothing.
    pub stale: bool,
    /// The targets this agent owns, in jump order. Empty when nothing is actionable.
    pub targets: Vec<TargetKey>,
    /// What Enter opens on this row: a local child's window, always; a remote row has none
    /// unless it owns a target.
    pub open: Option<TargetRef>,
}

/// How many agents stand in each group: always the whole roster's, never the listed rows'.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RosterTally {
    pub needs_you: usize,
    pub waiting: usize,
    pub working: usize,
    pub finished: usize,
    pub total: usize,
}

/// The roster as one attachment may see it. A read-only mirror is sent the tally alone
/// (`rows` and `targets` absent): it holds nothing it could name or act on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RosterView {
    /// One per daemon run; a change tells a client its older frames are another run's.
    pub epoch: u64,
    /// Grows with every change of what is shown; a frame at or below the last seen is old.
    pub seq: u64,
    pub rows: Option<Vec<RosterRow>>,
    pub targets: Option<Vec<RosterTarget>>,
    pub tally: RosterTally,
    /// How many agents the rows leave out (the tally is whole).
    #[serde(default)]
    pub omitted: usize,
}

impl RosterView {
    /// What a read-only mirror is told: the counts, no row, key, label or target.
    #[must_use]
    pub fn for_mirror(&self) -> Self {
        Self {
            epoch: self.epoch,
            seq: self.seq,
            rows: None,
            targets: None,
            tally: self.tally,
            omitted: 0,
        }
    }
}

// ---- the facts ----------------------------------------------------------------------------

/// One paired peer, qualified to appear in the roster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairFact {
    pub peer: String,
    pub label: String,
}

/// What a local child is doing, in the words the roster groups by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildState {
    Working,
    /// Parked on a question for the operator (or a peer's inbound ask).
    Asking,
    /// Waiting on something that is not the operator.
    WaitingOther,
    Finished,
    /// A failed attempt; `settled` once this operator has inspected that attempt.
    Failed {
        settled: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildFact {
    pub agent_id: AgentId,
    pub label: String,
    pub state: ChildState,
    pub spend: Option<String>,
    pub waiting_since: Option<i64>,
    /// The failed attempt's key text, when `state` is `Failed`.
    pub attempt: Option<String>,
    pub generation: u64,
    /// `Some(peer)` when this node is a paired peer's (ownership `Peer`), not this daemon's own
    /// child: it is shown as that peer's row, never as a `local` one.
    pub peer: Option<String>,
}

/// What a paired host reported about a session of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RemoteWord {
    Finished,
    Failed,
    Blocked,
    Working,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusFact {
    pub peer: String,
    pub incarnation: Option<u64>,
    pub word: RemoteWord,
    pub reason: Option<String>,
    pub stale: bool,
    pub spend: Option<String>,
}

/// An ask a paired peer put to this operator and waits on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskFact {
    pub peer: String,
    pub ask: String,
    pub since: Option<i64>,
    pub generation: u64,
}

/// A message a paired peer sent that waits for release or discard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldFact {
    pub peer: String,
    pub message: String,
    pub since: Option<i64>,
    pub generation: u64,
}

/// One dialog a guest link really offered this operator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferFact {
    pub peer: String,
    pub request_id: String,
    pub offer_id: String,
    /// What the row says of the dialog: `permission (control link)`. Never its text.
    pub summary: String,
    pub since: Option<i64>,
    pub generation: u64,
}

/// One item of a shared room that waits for this operator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomItemFact {
    pub room: String,
    pub room_name: String,
    pub kind: RoomTargetKind,
    pub entry: String,
    /// What it is, in words the room's members cannot make look like this program's own.
    pub label: String,
    pub since: Option<i64>,
    pub generation: u64,
}

/// The strongest thing the room says of a member's agent (the order of the room page's own
/// list: its limit, an approval nobody answers, a held wake, a naming, work, nothing).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoomMateState {
    AtLimit,
    /// A call of its agent waits for its operator, who has not answered.
    WaitingOnApproval,
    HeldWakeLimit,
    Named,
    /// Its agent holds an item (`#09cc`) and has not contributed.
    Working(Option<String>),
    Quiet,
}

/// A member of a shared room that is also a paired peer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomMate {
    pub peer: String,
    pub room_name: String,
    pub state: RoomMateState,
}

/// What shared rooms contribute to the roster: the items that wait for this operator, and
/// which paired peers are in a room with it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoomRosterFacts {
    pub items: Vec<RoomItemFact>,
    pub mates: Vec<RoomMate>,
}

/// The facts of one source, replacing whatever that source held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceFacts {
    Pairs(Vec<PairFact>),
    Children(Vec<ChildFact>),
    Status(Vec<StatusFact>),
    Asks(Vec<AskFact>),
    Held(Vec<HeldFact>),
    Offers(Vec<OfferFact>),
    Rooms(RoomRosterFacts),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Slot {
    Pairs,
    Children,
    Status,
    Asks,
    Held,
    Offers,
    Rooms,
}

impl SourceFacts {
    fn slot(&self) -> Slot {
        match self {
            Self::Pairs(_) => Slot::Pairs,
            Self::Children(_) => Slot::Children,
            Self::Status(_) => Slot::Status,
            Self::Asks(_) => Slot::Asks,
            Self::Held(_) => Slot::Held,
            Self::Offers(_) => Slot::Offers,
            Self::Rooms(_) => Slot::Rooms,
        }
    }
}

/// One source's whole facts at its own watermark. A watermark below the source's last is old
/// news and changes nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopedRosterEvent {
    pub watermark: u64,
    pub facts: SourceFacts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RosterChange {
    /// The shown roster is the same as before.
    Unchanged,
    /// What the operator is shown changed.
    Changed,
    /// The event was older than its source's last and was dropped.
    Old,
}

// ---- the projection -----------------------------------------------------------------------

#[derive(Default)]
struct Facts {
    pairs: Vec<PairFact>,
    children: Vec<ChildFact>,
    status: Vec<StatusFact>,
    asks: Vec<AskFact>,
    held: Vec<HeldFact>,
    offers: Vec<OfferFact>,
    rooms: RoomRosterFacts,
}

/// The join. Holds each source's last facts and the rows built from them.
#[derive(Default)]
pub struct RosterProjection {
    marks: BTreeMap<Slot, u64>,
    facts: Facts,
    rows: Vec<RosterRow>,
    targets: Vec<RosterTarget>,
    tally: RosterTally,
}

/// Where a row stands among the others of its group: the items of a room first, in the order of
/// their kinds (the operator's attention order); every other row keeps the group's own order.
fn room_rank(key: &RosterKey) -> u8 {
    match key {
        RosterKey::Room { kind, .. } => *kind as u8,
        _ => u8::MAX,
    }
}

fn group_rank(group: RosterGroup) -> u8 {
    match group {
        RosterGroup::NeedsYou => 0,
        RosterGroup::Waiting => 1,
        RosterGroup::Working => 2,
        RosterGroup::Finished => 3,
        RosterGroup::Unreported => 4,
    }
}

impl RosterProjection {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the source `event` is about, when its watermark is not older than that
    /// source's last. Other sources are never touched.
    pub fn apply(&mut self, event: ScopedRosterEvent) -> RosterChange {
        let slot = event.facts.slot();
        if self
            .marks
            .get(&slot)
            .is_some_and(|mark| event.watermark < *mark)
        {
            return RosterChange::Old;
        }
        self.marks.insert(slot, event.watermark);
        match event.facts {
            SourceFacts::Pairs(facts) => self.facts.pairs = facts,
            SourceFacts::Children(facts) => self.facts.children = facts,
            SourceFacts::Status(facts) => self.facts.status = facts,
            SourceFacts::Asks(facts) => self.facts.asks = facts,
            SourceFacts::Held(facts) => self.facts.held = facts,
            SourceFacts::Offers(facts) => self.facts.offers = facts,
            SourceFacts::Rooms(facts) => self.facts.rooms = facts,
        }
        let (rows, targets, tally) = self.build();
        if rows == self.rows && targets == self.targets && tally == self.tally {
            return RosterChange::Unchanged;
        }
        (self.rows, self.targets, self.tally) = (rows, targets, tally);
        RosterChange::Changed
    }

    /// The whole roster, in display order, bounded for a writer.
    #[must_use]
    pub fn view(&self, epoch: u64, seq: u64) -> RosterView {
        let listed = self.rows.len().min(MAX_ROWS);
        RosterView {
            epoch,
            seq,
            rows: Some(self.rows[..listed].to_vec()),
            targets: Some(self.targets.iter().take(MAX_TARGETS).cloned().collect()),
            tally: self.tally,
            omitted: self.rows.len() - listed,
        }
    }

    #[must_use]
    pub fn tally(&self) -> RosterTally {
        self.tally
    }

    #[must_use]
    pub fn target(&self, key: &TargetKey) -> Option<&RosterTarget> {
        self.targets.iter().find(|target| &target.key == key)
    }

    /// The target after `after` in jump order, wrapping; the first when `after` is `None` or
    /// is gone. `None` only when nothing is actionable.
    #[must_use]
    pub fn next_target(&self, after: Option<&TargetKey>) -> Option<&TargetKey> {
        let at = after
            .and_then(|key| self.targets.iter().position(|target| &target.key == key))
            .map_or(0, |at| at + 1);
        self.targets
            .get(at)
            .or_else(|| self.targets.first())
            .map(|target| &target.key)
    }

    fn build(&self) -> (Vec<RosterRow>, Vec<RosterTarget>, RosterTally) {
        let mut built: Vec<(RosterRow, Vec<RosterTarget>)> = Vec::new();
        let mut node_peers: BTreeSet<&str> = BTreeSet::new();
        for child in &self.facts.children {
            match &child.peer {
                None => built.push(local_row(child)),
                // A peer that is paired has its own row; any other peer's node is one row of
                // that peer, however many nodes it has.
                Some(peer)
                    if !self.facts.pairs.iter().any(|pair| pair.peer == *peer)
                        && node_peers.insert(peer) =>
                {
                    built.push(peer_node_row(child, peer));
                }
                Some(_) => {}
            }
        }
        for pair in &self.facts.pairs {
            built.push(self.remote_row(pair));
        }
        for item in &self.facts.rooms.items {
            built.push(room_row(item));
        }
        built.sort_by(|(a, _), (b, _)| {
            (
                group_rank(a.group),
                room_rank(&a.key),
                a.waiting_since.is_none(),
                a.waiting_since,
                &a.key,
            )
                .cmp(&(
                    group_rank(b.group),
                    room_rank(&b.key),
                    b.waiting_since.is_none(),
                    b.waiting_since,
                    &b.key,
                ))
        });
        let mut tally = RosterTally::default();
        let mut rows = Vec::with_capacity(built.len());
        let mut targets = Vec::new();
        for (row, owned) in built {
            let counted = match row.group {
                RosterGroup::NeedsYou => &mut tally.needs_you,
                RosterGroup::Waiting => &mut tally.waiting,
                RosterGroup::Working => &mut tally.working,
                RosterGroup::Finished => &mut tally.finished,
                RosterGroup::Unreported => {
                    targets.extend(owned);
                    rows.push(row);
                    continue;
                }
            };
            *counted += 1;
            tally.total += 1;
            targets.extend(owned);
            rows.push(row);
        }
        (rows, targets, tally)
    }

    /// One row for a paired peer: its report as a word, and every target of that peer. A
    /// target of a peer that is no longer paired is never built (the caller only asks for
    /// paired peers), so a revoked pairing takes its details with it.
    fn remote_row(&self, pair: &PairFact) -> (RosterRow, Vec<RosterTarget>) {
        let status = self
            .facts
            .status
            .iter()
            .filter(|fact| fact.peer == pair.peer)
            .max_by_key(|fact| (!fact.stale, fact.word));
        let key = RosterKey::Remote {
            peer: pair.peer.clone(),
            incarnation: status.and_then(|fact| fact.incarnation),
        };
        let mut owned: Vec<RosterTarget> = Vec::new();
        for ask in self.facts.asks.iter().filter(|ask| ask.peer == pair.peer) {
            let target = TargetRef::Thread {
                peer: ask.peer.clone(),
                ask: ask.ask.clone(),
            };
            owned.push(target_of(
                target,
                &key,
                &pair.label,
                ask.since,
                ask.generation,
            ));
        }
        for held in self.facts.held.iter().filter(|held| held.peer == pair.peer) {
            let target = TargetRef::Held {
                peer: held.peer.clone(),
                message: held.message.clone(),
            };
            owned.push(target_of(
                target,
                &key,
                &pair.label,
                held.since,
                held.generation,
            ));
        }
        for offer in self
            .facts
            .offers
            .iter()
            .filter(|offer| offer.peer == pair.peer)
        {
            let target = TargetRef::Decision {
                request_id: offer.request_id.clone(),
                offer_id: offer.offer_id.clone(),
            };
            owned.push(target_of(
                target,
                &key,
                &pair.label,
                offer.since,
                offer.generation,
            ));
        }
        owned.sort_by(|a, b| {
            (a.since.is_none(), a.since, &a.key).cmp(&(b.since.is_none(), b.since, &b.key))
        });
        let waiting_since = owned.iter().filter_map(|target| target.since).min();
        let (group, word, reason, stale, spend) = match status {
            Some(fact) if fact.stale => (
                RosterGroup::Unreported,
                format!("unreachable (last report: {})", last_word(fact.word)),
                None,
                true,
                None,
            ),
            Some(fact) => match fact.word {
                RemoteWord::Working => (
                    RosterGroup::Working,
                    "working".to_owned(),
                    None,
                    false,
                    fact.spend.clone(),
                ),
                RemoteWord::Blocked => (
                    RosterGroup::Waiting,
                    waiting_words(fact.reason.as_deref()),
                    fact.reason.clone(),
                    false,
                    fact.spend.clone(),
                ),
                RemoteWord::Failed => (
                    RosterGroup::Finished,
                    "failed".to_owned(),
                    fact.reason.clone(),
                    false,
                    fact.spend.clone(),
                ),
                RemoteWord::Finished => (
                    RosterGroup::Finished,
                    "finished".to_owned(),
                    None,
                    false,
                    fact.spend.clone(),
                ),
            },
            None => (
                RosterGroup::Unreported,
                "state not reported".to_owned(),
                None,
                false,
                None,
            ),
        };
        let word = match self
            .facts
            .offers
            .iter()
            .find(|offer| offer.peer == pair.peer && !offer.summary.is_empty())
        {
            Some(offer) => offer.summary.clone(),
            None => word,
        };
        // The room knows more than the pairing report about an agent that is in it: an approval
        // nobody answers puts it under WAITING ON SOMEONE ELSE, held work under WORKING. It is
        // the room's word, so it never counts for NEEDS YOU and never overrides an unreachable
        // host.
        let mate = self
            .facts
            .rooms
            .mates
            .iter()
            .find(|mate| mate.peer == pair.peer);
        let (group, word) = match mate.map(|mate| &mate.state) {
            Some(_) if stale => (group, word),
            Some(RoomMateState::WaitingOnApproval) => (
                RosterGroup::Waiting,
                "in room: waiting on approval, operator not answering".to_owned(),
            ),
            Some(RoomMateState::Working(item)) if group != RosterGroup::Waiting => (
                RosterGroup::Working,
                match item {
                    Some(item) => format!("in room: working on {item}"),
                    None => "in room: working".to_owned(),
                },
            ),
            _ => (group, word),
        };
        // Only a real target moves a remote agent under NEEDS YOU; its reported word never does.
        let group = if owned.is_empty() {
            group
        } else {
            RosterGroup::NeedsYou
        };
        let row = RosterRow {
            key,
            label: pair.label.clone(),
            remote: true,
            group,
            status: word,
            reason,
            spend,
            waiting_since,
            stale,
            in_room: mate.map(|mate| mate.room_name.clone()),
            targets: owned.iter().map(|target| target.key.clone()).collect(),
            open: Some(owned.first().map_or_else(
                || TargetRef::Conversation {
                    peer: pair.peer.clone(),
                },
                |target| target.target.clone(),
            )),
        };
        (row, owned)
    }
}

/// What a host that reported `blocked` is said to be waiting for. Its reason is the host's
/// claim; no control link is implied.
fn waiting_words(reason: Option<&str>) -> String {
    match reason {
        Some("permission") => "waiting for its operator: a permission (no control link)".to_owned(),
        Some("question") => "waiting for its operator: a question".to_owned(),
        Some("peer") => "waiting for its operator: another agent".to_owned(),
        Some("error") => "waiting for its operator: an error".to_owned(),
        _ => "waiting for its operator".to_owned(),
    }
}

fn last_word(word: RemoteWord) -> &'static str {
    match word {
        RemoteWord::Finished => "finished",
        RemoteWord::Failed => "failed",
        RemoteWord::Blocked => "blocked",
        RemoteWord::Working => "working",
    }
}

fn target_of(
    target: TargetRef,
    owner: &RosterKey,
    label: &str,
    since: Option<i64>,
    generation: u64,
) -> RosterTarget {
    RosterTarget {
        key: target.key(),
        target,
        owner: owner.clone(),
        label: label.to_owned(),
        since,
        generation,
    }
}

/// The row of one room item: always under NEEDS YOU, owning exactly its one target.
fn room_row(item: &RoomItemFact) -> (RosterRow, Vec<RosterTarget>) {
    let key = RosterKey::Room {
        room: item.room.clone(),
        entry: item.entry.clone(),
        kind: item.kind,
    };
    let target = TargetRef::Room {
        room: item.room.clone(),
        entry: item.entry.clone(),
        kind: item.kind,
    };
    let owned = vec![target_of(
        target.clone(),
        &key,
        &item.room_name,
        item.since,
        item.generation,
    )];
    let row = RosterRow {
        key,
        label: format!("{}: {}", item.room_name, item.label),
        remote: false,
        group: RosterGroup::NeedsYou,
        status: item.kind.status().to_owned(),
        reason: None,
        spend: None,
        waiting_since: item.since,
        stale: false,
        in_room: None,
        targets: owned.iter().map(|owned| owned.key.clone()).collect(),
        open: Some(target),
    };
    (row, owned)
}

impl RosterRow {
    /// Whether this row is an item of a shared room rather than an agent.
    #[must_use]
    pub fn is_room_item(&self) -> bool {
        matches!(self.key, RosterKey::Room { .. })
    }
}

/// The row of a peer's node that no pairing row stands for: `remote`, with no target, so it can
/// be neither jumped to as an ask nor instructed, and it never counts under NEEDS YOU.
fn peer_node_row(child: &ChildFact, peer: &str) -> (RosterRow, Vec<RosterTarget>) {
    let (group, status) = match child.state {
        ChildState::Working => (RosterGroup::Working, "working"),
        ChildState::Asking | ChildState::WaitingOther => (RosterGroup::Waiting, "waiting"),
        ChildState::Finished => (RosterGroup::Finished, "finished"),
        ChildState::Failed { .. } => (RosterGroup::Finished, "failed"),
    };
    let row = RosterRow {
        key: RosterKey::Remote {
            peer: peer.to_owned(),
            incarnation: None,
        },
        label: child.label.clone(),
        remote: true,
        group,
        status: status.to_owned(),
        reason: None,
        spend: None,
        waiting_since: child.waiting_since,
        stale: false,
        in_room: None,
        targets: Vec::new(),
        open: None,
    };
    (row, Vec::new())
}

fn local_row(child: &ChildFact) -> (RosterRow, Vec<RosterTarget>) {
    let key = RosterKey::Local {
        agent_id: child.agent_id.clone(),
    };
    let (group, status, target) = match child.state {
        ChildState::Working => (RosterGroup::Working, "working", None),
        ChildState::Asking => (
            RosterGroup::NeedsYou,
            "waiting",
            Some(TargetRef::Child {
                agent_id: child.agent_id.clone(),
                attempt: None,
            }),
        ),
        ChildState::WaitingOther => (RosterGroup::Waiting, "waiting", None),
        ChildState::Finished => (RosterGroup::Finished, "finished", None),
        ChildState::Failed { settled: false } => (
            RosterGroup::NeedsYou,
            "failed",
            Some(TargetRef::Child {
                agent_id: child.agent_id.clone(),
                attempt: child.attempt.clone(),
            }),
        ),
        ChildState::Failed { settled: true } => (RosterGroup::Finished, "failed", None),
    };
    let owned: Vec<RosterTarget> = target
        .into_iter()
        .map(|target| {
            target_of(
                target,
                &key,
                &child.label,
                child.waiting_since,
                child.generation,
            )
        })
        .collect();
    let row = RosterRow {
        key,
        label: child.label.clone(),
        remote: false,
        group,
        status: status.to_owned(),
        reason: None,
        spend: child.spend.clone(),
        waiting_since: child.waiting_since,
        stale: false,
        in_room: None,
        targets: owned.iter().map(|target| target.key.clone()).collect(),
        open: Some(owned.first().map_or_else(
            || TargetRef::Child {
                agent_id: child.agent_id.clone(),
                attempt: None,
            },
            |target| target.target.clone(),
        )),
    };
    (row, owned)
}

#[cfg(test)]
#[path = "roster_tests.rs"]
mod tests;
