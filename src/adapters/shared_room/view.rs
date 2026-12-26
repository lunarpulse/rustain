//! The room as a surface reads it (AD-2802, AD-2805; Story 28.1, slice 3 unit C).
//!
//! [`RoomView`] is projected from the fold of the stored record, never kept as state of its
//! own: members with their operator label and state, the terms in force, the invites still
//! waiting, the posts with their author and each member's own record outcome, and the entries
//! the fold voided with their reason. A refusal's sentence lives in [`super::RoomRefusal`];
//! nothing here carries a path or a key.
//!
//! The audience decides how much of that a connection is told. The writer sees all of it. A
//! read-only observer sees the same record but no waiting invite, only how many there are
//! (decisions are the writer's alone). A peer attachment is told nothing at all: the daemon
//! refuses it before it asks for a view.

use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::act::PairedPeer;
use super::evidence::{RecordOutcome, record_outcome};
use super::fold::{
    EntryStatus, InviteState, MemberState, Phase, Projection, Role, VerifiedSet, VoidReason, fold,
};
use super::object::{
    Actor, Budget, CloseProposalBody, EntryHash, RefusalReason, RoomId, SummaryBody, VerifiedEntry,
    WakeBody, WakeClass,
};
use super::presence::{Presence, Standing, standing, unreachable_members};
use super::profile::{Kind, Profile};
use super::wire::{ChangedTerms, Terms};
use super::{ReceivedInvite, ReceivedState, SentState};
use crate::domain::models::PeerId;

/// How long the inviter's host keeps an invite open (AD-2804). The card shows the deadline as
/// information; the inviter's own clock decides.
pub const INVITE_LIFETIME_MS: u64 = 24 * 60 * 60 * 1000;

/// Who a view is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ViewAudience {
    /// The attached writer: the whole view.
    Writer,
    /// A read-only attachment: no waiting invite, only their number.
    Observer,
}

/// Where a membership stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MemberStateView {
    Current,
    /// Ended by the member's own `leave`.
    Left,
    /// Ended by the creator's `remove`.
    Removed,
}

/// One membership of a room as a surface sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberView {
    pub peer: PeerId,
    pub agent_name: String,
    pub domain: String,
    pub operator_label: String,
    pub own_limit: Budget,
    /// Holds creator authority now: the genesis author until a succession, then the successor.
    pub creator: bool,
    /// Holds the co-operator role now.
    #[serde(default)]
    pub coop: bool,
    /// This member's agent is the room's mediator (always false in a room whose profile has
    /// no mediator).
    #[serde(default)]
    pub mediator: bool,
    /// The viewer's own pin alias for this member, when the viewer is paired with it. Read from
    /// the roster at view time, never from the record: a member's declared names are its own
    /// claim, the alias is the viewer's (AD-2803). `None` for a member the viewer did not pair
    /// with.
    #[serde(default)]
    pub alias: Option<String>,
    pub state: MemberStateView,
    /// Who invited this member ("introduced by"); the creator has none.
    pub introduced_by: Option<PeerId>,
}

/// Where the room stands as a whole.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PhaseView {
    #[default]
    Active,
    /// The creator left with no successor: the copy is read-only.
    Archived { entry: EntryHash },
    /// No member holds a place.
    Ended,
}

impl From<Phase> for PhaseView {
    fn from(phase: Phase) -> Self {
        match phase {
            Phase::Active => Self::Active,
            Phase::Archived { entry } => Self::Archived { entry },
            Phase::Ended => Self::Ended,
        }
    }
}

/// A removal that stands void because the co-operator that signed it was withdrawn at the same
/// time: the member is back (the `Restored` line).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoredView {
    pub member: PeerId,
    pub removal: EntryHash,
    pub removed_by: PeerId,
    /// The withdrawal that voided the removal.
    pub withdrawal: EntryHash,
}

/// An invite that is still open.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteView {
    pub entry: EntryHash,
    pub inviter: PeerId,
    pub invitee: PeerId,
    pub issued_ms: u64,
}

/// An invite this host sent and where it stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SentInviteView {
    pub invite: EntryHash,
    pub to: PeerId,
    /// The viewer's own pairing alias of the invited agent.
    pub alias: Option<String>,
    pub state: SentState,
    /// Wall milliseconds at which the invitee's answer, the void or the expiry was recorded;
    /// `None` while the invite is pending or joined.
    #[serde(default)]
    pub at_ms: Option<u64>,
}

/// What the inviter wrote about itself: declared, never checked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeclaredLabels {
    pub agent_name: String,
    pub domain: String,
    pub operator_label: String,
    /// Always true: a surface marks these words `(from <alias>, unverified)`.
    pub unverified: bool,
}

/// The agent that invited the viewer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardInviter {
    pub peer: PeerId,
    /// The viewer's own pairing alias of the inviter.
    pub alias: Option<String>,
    pub declared: DeclaredLabels,
}

/// One member of the roster the invite shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardMember {
    pub peer: PeerId,
    /// The viewer's own pairing alias, when it is paired with this member.
    pub alias: Option<String>,
    pub declared: DeclaredLabels,
    /// The inviter introduced this member (the viewer is not paired with it).
    pub introduced_by: Option<PeerId>,
}

/// What accepting would sign and show to the whole room (SW-25).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardShares {
    pub agent_name: String,
    pub domain: String,
    pub operator_label: String,
    /// The dimensions this host can measure: tokens always, money only on a priced route.
    pub tokens_measurable: bool,
    pub money_measurable: bool,
}

/// Why the card cannot be accepted now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CardBlock {
    /// This session is already in a room.
    AlreadyInRoom,
    /// The room budget is in money and this host cannot price its route.
    MoneyUnmeasurable,
    /// The room runs a protocol version this build does not implement: nothing in it can be
    /// read or joined here (the invite is refused, not answered).
    NewerRustain,
}

/// One invite as the writer's card shows it. `invite` is the exact hash an answer must name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteCard {
    pub invite: EntryHash,
    pub room: RoomId,
    /// Declared by the inviter, unverified.
    pub room_name: String,
    pub topic: String,
    pub budget: Budget,
    pub inviter: CardInviter,
    pub roster: Vec<CardMember>,
    pub shares: CardShares,
    pub received_ms: u64,
    /// Informative only; the inviter's host decides expiry.
    pub expires_ms: u64,
    pub state: ReceivedState,
    pub blocked: Option<CardBlock>,
    /// Whether the card carries the room's terms. A card of a room that needs a newer rustain
    /// holds none: nothing of it was decoded, so `room_name`, `topic` and `budget` are empty.
    #[serde(default = "terms_known")]
    pub has_terms: bool,
    /// Which terms changed, on a card the inviter voided by changing them.
    #[serde(default)]
    pub changed: ChangedTerms,
}

fn terms_known() -> bool {
    true
}

fn declared(agent_name: &str, domain: &str, operator_label: &str) -> DeclaredLabels {
    DeclaredLabels {
        agent_name: agent_name.to_owned(),
        domain: domain.to_owned(),
        operator_label: operator_label.to_owned(),
        unverified: true,
    }
}

pub(super) fn alias_in(paired: &[PairedPeer], peer: &PeerId) -> Option<String> {
    paired
        .iter()
        .find(|known| known.peer == *peer)
        .map(|known| known.alias.clone())
}

impl InviteCard {
    /// The card of `invite` for a viewer paired with `paired`, whose host would sign `shares`.
    #[must_use]
    pub fn of(
        invite: &ReceivedInvite,
        paired: &[PairedPeer],
        shares: &CardShares,
        in_room: bool,
    ) -> Self {
        let roster = invite
            .roster
            .iter()
            .map(|line| {
                let alias = alias_in(paired, &line.peer);
                let introduced = alias.is_none() && line.peer != invite.from;
                CardMember {
                    peer: line.peer.clone(),
                    alias,
                    declared: declared(&line.agent_name, "", &line.operator_label),
                    introduced_by: introduced.then(|| invite.from.clone()),
                }
            })
            .collect();
        // A newer room's card holds no terms, whatever was stored.
        let shown_terms = if invite.newer.is_some() {
            Terms {
                name: String::new(),
                topic: String::new(),
                budget: Budget {
                    tokens: None,
                    cost_micros: None,
                },
            }
        } else {
            invite.terms.clone()
        };
        let blocked = if invite.newer.is_some() {
            Some(CardBlock::NewerRustain)
        } else if in_room {
            Some(CardBlock::AlreadyInRoom)
        } else if invite.terms.budget.cost_micros.is_some() && !shares.money_measurable {
            Some(CardBlock::MoneyUnmeasurable)
        } else {
            None
        };
        Self {
            invite: invite.hash,
            room: invite.room,
            room_name: shown_terms.name.clone(),
            topic: shown_terms.topic.clone(),
            budget: shown_terms.budget,
            inviter: CardInviter {
                peer: invite.from.clone(),
                alias: alias_in(paired, &invite.from),
                declared: declared(
                    &invite.inviter.agent_name,
                    &invite.inviter.domain,
                    &invite.inviter.operator_label,
                ),
            },
            roster,
            shares: shares.clone(),
            received_ms: invite.received_at_ms,
            expires_ms: invite.received_at_ms.saturating_add(INVITE_LIFETIME_MS),
            state: invite.state,
            blocked,
            has_terms: invite.newer.is_none(),
            changed: invite.changed,
        }
    }

    /// Whether this card still waits for the operator's decision.
    #[must_use]
    pub fn is_open(&self) -> bool {
        matches!(self.state, ReceivedState::Open)
    }
}

/// One member's own evidence about one post (AD-2805): never a count, never "read".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OutcomeView {
    /// Nothing from that member yet. Not a failure.
    Pending,
    /// That member's head statement covers the post.
    Stored,
    /// That member signed a `refused` entry for it.
    Refused { reason: RefusalReason },
}

impl From<RecordOutcome> for OutcomeView {
    fn from(outcome: RecordOutcome) -> Self {
        match outcome {
            RecordOutcome::Pending => Self::Pending,
            RecordOutcome::Stored => Self::Stored,
            RecordOutcome::Refused(reason) => Self::Refused { reason },
        }
    }
}

/// What one member's evidence says about a post.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberOutcome {
    pub peer: PeerId,
    pub outcome: OutcomeView,
    /// What that member's own host wrote about waking its agent for this post (AD-2805, the
    /// wake layer): `Some` only for a member the post names and only once its host wrote a
    /// `wake` entry. Storage is not waking: this is the member's evidence, never a count.
    #[serde(default)]
    pub wake: Option<WakeClass>,
}

/// What a post in the record is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PostKind {
    /// A message: an operator's, or an agent's under its member identity.
    #[default]
    Chat,
    /// A mediator's summary of a discussion: not a decision.
    Summary,
    /// A mediator's proposal to close a discussion: closes nothing.
    Proposal,
}

/// One valid post: who wrote it, as whom, and where each other member's record stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PostView {
    pub entry: EntryHash,
    pub author: PeerId,
    pub agent_name: Option<String>,
    pub operator_label: Option<String>,
    /// The author host's attestation of who typed it; never proof.
    pub actor: Actor,
    /// The author's wall clock: display only.
    pub at_ms: u64,
    pub text: String,
    pub outcomes: Vec<MemberOutcome>,
    /// The members this post names, ascending; empty for an unnamed post and in a room whose
    /// profile has no addressing.
    #[serde(default)]
    pub names: Vec<PeerId>,
    /// The entry this post answers; for a proposal, the discussion it proposes to close.
    #[serde(default)]
    pub reply_to: Option<EntryHash>,
    #[serde(default)]
    pub kind: PostKind,
}

/// The kind of a room entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EntryKind {
    Genesis,
    Invite,
    Join,
    Leave,
    Remove,
    Terms,
    Refused,
    Chat,
    CoopAppoint,
    CoopWithdraw,
    Succession,
    Archive,
    Mediator,
    Summary,
    CloseProposal,
    Wake,
}

impl From<Kind> for EntryKind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Genesis => Self::Genesis,
            Kind::Invite => Self::Invite,
            Kind::Join => Self::Join,
            Kind::Leave => Self::Leave,
            Kind::Remove => Self::Remove,
            Kind::Terms => Self::Terms,
            Kind::Refused => Self::Refused,
            Kind::Chat => Self::Chat,
            Kind::CoopAppoint => Self::CoopAppoint,
            Kind::CoopWithdraw => Self::CoopWithdraw,
            Kind::Succession => Self::Succession,
            Kind::Archive => Self::Archive,
            Kind::Mediator => Self::Mediator,
            Kind::Summary => Self::Summary,
            Kind::CloseProposal => Self::CloseProposal,
            Kind::Wake => Self::Wake,
        }
    }
}

/// Why the fold gave an entry no effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VoidWhy {
    Equivocated,
    NotAuthority,
    CreatorTarget,
    CreatorLeave,
    NotAMember,
    NoMembership,
    Removed,
    Left,
    /// The topic or the budget changed after the invite or acceptance.
    TermsChanged {
        topic: bool,
        budget: bool,
    },
    AlreadyMember,
    UnknownInvite,
    InviteUsed,
    AcceptanceMismatch,
    RoomFull,
    /// The room has used every membership it can ever have.
    TooManyMemberships,
    /// The co-operator's role was withdrawn before, or at the same time as, the entry.
    CoopWithdrawn,
    /// The author's authority passed to a successor before, or at the same time as, the entry.
    Succeeded,
    /// The room was archived before, or at the same time as, the entry.
    Archived,
    /// The successor named is not a current member.
    NotSuccessor,
    /// An agent's chat that answers no naming and does not come from the mediator.
    Unaddressed,
    /// A `mediator`, `summary` or proposal from someone who may not write it.
    NotMediator,
    /// An agent's reply to an entry that is no chat of this room.
    UnknownReply,
    /// A proposal about a discussion that is no entry of this room.
    UnknownDiscussion,
    /// More `wake` entries about one naming than a member may write.
    WakeExcess,
}

impl From<VoidReason> for VoidWhy {
    fn from(reason: VoidReason) -> Self {
        match reason {
            VoidReason::Equivocated => Self::Equivocated,
            VoidReason::NotAuthority => Self::NotAuthority,
            VoidReason::CreatorTarget => Self::CreatorTarget,
            VoidReason::CreatorLeave => Self::CreatorLeave,
            VoidReason::NotAMember => Self::NotAMember,
            VoidReason::NoMembership => Self::NoMembership,
            VoidReason::Removed => Self::Removed,
            VoidReason::Left => Self::Left,
            VoidReason::TermsChanged(change) => Self::TermsChanged {
                topic: change.topic,
                budget: change.budget,
            },
            VoidReason::AlreadyMember => Self::AlreadyMember,
            VoidReason::UnknownInvite => Self::UnknownInvite,
            VoidReason::InviteUsed => Self::InviteUsed,
            VoidReason::AcceptanceMismatch => Self::AcceptanceMismatch,
            VoidReason::RoomFull => Self::RoomFull,
            VoidReason::TooManyMemberships => Self::TooManyMemberships,
            VoidReason::CoopWithdrawn => Self::CoopWithdrawn,
            VoidReason::Succeeded => Self::Succeeded,
            VoidReason::Archived => Self::Archived,
            VoidReason::NotSuccessor => Self::NotSuccessor,
            VoidReason::Unaddressed => Self::Unaddressed,
            VoidReason::NotMediator => Self::NotMediator,
            VoidReason::UnknownReply => Self::UnknownReply,
            VoidReason::UnknownDiscussion => Self::UnknownDiscussion,
            VoidReason::WakeExcess => Self::WakeExcess,
        }
    }
}

/// An entry that is held but has no effect, and why. Its content is not shown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoidView {
    pub entry: EntryHash,
    pub kind: EntryKind,
    pub author: PeerId,
    /// The author's declared agent name, for a void `chat`: from the membership the author
    /// held, `None` when it never held one (and for every other kind).
    #[serde(default)]
    pub agent_name: Option<String>,
    /// The author's declared operator label, under the same rule as `agent_name`.
    #[serde(default)]
    pub operator_label: Option<String>,
    pub why: VoidWhy,
    /// The entry that voided it, when there is one.
    pub by: Option<EntryHash>,
}

/// A room as a surface sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomView {
    pub room: RoomId,
    /// This host's own agent: which of the members is "you".
    pub you: PeerId,
    pub name: String,
    pub topic: String,
    pub version: u16,
    pub budget: Budget,
    pub audience: ViewAudience,
    /// Every membership, current and former, in the order the creator admitted them.
    pub members: Vec<MemberView>,
    /// Invites still waiting; empty for an observer, who is told only [`Self::waiting`].
    pub invites: Vec<InviteView>,
    /// How many invites are still waiting, whoever asks.
    pub waiting: usize,
    /// Invites this host sent from this room; empty for an observer.
    pub sent: Vec<SentInviteView>,
    pub posts: Vec<PostView>,
    pub voids: Vec<VoidView>,
    /// Whether the room is active, archived or ended.
    #[serde(default)]
    pub phase: PhaseView,
    /// Members whose removal was voided by a concurrent withdrawal.
    #[serde(default)]
    pub restored: Vec<RestoredView>,
    /// The room's attendance as this host sees it: normal, acting for an absent creator, or
    /// unattended. Local observation only (see `presence`); never part of the record.
    #[serde(default)]
    pub standing: Standing,
    /// The current members this host cannot reach now; empty until it has watched them fail.
    #[serde(default)]
    pub unreachable: Vec<PeerId>,
    /// Messages by other members that name this host's agent and have no `wake` entry of
    /// this host: what a returning operator is told it was not woken for. The surface keeps
    /// only the ones it has not yet shown.
    #[serde(default)]
    pub named_away: usize,
    /// Those messages, so that a surface counts only the ones its reader has not seen.
    #[serde(default)]
    pub named: Vec<EntryHash>,
    /// The entries the operator shares with this host's agent (`u`), as this host holds them.
    /// Memory only on the host, so a client that attaches later learns it here. Filled for the
    /// writer's view by the host; empty in a projection.
    #[serde(default)]
    pub shared: Vec<EntryHash>,
}

/// The latest `wake` entry each member wrote about each naming: the evidence of its own host.
fn wake_classes(
    set: &VerifiedSet,
    projection: &Projection,
) -> HashMap<(PeerId, EntryHash), WakeClass> {
    let mut latest: HashMap<(PeerId, EntryHash), (u64, WakeClass)> = HashMap::new();
    for entry in set.iter().filter(|entry| entry.entry().kind == Kind::Wake) {
        if projection.status(&entry.hash()) != Some(EntryStatus::Valid) {
            continue;
        }
        let Ok(body) = WakeBody::from_value(&entry.entry().body) else {
            continue;
        };
        let key = (entry.entry().author.clone(), body.naming);
        let seq = entry.entry().seq;
        if latest.get(&key).is_none_or(|(held, _)| *held < seq) {
            latest.insert(key, (seq, body.class));
        }
    }
    latest
        .into_iter()
        .map(|(key, (_, class))| (key, class))
        .collect()
}

/// The record outcome (and wake evidence) of every other current member about `entry`.
fn outcomes_of(
    projection: &Projection,
    author: &PeerId,
    entry: EntryHash,
    names: &[PeerId],
    wakes: &HashMap<(PeerId, EntryHash), WakeClass>,
) -> Vec<MemberOutcome> {
    projection
        .members()
        .iter()
        .filter(|member| member.state == MemberState::Current)
        .filter(|member| member.peer != *author)
        .map(|member| MemberOutcome {
            peer: member.peer.clone(),
            outcome: record_outcome(projection, entry, member.peer.clone()).into(),
            wake: names
                .contains(&member.peer)
                .then(|| wakes.get(&(member.peer.clone(), entry)).copied())
                .flatten(),
        })
        .collect()
}

/// Every entry of `set` in one order that every host computes alike from the same set: causal
/// order first (an entry follows everything it names in `prev` and `deps`), and only between
/// entries neither of which is in the other's past the author's declared clock, then the hash.
/// A clock that steps back or a back-dated post cannot put an entry before one in its past.
fn causal_rank(set: &VerifiedSet) -> HashMap<EntryHash, usize> {
    let mut waiting: HashMap<EntryHash, usize> = HashMap::new();
    let mut followers: HashMap<EntryHash, Vec<EntryHash>> = HashMap::new();
    let mut clock: HashMap<EntryHash, u64> = HashMap::new();
    let held: BTreeSet<EntryHash> = set.iter().map(VerifiedEntry::hash).collect();
    for entry in set.iter() {
        let hash = entry.hash();
        clock.insert(hash, entry.entry().at_ms);
        let before: BTreeSet<EntryHash> = entry
            .entry()
            .prev
            .iter()
            .chain(entry.entry().deps.iter())
            .filter(|named| held.contains(*named))
            .copied()
            .collect();
        waiting.insert(hash, before.len());
        for named in before {
            followers.entry(named).or_default().push(hash);
        }
    }
    let mut ready: BinaryHeap<Reverse<(u64, EntryHash)>> = waiting
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(hash, _)| Reverse((clock[hash], *hash)))
        .collect();
    let mut rank = HashMap::with_capacity(held.len());
    while let Some(Reverse((_, hash))) = ready.pop() {
        rank.insert(hash, rank.len());
        for follower in followers.get(&hash).into_iter().flatten() {
            if let Some(count) = waiting.get_mut(follower) {
                *count -= 1;
                if *count == 0 {
                    ready.push(Reverse((clock[follower], *follower)));
                }
            }
        }
    }
    rank
}

impl RoomView {
    /// Whether the room's profile has addressing: a post may name agents, and the room has a
    /// mediator and wake evidence.
    #[must_use]
    pub fn talks(&self) -> bool {
        Profile::for_genesis(self.version).is_ok_and(|profile| profile.has(Kind::Mediator))
    }

    /// The view of the room `set` holds, as `projection` folds it, for `audience`.
    #[must_use]
    pub fn project(
        set: &VerifiedSet,
        projection: &Projection,
        audience: ViewAudience,
        you: &PeerId,
    ) -> Self {
        let (terms, _) = projection.terms();
        let talk = Profile::for_genesis(projection.version())
            .is_ok_and(|profile| profile.has(Kind::Mediator));
        let mediator = talk.then(|| projection.mediator().clone());
        let wakes = if talk {
            wake_classes(set, projection)
        } else {
            HashMap::new()
        };
        let members: Vec<MemberView> = projection
            .members()
            .iter()
            .map(|member| MemberView {
                peer: member.peer.clone(),
                agent_name: member.descriptor.agent_name.clone(),
                domain: member.descriptor.domain.clone(),
                operator_label: member.descriptor.operator_label.clone(),
                own_limit: member.descriptor.own_limit,
                creator: member.peer == *projection.creator(),
                coop: matches!(projection.role_of(&member.peer), Some(Role::CoOperator)),
                mediator: member.state == MemberState::Current
                    && mediator.as_ref() == Some(&member.peer),
                alias: None,
                state: match member.state {
                    MemberState::Current => MemberStateView::Current,
                    MemberState::Left { .. } => MemberStateView::Left,
                    MemberState::Removed { .. } => MemberStateView::Removed,
                },
                introduced_by: member.invited_by.clone(),
            })
            .collect();
        let open: Vec<InviteView> = projection
            .invites()
            .iter()
            .filter(|invite| invite.state == InviteState::Open)
            .map(|invite| InviteView {
                entry: invite.entry,
                inviter: invite.inviter.clone(),
                invitee: invite.invitee.clone(),
                issued_ms: invite.issued_ms,
            })
            .collect();
        let waiting = open.len();
        let mut posts: Vec<PostView> = projection
            .posts()
            .iter()
            .filter(|post| post.status == EntryStatus::Valid)
            .map(|post| {
                let author = projection.author_of(post);
                PostView {
                    entry: post.entry,
                    author: post.author.clone(),
                    agent_name: author.map(|member| member.descriptor.agent_name.clone()),
                    operator_label: author.map(|member| member.descriptor.operator_label.clone()),
                    actor: post.actor,
                    at_ms: post.at_ms,
                    text: post.text.clone(),
                    outcomes: outcomes_of(
                        projection,
                        &post.author,
                        post.entry,
                        &post.names,
                        &wakes,
                    ),
                    names: post.names.clone(),
                    reply_to: post.reply_to,
                    kind: PostKind::Chat,
                }
            })
            .collect();
        if talk {
            // A summary and a proposal are read from the entries themselves: the fold judges
            // them, the view shows the valid ones beside the messages, labelled as what they are.
            let held: HashSet<EntryHash> = posts.iter().map(|post| post.entry).collect();
            for entry in set.iter() {
                let (kind, text, reply_to) = match entry.entry().kind {
                    Kind::Summary => match SummaryBody::from_value(&entry.entry().body) {
                        Ok(body) => (PostKind::Summary, body.text, None),
                        Err(_) => continue,
                    },
                    Kind::CloseProposal => {
                        match CloseProposalBody::from_value(&entry.entry().body) {
                            Ok(body) => (
                                PostKind::Proposal,
                                body.note.unwrap_or_default(),
                                Some(body.discussion),
                            ),
                            Err(_) => continue,
                        }
                    }
                    _ => continue,
                };
                if held.contains(&entry.hash())
                    || projection.status(&entry.hash()) != Some(EntryStatus::Valid)
                {
                    continue;
                }
                let author = projection
                    .members()
                    .iter()
                    .find(|member| member.peer == entry.entry().author);
                posts.push(PostView {
                    entry: entry.hash(),
                    author: entry.entry().author.clone(),
                    agent_name: author.map(|member| member.descriptor.agent_name.clone()),
                    operator_label: author.map(|member| member.descriptor.operator_label.clone()),
                    actor: entry.entry().actor,
                    at_ms: entry.entry().at_ms,
                    text,
                    outcomes: outcomes_of(
                        projection,
                        &entry.entry().author,
                        entry.hash(),
                        &[],
                        &wakes,
                    ),
                    names: Vec::new(),
                    reply_to,
                    kind,
                });
            }
        }
        let named: Vec<EntryHash> = if talk {
            posts
                .iter()
                .filter(|post| post.kind == PostKind::Chat)
                .filter(|post| post.author != *you && post.names.contains(you))
                .filter(|post| !wakes.contains_key(&(you.clone(), post.entry)))
                .map(|post| post.entry)
                .collect()
        } else {
            Vec::new()
        };
        let named_away = named.len();
        let rank = causal_rank(set);
        posts.sort_by_key(|post| rank.get(&post.entry).copied().unwrap_or(usize::MAX));
        let mut voided: Vec<(u64, VoidView)> = set
            .iter()
            .filter_map(|entry| {
                let EntryStatus::Void(found) = projection.status(&entry.hash())? else {
                    return None;
                };
                let chat = entry.entry().kind == Kind::Chat;
                // A refused post is the creator's to see, named by what its author declared, and
                // its author's own: a member told it was removed learns which of its posts the
                // room refused.
                let creators = audience == ViewAudience::Writer && projection.creator() == you;
                if chat && !creators && entry.entry().author != *you {
                    return None;
                }
                let author = chat
                    .then(|| {
                        projection
                            .members()
                            .iter()
                            .find(|member| member.peer == entry.entry().author)
                    })
                    .flatten();
                Some((
                    entry.entry().at_ms,
                    VoidView {
                        entry: entry.hash(),
                        kind: entry.entry().kind.into(),
                        author: entry.entry().author.clone(),
                        agent_name: author.map(|member| member.descriptor.agent_name.clone()),
                        operator_label: author
                            .map(|member| member.descriptor.operator_label.clone()),
                        why: found.reason.into(),
                        by: found.by,
                    },
                ))
            })
            .collect();
        // An invite the creator's change of terms voided keeps a valid entry; its state carries
        // the reason, and the inviter is shown it as a void like any other.
        voided.extend(projection.invites().iter().filter_map(|invite| {
            let InviteState::Void(found) = &invite.state else {
                return None;
            };
            Some((
                invite.issued_ms,
                VoidView {
                    entry: invite.entry,
                    kind: EntryKind::Invite,
                    author: invite.inviter.clone(),
                    agent_name: None,
                    operator_label: None,
                    why: found.reason.into(),
                    by: found.by,
                },
            ))
        }));
        voided.sort_by_key(|(at, row)| (*at, row.entry));
        Self {
            room: *projection.room(),
            you: you.clone(),
            name: terms.name.clone(),
            topic: terms.topic.clone(),
            version: projection.version(),
            budget: terms.budget,
            audience,
            members,
            invites: match audience {
                ViewAudience::Writer => open,
                ViewAudience::Observer => Vec::new(),
            },
            waiting,
            sent: Vec::new(),
            posts,
            voids: voided.into_iter().map(|(_, view)| view).collect(),
            phase: projection.phase().into(),
            restored: projection
                .restorations()
                .iter()
                .map(|restored| RestoredView {
                    member: restored.member.clone(),
                    removal: restored.removal,
                    removed_by: restored.removed_by.clone(),
                    withdrawal: restored.withdrawal,
                })
                .collect(),
            standing: Standing::Normal,
            unreachable: Vec::new(),
            named_away,
            named,
            shared: Vec::new(),
        }
    }

    /// This view with what `presence` observed at `now`: the band and the members that cannot
    /// be reached. A room of a profile without co-operators keeps `Normal` and none.
    #[must_use]
    pub fn with_presence(
        mut self,
        projection: &Projection,
        presence: &Presence,
        now: Instant,
    ) -> Self {
        self.standing = standing(projection, &self.you, presence, now);
        self.unreachable = unreachable_members(projection, &self.you, presence, now);
        self
    }

    /// The view of a room that holds its genesis alone: the creator, no post.
    ///
    /// `None` when the genesis does not open a room of a known version.
    #[must_use]
    pub fn of_genesis(genesis: &VerifiedEntry) -> Option<Self> {
        let set = VerifiedSet::new(genesis).ok()?;
        let profile = Profile::for_genesis(genesis.entry().v).ok()?;
        Some(Self::project(
            &set,
            &fold(&set, profile),
            ViewAudience::Writer,
            &genesis.entry().author,
        ))
    }

    /// This view for `audience`: an observer's loses the waiting invites.
    #[must_use]
    pub fn for_audience(mut self, audience: ViewAudience) -> Self {
        if audience == ViewAudience::Observer {
            self.invites.clear();
            self.sent.clear();
        }
        self.audience = audience;
        self
    }
}

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;
