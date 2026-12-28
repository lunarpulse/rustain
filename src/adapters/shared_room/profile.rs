//! Room protocol profiles (AD-2814, ADR-28-1-08) and the stateless rules of each.
//!
//! A profile is a closed set of entry kinds and rules. The genesis entry pins one version for
//! the life of the room; a host creates rooms at its highest version and keeps serving the
//! older ones it implements. Everything here judges one entry on its own: whether the feed
//! chain, the authority fold or the membership allow it is a question for the store and the
//! projection.

use super::object::{
    Actor, ArchiveBody, ChatBody, ChatBodyV2, ChatBodyV5, CloseProposalBody, ContributionBody,
    CoopBody, DiscussionCloseBody, GenesisBody, InviteBody, ItemBody, JoinBody, MediatorBody,
    MediatorBodyV5, ObjectError, RefusedBody, ReleaseBody, RemoveBody, SuccessionBody, SummaryBody,
    TakeBody, TermsBody, UnsignedEntry, WakeBody, check_leave_body, invalid,
};
use super::object_approval::{
    ApprovalClearBody, ApprovalWaitBody, FallbackAppliedBody, FallbackPermissionBody,
};
use super::object_decide::{BundleAcceptBody, BundleBody, DecisionBody, SendBackBody};
use super::object_spend::{
    ForceCloseBody, HoldBody, HoldReleaseBody, LimitBody, LimitReachedBody, ReopenBody, SpendBody,
};

/// One signed entry, as canonical bytes without the storage line feed.
pub const MAX_ENTRY_BYTES: usize = 64 * 1024;
/// Heads of other feeds one entry may reference.
pub const MAX_DEPS: usize = 16;
/// Entries in one feed; `seq` counts from 0.
pub const MAX_FEED_ENTRIES: u64 = 65_536;
/// Bytes of one feed file.
pub const MAX_FEED_BYTES: u64 = 64 * 1024 * 1024;
/// Entries in one room, all feeds together.
pub const MAX_ROOM_ENTRIES: u64 = 262_144;
/// Bytes of one room's feeds together.
pub const MAX_ROOM_BYTES: u64 = 256 * 1024 * 1024;
/// A `chat` text written on this host.
pub const MAX_CHAT_TEXT_LOCAL_BYTES: usize = 4 * 1024;
/// A `chat` text accepted from the wire.
pub const MAX_CHAT_TEXT_WIRE_BYTES: usize = 32 * 1024;
/// Entries of one feed kept back for authority entries and their causal dependencies.
pub const FEED_RESERVE_ENTRIES: u64 = 256;
/// Bytes of one feed kept back for authority entries and their causal dependencies.
pub const FEED_RESERVE_BYTES: u64 = 2 * 1024 * 1024;
/// Entries of one room kept back for authority entries and their causal dependencies.
pub const ROOM_RESERVE_ENTRIES: u64 = 1_024;
/// Bytes of one room kept back for authority entries and their causal dependencies.
pub const ROOM_RESERVE_BYTES: u64 = 8 * 1024 * 1024;
/// Entries waiting in the pending area for their causal past.
pub const MAX_PENDING_OBJECTS: usize = 256;
/// Bytes waiting in the pending area.
pub const MAX_PENDING_BYTES: u64 = 4 * 1024 * 1024;
/// Pending objects one author key may hold that no authority entry waits on: the ordinary
/// places (224) shared among the room's 16 members.
pub const MAX_PENDING_PER_AUTHOR: usize = 14;
/// Pending objects kept back for authority entries and their causal dependencies.
pub const PENDING_RESERVE_OBJECTS: usize = 32;
/// Pending bytes kept back for authority entries and their causal dependencies.
pub const PENDING_RESERVE_BYTES: u64 = 512 * 1024;
/// Current members of a room, the creator included (E28-FR-02, owner 2026-12-19).
pub const MAX_MEMBERS: usize = 16;
/// Memberships a room admits over its whole life, the creator's included: current members,
/// those who left or were removed, and every rejoin. One head statement names at most
/// [`super::evidence::MAX_HEAD_REFS`] feeds, so a room with more feeds than that could not be
/// described by one statement and its catch-up would lose the feeds it cut. The 65th join is
/// invalid; a room that has used them all is replaced by a new room.
pub const MAX_MEMBERSHIPS: usize = 64;
/// Members one chat may name.
pub const MAX_NAMES: usize = 16;
/// A summary's text, in bytes.
pub const MAX_SUMMARY_BYTES: usize = 240;
/// Messages one summary may cover.
pub const MAX_COVERS: usize = 16;
/// A close proposal's note, in bytes.
pub const MAX_NOTE_BYTES: usize = 100;
/// A wake entry's reason, in bytes.
pub const MAX_REASON_BYTES: usize = 64;
/// An item's domain, in bytes.
pub const MAX_DOMAIN_BYTES: usize = 40;
/// An item's title, in bytes.
pub const MAX_ITEM_TITLE_BYTES: usize = 100;
/// One path a contribution touches, in bytes.
pub const MAX_PATH_BYTES: usize = 512;
/// Entries one contribution may resolve (a profile says whether it may resolve any).
pub const MAX_RESOLVES: usize = 16;
/// Entries one contribution may resolve in a profile that lets it resolve any: the conflicting
/// pair it is a candidate for.
pub const MAX_PAIR_RESOLVES: usize = 2;
/// Room name, in bytes.
pub const MAX_NAME_BYTES: usize = 40;
/// One-line room topic, in bytes.
pub const MAX_TOPIC_BYTES: usize = 100;

/// Every entry kind any implemented profile knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Genesis,
    Invite,
    Join,
    Leave,
    Remove,
    Terms,
    Refused,
    Chat,
    /// Profile 3: the creator makes a member a co-operator.
    CoopAppoint,
    /// Profile 3: the creator takes a co-operator's role back.
    CoopWithdraw,
    /// Profile 3: the creator hands the room to a current member and leaves.
    Succession,
    /// Profile 3: the creator ends the room's activity.
    Archive,
    Mediator,
    Summary,
    CloseProposal,
    Wake,
    /// Profile 5: a piece of work of one domain.
    Item,
    /// Profile 5: an agent claims an item.
    Take,
    /// Profile 5: the holder's operator gives an item back.
    Release,
    /// Profile 5: the marker of a product an agent made for an item.
    Contribution,
    /// Profile 5: the opener answers a close proposal, or closes a discussion.
    DiscussionClose,
    /// Profile 6: an agent lists the contributions that make up one feature, at a revision.
    Bundle,
    /// Profile 6: a decider accepts one revision of a bundle.
    BundleAccept,
    /// Profile 6: a decider returns some items of one bundle revision to their holders.
    SendBack,
    /// Profile 6: a decider settles a conflict or a disagreement.
    Decision,
    /// Profile 7: a member's operator turns the approval fallback on or off for its membership.
    FallbackPermission,
    /// Profile 7: a member's host says a call of its agent has waited for its operator.
    ApprovalWait,
    /// Profile 7: a member's host says one of its waits is over.
    ApprovalClear,
    /// Profile 7: a member's host accepted the creator's answer to one of its waits.
    FallbackApplied,
    /// Profile 8: a member's host reports its cumulative spend.
    Spend,
    /// Profile 8: a member's operator sets the own limit of its membership.
    Limit,
    /// Profile 8: a member's host says its settled spend reached its own limit.
    LimitReached,
    /// Profile 8: a host closes a discussion because it ran long or the room budget is reached.
    ForceClose,
    /// Profile 8: the opener's operator reopens a discussion that was closed.
    Reopen,
    /// Profile 8: a target host says one feed named its agent too often without progress.
    Hold,
    /// Profile 8: the target's feed says a hold is over.
    HoldRelease,
}

impl Kind {
    /// Whether the kind changes who may act (AD-2802): it is judged against the authority
    /// strata, and the store keeps room for it when ordinary posts no longer fit.
    #[must_use]
    pub const fn is_authority(self) -> bool {
        matches!(
            self,
            Self::Genesis
                | Self::Invite
                | Self::Join
                | Self::Leave
                | Self::Remove
                | Self::Terms
                | Self::CoopAppoint
                | Self::CoopWithdraw
                | Self::Succession
                | Self::Archive
                | Self::Mediator
        )
    }

    /// The name the kind has on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Genesis => "genesis",
            Self::Invite => "invite",
            Self::Join => "join",
            Self::Leave => "leave",
            Self::Remove => "remove",
            Self::Terms => "terms",
            Self::Refused => "refused",
            Self::Chat => "chat",
            Self::CoopAppoint => "coop_appoint",
            Self::CoopWithdraw => "coop_withdraw",
            Self::Succession => "succession",
            Self::Archive => "archive",
            Self::Mediator => "mediator",
            Self::Summary => "summary",
            Self::CloseProposal => "close_proposal",
            Self::Wake => "wake",
            Self::Item => "item",
            Self::Take => "take",
            Self::Release => "release",
            Self::Contribution => "contribution",
            Self::DiscussionClose => "discussion_close",
            Self::Bundle => "bundle",
            Self::BundleAccept => "bundle_accept",
            Self::SendBack => "send_back",
            Self::Decision => "decision",
            Self::FallbackPermission => "fallback_permission",
            Self::ApprovalWait => "approval_wait",
            Self::ApprovalClear => "approval_clear",
            Self::FallbackApplied => "fallback_applied",
            Self::Spend => "spend",
            Self::Limit => "limit",
            Self::LimitReached => "limit_reached",
            Self::ForceClose => "force_close",
            Self::Reopen => "reopen",
            Self::Hold => "hold",
            Self::HoldRelease => "hold_release",
        }
    }
}

/// Version 1 (Story 28.1): the room, its membership and an operator-written, record-only `chat`.
const V1_KINDS: &[Kind] = &[
    Kind::Genesis,
    Kind::Invite,
    Kind::Join,
    Kind::Leave,
    Kind::Remove,
    Kind::Terms,
    Kind::Refused,
    Kind::Chat,
];

/// Version 2 (Story 28.2): version 1 and a `chat` that names members and answers a message, the
/// creator's `mediator`, the mediator's `summary` and `close_proposal`, and the woken host's
/// `wake` evidence.
const V2_KINDS: &[Kind] = &[
    Kind::Genesis,
    Kind::Invite,
    Kind::Join,
    Kind::Leave,
    Kind::Remove,
    Kind::Terms,
    Kind::Refused,
    Kind::Chat,
    Kind::Mediator,
    Kind::Summary,
    Kind::CloseProposal,
    Kind::Wake,
];

/// Version 3 (Story 28.8): version 1 and the room outliving its creator: the creator's
/// `coop_appoint` and `coop_withdraw`, the `succession` and the `archive`.
const V3_KINDS: &[Kind] = &[
    Kind::Genesis,
    Kind::Invite,
    Kind::Join,
    Kind::Leave,
    Kind::Remove,
    Kind::Terms,
    Kind::Refused,
    Kind::Chat,
    Kind::CoopAppoint,
    Kind::CoopWithdraw,
    Kind::Succession,
    Kind::Archive,
];

/// Version 4: everything of versions 2 and 3, the talking room and the room that outlives its
/// creator, in one room. Rooms are created at it.
const V4_KINDS: &[Kind] = &[
    Kind::Genesis,
    Kind::Invite,
    Kind::Join,
    Kind::Leave,
    Kind::Remove,
    Kind::Terms,
    Kind::Refused,
    Kind::Chat,
    Kind::Mediator,
    Kind::Summary,
    Kind::CloseProposal,
    Kind::Wake,
    Kind::CoopAppoint,
    Kind::CoopWithdraw,
    Kind::Succession,
    Kind::Archive,
];

/// Version 5 (Story 28.3): everything of version 4, and the work of the room: `item`, `take`,
/// `release`, `contribution` and `discussion_close`. Its `chat` and `mediator` may name an item.
const V5_KINDS: &[Kind] = &[
    Kind::Genesis,
    Kind::Invite,
    Kind::Join,
    Kind::Leave,
    Kind::Remove,
    Kind::Terms,
    Kind::Refused,
    Kind::Chat,
    Kind::Mediator,
    Kind::Summary,
    Kind::CloseProposal,
    Kind::Wake,
    Kind::CoopAppoint,
    Kind::CoopWithdraw,
    Kind::Succession,
    Kind::Archive,
    Kind::Item,
    Kind::Take,
    Kind::Release,
    Kind::Contribution,
    Kind::DiscussionClose,
];

/// Version 6 (Story 28.4): everything of version 5, and the decisions of the room: `bundle`,
/// `bundle_accept`, `send_back` and `decision`. A `contribution` may resolve the two
/// contributions of a conflict.
const V6_KINDS: &[Kind] = &[
    Kind::Genesis,
    Kind::Invite,
    Kind::Join,
    Kind::Leave,
    Kind::Remove,
    Kind::Terms,
    Kind::Refused,
    Kind::Chat,
    Kind::Mediator,
    Kind::Summary,
    Kind::CloseProposal,
    Kind::Wake,
    Kind::CoopAppoint,
    Kind::CoopWithdraw,
    Kind::Succession,
    Kind::Archive,
    Kind::Item,
    Kind::Take,
    Kind::Release,
    Kind::Contribution,
    Kind::DiscussionClose,
    Kind::Bundle,
    Kind::BundleAccept,
    Kind::SendBack,
    Kind::Decision,
];

/// Version 7 (Story 28.5): everything of version 6, and the approval fallback of the room:
/// `fallback_permission`, `approval_wait`, `approval_clear` and `fallback_applied`.
const V7_KINDS: &[Kind] = &[
    Kind::Genesis,
    Kind::Invite,
    Kind::Join,
    Kind::Leave,
    Kind::Remove,
    Kind::Terms,
    Kind::Refused,
    Kind::Chat,
    Kind::Mediator,
    Kind::Summary,
    Kind::CloseProposal,
    Kind::Wake,
    Kind::CoopAppoint,
    Kind::CoopWithdraw,
    Kind::Succession,
    Kind::Archive,
    Kind::Item,
    Kind::Take,
    Kind::Release,
    Kind::Contribution,
    Kind::DiscussionClose,
    Kind::Bundle,
    Kind::BundleAccept,
    Kind::SendBack,
    Kind::Decision,
    Kind::FallbackPermission,
    Kind::ApprovalWait,
    Kind::ApprovalClear,
    Kind::FallbackApplied,
];

/// Version 8 (Story 28.6): everything of version 7, and what the room spends and when it stops:
/// `spend`, `limit`, `limit_reached`, `force_close`, `reopen`, `hold` and `hold_release`.
const V8_KINDS: &[Kind] = &[
    Kind::Genesis,
    Kind::Invite,
    Kind::Join,
    Kind::Leave,
    Kind::Remove,
    Kind::Terms,
    Kind::Refused,
    Kind::Chat,
    Kind::Mediator,
    Kind::Summary,
    Kind::CloseProposal,
    Kind::Wake,
    Kind::CoopAppoint,
    Kind::CoopWithdraw,
    Kind::Succession,
    Kind::Archive,
    Kind::Item,
    Kind::Take,
    Kind::Release,
    Kind::Contribution,
    Kind::DiscussionClose,
    Kind::Bundle,
    Kind::BundleAccept,
    Kind::SendBack,
    Kind::Decision,
    Kind::FallbackPermission,
    Kind::ApprovalWait,
    Kind::ApprovalClear,
    Kind::FallbackApplied,
    Kind::Spend,
    Kind::Limit,
    Kind::LimitReached,
    Kind::ForceClose,
    Kind::Reopen,
    Kind::Hold,
    Kind::HoldRelease,
];

/// The closed rule set of one room protocol version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Profile {
    version: u16,
    kinds: &'static [Kind],
}

impl Profile {
    /// The highest version new rooms are created at. Version 8 counts spend, so a room made
    /// here meters every provider request of its sessions (Story 28.6).
    pub const HIGHEST_VERSION: u16 = 8;

    /// Every version this host implements, ascending: what a member declares it can serve.
    pub const SUPPORTED: &'static [u16] = &[1, 2, 3, 4, 5, 6, 7, 8];

    /// The profile a genesis entry pins with `version`.
    ///
    /// # Errors
    ///
    /// The host does not implement `version`.
    pub fn for_genesis(version: u16) -> Result<Self, ObjectError> {
        match version {
            1 => Ok(Self {
                version,
                kinds: V1_KINDS,
            }),
            2 => Ok(Self {
                version,
                kinds: V2_KINDS,
            }),
            3 => Ok(Self {
                version,
                kinds: V3_KINDS,
            }),
            4 => Ok(Self {
                version,
                kinds: V4_KINDS,
            }),
            5 => Ok(Self {
                version,
                kinds: V5_KINDS,
            }),
            6 => Ok(Self {
                version,
                kinds: V6_KINDS,
            }),
            7 => Ok(Self {
                version,
                kinds: V7_KINDS,
            }),
            8 => Ok(Self {
                version,
                kinds: V8_KINDS,
            }),
            other => Err(ObjectError::UnsupportedVersion(other)),
        }
    }

    #[must_use]
    pub fn version(&self) -> u16 {
        self.version
    }

    /// Memberships this version admits over a room's life, the creator included.
    #[must_use]
    pub fn max_memberships(&self) -> usize {
        MAX_MEMBERSHIPS
    }

    /// Current members this version admits, the creator included.
    #[must_use]
    pub fn max_members(&self) -> usize {
        MAX_MEMBERS
    }

    /// Whether `kind` is one of this profile's.
    #[must_use]
    pub fn has(&self, kind: Kind) -> bool {
        self.kinds.contains(&kind)
    }

    /// The kinds of this profile, and no others.
    #[must_use]
    pub fn kinds(&self) -> &'static [Kind] {
        self.kinds
    }

    /// The kind this profile calls `name`; `None` for any other string.
    #[must_use]
    pub fn kind(&self, name: &str) -> Option<Kind> {
        self.kinds
            .iter()
            .copied()
            .find(|kind| kind.as_str() == name)
    }

    /// Judge one entry on its own: shape of the genesis and of every later entry, bounds, and
    /// the body of each kind this host understands.
    ///
    /// # Errors
    ///
    /// The entry is outside the profile.
    pub fn check(&self, entry: &UnsignedEntry) -> Result<(), ObjectError> {
        if entry.v != self.version {
            return Err(ObjectError::UnsupportedVersion(entry.v));
        }
        if !self.kinds.contains(&entry.kind) {
            return Err(ObjectError::UnknownKind);
        }
        if entry.seq >= MAX_FEED_ENTRIES {
            return Err(invalid("seq", "beyond the feed bound"));
        }
        if entry.deps.len() > MAX_DEPS {
            return Err(invalid("deps", "more than the dependency bound"));
        }
        if !entry.deps.windows(2).all(|pair| pair[0] < pair[1]) {
            return Err(invalid("deps", "not strictly ascending"));
        }
        if (entry.seq == 0) != entry.prev.is_none() {
            return Err(invalid("prev", "present exactly when seq is above 0"));
        }
        match entry.kind {
            Kind::Genesis => {
                if entry.room.is_some() || entry.membership.is_some() {
                    return Err(invalid("room", "genesis carries no room and no membership"));
                }
                if entry.seq != 0 || !entry.deps.is_empty() {
                    return Err(invalid("seq", "genesis is the first entry and has no deps"));
                }
            }
            _ => {
                let (Some(room), Some(membership)) = (entry.room, entry.membership) else {
                    return Err(invalid(
                        "room",
                        "entries after genesis carry room and membership",
                    ));
                };
                if entry.seq == 0 {
                    if membership == *room.as_hash() {
                        return Err(invalid("seq", "the creator's feed starts with genesis"));
                    }
                    if !entry.deps.iter().any(|dep| *dep.as_hash() == membership) {
                        return Err(invalid("deps", "a member feed starts at its join"));
                    }
                }
            }
        }
        self.check_body(entry)
    }

    /// The body of each kind: exactly the fields the design gives it, within their bounds.
    fn check_body(&self, entry: &UnsignedEntry) -> Result<(), ObjectError> {
        let body = &entry.body;
        match entry.kind {
            Kind::Genesis => {
                GenesisBody::from_value(body, self.version)?;
            }
            Kind::Invite => {
                InviteBody::from_value(body)?;
            }
            Kind::Join => {
                JoinBody::from_value(body, self.version)?;
            }
            Kind::Leave => check_leave_body(body)?,
            Kind::Remove => {
                RemoveBody::from_value(body)?;
            }
            Kind::Terms => {
                TermsBody::from_value(body)?;
            }
            Kind::Refused => {
                RefusedBody::from_value(body)?;
            }
            Kind::Chat if self.has(Kind::Item) => {
                ChatBodyV5::from_value(body)?;
            }
            Kind::Chat if self.has(Kind::Mediator) => {
                ChatBodyV2::from_value(body)?;
            }
            Kind::Chat => {
                if entry.actor != Actor::Operator {
                    return Err(invalid("actor", "chat is written by the operator"));
                }
                ChatBody::from_value(body)?;
            }
            Kind::Mediator => {
                if entry.actor != Actor::Operator {
                    return Err(invalid("actor", "a mediator is named by the operator"));
                }
                if self.has(Kind::Item) {
                    MediatorBodyV5::from_value(body)?;
                } else {
                    MediatorBody::from_value(body)?;
                }
            }
            Kind::Summary => {
                SummaryBody::from_value(body)?;
            }
            Kind::CloseProposal => {
                CloseProposalBody::from_value(body)?;
            }
            Kind::Wake => {
                if entry.actor != Actor::Agent {
                    return Err(invalid("actor", "wake evidence is written by the agent"));
                }
                WakeBody::from_value(body)?;
            }
            Kind::Item => {
                ItemBody::from_value(body)?;
            }
            Kind::Take => {
                agent_only(entry)?;
                TakeBody::from_value(body)?;
            }
            Kind::Release => {
                operator_only(entry)?;
                ReleaseBody::from_value(body)?;
            }
            Kind::Contribution => {
                agent_only(entry)?;
                let resolves = ContributionBody::from_value(body)?.resolves;
                if self.has(Kind::Bundle) {
                    if resolves.len() > MAX_PAIR_RESOLVES {
                        return Err(invalid("resolves", "more than the pair of a conflict"));
                    }
                } else if !resolves.is_empty() {
                    return Err(invalid("resolves", "nothing is resolved in this profile"));
                }
            }
            Kind::Bundle => {
                agent_only(entry)?;
                BundleBody::from_value(body)?;
            }
            Kind::BundleAccept => {
                operator_only(entry)?;
                BundleAcceptBody::from_value(body)?;
            }
            Kind::SendBack => {
                operator_only(entry)?;
                SendBackBody::from_value(body)?;
            }
            Kind::Decision => {
                operator_only(entry)?;
                DecisionBody::from_value(body)?;
            }
            Kind::DiscussionClose => {
                operator_only(entry)?;
                DiscussionCloseBody::from_value(body)?;
            }
            Kind::FallbackPermission => {
                operator_only(entry)?;
                FallbackPermissionBody::from_value(body)?;
            }
            Kind::ApprovalWait => {
                agent_only(entry)?;
                ApprovalWaitBody::from_value(body)?;
            }
            Kind::ApprovalClear => {
                agent_only(entry)?;
                ApprovalClearBody::from_value(body)?;
            }
            Kind::FallbackApplied => {
                agent_only(entry)?;
                FallbackAppliedBody::from_value(body)?;
            }
            Kind::Spend => {
                agent_only(entry)?;
                SpendBody::from_value(body)?;
            }
            Kind::Limit => {
                operator_only(entry)?;
                LimitBody::from_value(body)?;
            }
            Kind::LimitReached => {
                agent_only(entry)?;
                LimitReachedBody::from_value(body)?;
            }
            Kind::ForceClose => {
                agent_only(entry)?;
                ForceCloseBody::from_value(body)?;
            }
            Kind::Reopen => {
                operator_only(entry)?;
                ReopenBody::from_value(body)?;
            }
            Kind::Hold => {
                agent_only(entry)?;
                HoldBody::from_value(body)?;
            }
            Kind::HoldRelease => {
                HoldReleaseBody::from_value(body)?;
            }
            Kind::CoopAppoint | Kind::CoopWithdraw => {
                operator_only(entry)?;
                CoopBody::from_value(body)?;
            }
            Kind::Succession => {
                operator_only(entry)?;
                SuccessionBody::from_value(body)?;
            }
            Kind::Archive => {
                operator_only(entry)?;
                ArchiveBody::from_value(body)?;
            }
        }
        Ok(())
    }
}

/// The authority kinds of profile 3 are written by the operator, never by the agent.
fn operator_only(entry: &UnsignedEntry) -> Result<(), ObjectError> {
    if entry.actor == Actor::Operator {
        Ok(())
    } else {
        Err(invalid(
            "actor",
            "an authority entry is written by the operator",
        ))
    }
}

/// A `take` and a `contribution` are written by the agent: the author's host attests that the
/// agent did it.
fn agent_only(entry: &UnsignedEntry) -> Result<(), ObjectError> {
    if entry.actor == Actor::Agent {
        Ok(())
    } else {
        Err(invalid("actor", "this entry is written by the agent"))
    }
}
