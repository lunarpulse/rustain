//! Creating a room on this host (AD-2808, AD-2812; Story 28.1, slice 2 unit C).
//!
//! [`RoomHost::create`] is the one door through which a room comes into being: the daemon's
//! writer front door hands it a [`WriterLease`] and a [`NewRoom`], and it answers with the
//! [`RoomView`] of the room that now exists or with the single [`RoomRefusal`] that says why
//! none does. The call is blocking (key and store files); the daemon runs it on a blocking
//! worker.
//!
//! The order is the safety property. Everything that needs no file is judged first: the
//! trusted switch (read live from the effective configuration on every call), then the limits.
//! Only then is the host's peer identity key read, with the read-only loader that never
//! creates one, and the genesis entry signed with it. The writer lease is asked once more
//! immediately before the store writes, so a writer replaced while the entry was being signed
//! creates nothing (it is asked under the store's binding lock, after any wait for it). A
//! refusal is a unit value with a fixed sentence: it never carries the
//! name, the topic or a path.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use arc_swap::ArcSwap;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::act::{InviteDoor, PairedPeers};
use super::admission::AdmissionCache;
use super::object::{
    Actor, Budget, EntryHash, GenesisBody, Hash32, MAX_LABEL_BYTES, MemberDescriptor, RoomId,
    UnsignedEntry, check_label, sign_entry, verify_entry,
};
use super::presence::Presence;
use super::profile::{Kind, MAX_NAME_BYTES, MAX_TOPIC_BYTES, Profile};
use super::store::{RoomStore, StoreError};
use super::view::RoomView;
use crate::adapters::rap::{AgentSigner, IdentityKeyStore, KeyStoreError};
use crate::domain::clock::Clock;
use crate::domain::models::conversation_delivery::WriterLease;
use crate::domain::models::failover::ModelTarget;
use crate::domain::models::{AppConfig, PeerId, RoomsConfig};
use crate::domain::ports::ArtifactStore;
use crate::domain::services::model_router::{ModelResolutionRequest, resolve_effective_model};
use crate::infrastructure::runtime::ask_limits::route_has_tariff;

/// Whether connection `epoch` is the writer *now*; asked at the moment the write commits.
pub type LeaseProbe = Arc<dyn Fn(u64) -> bool + Send + Sync>;

/// The room a writer asks for. `session` is the session this host binds the room to; the
/// daemon fills it from its own conversation, never from the wire.
#[derive(Clone, Debug)]
pub struct NewRoom {
    pub session: String,
    pub name: String,
    pub topic: String,
    pub budget: Budget,
    pub own_limit: Budget,
}

/// Why no room was created. Each variant is one fixed sentence ([`RoomRefusal::words`]); none
/// carries text the writer typed or a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RoomRefusal {
    /// The trusted rooms switch is off.
    RoomsOff,
    /// The asker is not a trusted-local connection.
    NotTrustedLocal,
    /// The asker is read-only or no longer holds the writer lease.
    NotWriter,
    /// This daemon has no room store bound.
    Unavailable,
    NameEmpty,
    NameTooLong,
    NameNotOneLine,
    TopicTooLong,
    TopicNotOneLine,
    BudgetNoDimension,
    BudgetZero,
    OwnLimitNoDimension,
    OwnLimitZero,
    /// A money dimension was asked for on a route without a usable price.
    MoneyUnpriced,
    /// The host has no peer identity key to sign with.
    NoIdentity,
    /// The host's identity key exists but cannot be read safely.
    IdentityUnreadable,
    /// This session has no identifier a room can be bound to.
    NoSession,
    /// No operator label is configured and the system reports no usable account name.
    NoOperatorLabel,
    /// This session is already bound to a room.
    AlreadyInRoom,
    /// A room with exactly these bytes was created here in the same instant.
    RoomCollision,
    /// Another change to the rooms holds the store.
    StoreBusy,
    /// The store could not write the room; nothing was created.
    StoreFailed,
    /// The entry could not be built or signed.
    Internal,
    /// This session is in no room.
    NotInRoom,
    /// This host's agent is no current member: it left or was removed, and its copy is read-only.
    NotCurrentMember,
    /// Only the room's creator changes the terms or removes a member.
    NotCreator,
    /// The creator cannot leave their own room.
    CreatorCannotLeave,
    /// The creator is never removed.
    CreatorCannotBeRemoved,
    /// The member to remove is not a current member.
    TargetNotMember,
    /// The entry asked about is no post of this room.
    UnknownEntry,
    TextEmpty,
    TextTooLong,
    /// The text has a control character other than a line break or a tab.
    TextNotPlain,
    /// The room's record could not be read safely; it is closed and its files are untouched.
    RoomUnreadable,
    /// The change could not be written; nothing was changed.
    NotSaved,
    /// The room's record reached a storage bound.
    RecordFull,
    /// The room's own record would give the entry no effect.
    EntryRefused,
    /// An agent's message that answers no message naming it and is not the mediator's.
    NotAddressed,
    /// A message names someone who is no current member of the room.
    NameNotMember,
    /// A message names more members than one message may.
    TooManyNames,
    /// Only the room's mediator may do that.
    NotMediator,
    /// The discussion a proposal is about is no entry of this room.
    UnknownDiscussion,
    /// The operator selected more entries to share than a request holds.
    TooManyShared,
    /// This daemon has no peer connection set up, so no invite can be sent or answered.
    NoPeerConnection,
    /// No invite with that identity is held here: it is gone, or it was replaced by another.
    UnknownInvite,
    /// The invite is no longer waiting for an answer.
    InviteNotOpen,
    /// The room runs a protocol version this build does not implement: it cannot be joined here.
    NewerRustain,
    /// The invited agent's rustain is too old for this room's version: it said so.
    PeerOlderRustain,
    /// The agent is not paired with this host.
    NotPaired,
    /// The agent is already a current member of the room.
    AlreadyMember,
    /// The room's budget has a money dimension and this host's route has no price for it.
    BudgetMoneyUnmeasurable,
    /// The tokens of your own limit must be above zero.
    OwnLimitTokensZero,
    /// The money of your own limit must be above zero.
    OwnLimitMoneyZero,
    /// The room has no free place.
    RoomFull,
    /// The room has used every membership it can ever have.
    RoomLifetimeFull,
    /// Only the creator or a co-operator invites or removes.
    NotCreatorOrCoop,
    /// The room is archived: it is read-only, and only a member's leave is taken.
    RoomArchived,
    /// No member holds a place any more: the room has ended.
    RoomEnded,
    /// The member named to take over is not a current member.
    NotSuccessor,
    /// This host's agent was a co-operator and the role was withdrawn.
    NoLongerCoop,
    /// The member already holds authority in the room.
    AlreadyCoop,
    /// The member is no co-operator.
    NotCoop,
    /// The product is above the 16 MB a room takes; nothing was posted.
    ProductTooLarge,
    /// The item is for another domain than this host's agent declared.
    WrongDomain,
    /// The item already has a holder, or already has its contribution.
    ItemHeld,
    /// Only the one who holds the item can do that.
    NotHolder,
    /// The item's discussion is closed.
    DiscussionClosed,
    /// Only the one who opened the discussion answers a proposal to close it.
    NotOpener,
    /// An item title is longer than 100 bytes.
    TitleTooLong,
    /// An item title or domain is empty or not one line of plain text.
    ItemTextInvalid,
    /// Too many items in one post.
    TooManyItems,
    /// The entry is no item of this room.
    ItemUnknown,
    /// The summary of a contribution is empty, too long or not one line.
    SummaryInvalid,
    /// A position needs a naming in the item's discussion.
    NotNamedHere,
    /// This daemon has no artifact store to read a product from.
    NoArtifactStore,
    /// The product could not be read, or is not what it says it is.
    ArtifactUnreadable,
    /// What arrived for a body did not match its marker.
    BodyMismatch,
    /// Bodies are being fetched at the most this host does at once.
    FetchBusy,
    /// A body could not be written, read or removed on this disk.
    BodyStorage,
    /// No verified body of that contribution is held here.
    BodyNotHeld,
    /// The producer could not give the body now.
    BodyUnavailable,
    /// The body is not text this surface can show.
    BodyNotText,
    /// This host holds as many sent invites as it keeps.
    InviteBookFull,
    /// The invited host has rooms turned off.
    PeerRoomsOff,
    /// Only the room's creator or a co-operator decides.
    NotDecider,
    /// A later revision of the bundle replaced the one asked about. The host's own operator is
    /// told which one (`Replaced by r2.`); this variant carries the number.
    BundleReplaced {
        #[serde(rename = "latestRevision")]
        latest_revision: u32,
    },
    /// A send-back names no item.
    NothingSelected,
    /// A send-back needs a reason.
    ReasonEmpty,
    /// The reason of a send-back is longer than 4 KiB.
    ReasonTooLong,
    /// Someone decided it first. The host's own operator is told who (`Kira (creator)`); the
    /// refusal carries no name, so it stays one fixed sentence.
    DecisionStale,
    /// Own words are one plain line of at most 240 bytes.
    OwnWordsInvalid,
    /// This writer's draft names a member the room holds a wake limit against.
    WakeHeld,
    /// The discussion cannot be reopened.
    ReopenRefused,
    /// The wake hold named is not in this room.
    HoldUnknown,
    /// A wake hold is released by the operator of the held member only.
    NotHoldTarget,
    /// The room budget is reached.
    BudgetStopped,
}

impl RoomRefusal {
    /// The sentence for the writer.
    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::RoomsOff => "Shared rooms are off on this host.",
            Self::NotTrustedLocal => "A room is created on this host's own writer surface only.",
            Self::NotWriter => "Read-only: writer permission lost.",
            Self::Unavailable => "This daemon holds no shared rooms.",
            Self::NameEmpty => "A room needs a name.",
            Self::NameTooLong => "The room name is longer than 40 bytes.",
            Self::NameNotOneLine => "The room name must be one line of plain text.",
            Self::TopicTooLong => "The room topic is longer than 100 bytes.",
            Self::TopicNotOneLine => "The room topic must be one line of plain text.",
            Self::BudgetNoDimension => "The room budget needs tokens or money.",
            Self::BudgetZero => "Each dimension of the room budget must be above zero.",
            Self::OwnLimitNoDimension => "Your own limit needs tokens or money.",
            Self::OwnLimitZero => "Each dimension of your own limit must be above zero.",
            Self::MoneyUnpriced => {
                "A money limit needs a model route with a price; set a token limit instead."
            }
            Self::NoIdentity => "This host has no peer identity yet, so it cannot sign a room.",
            Self::IdentityUnreadable => "This host's peer identity could not be read safely.",
            Self::NoSession => "This session has no identifier to bind a room to.",
            Self::NoOperatorLabel => {
                "No operator label: set [rooms] operator, or give the account a usable name."
            }
            Self::AlreadyInRoom => "This session is already in a room.",
            Self::RoomCollision => "An identical room was just created here; try again.",
            Self::StoreBusy => "Another change to the rooms is in progress; try again.",
            Self::StoreFailed => "The room could not be stored; nothing was created.",
            Self::Internal => "The room could not be created.",
            Self::NotInRoom => "This session is not in a room.",
            Self::NotCurrentMember => "Read-only: you are no longer a member of this room.",
            Self::NotCreator => "Only the creator of the room can do that.",
            Self::CreatorCannotLeave => "The creator cannot leave the room.",
            Self::CreatorCannotBeRemoved => "The creator cannot be removed from the room.",
            Self::TargetNotMember => "That agent is not a current member of the room.",
            Self::UnknownEntry => "That entry is not a message of this room.",
            Self::TextEmpty => "A message needs some text.",
            Self::TextTooLong => "The message is longer than 4 KiB.",
            Self::TextNotPlain => "The message holds characters that cannot be shown.",
            Self::RoomUnreadable => "The room's record could not be read safely; it is closed.",
            Self::NotSaved => "The change could not be saved; nothing was changed.",
            Self::RecordFull => "The room's record is full.",
            Self::EntryRefused => "The room's record does not accept that change.",
            Self::NotAddressed => {
                "Refused: your agent posted without being named. Nothing was sent."
            }
            Self::NameNotMember => "A message can name only current members of the room.",
            Self::TooManyNames => "A message can name at most 16 members.",
            Self::NotMediator => "Only the room's mediator can do that.",
            Self::UnknownDiscussion => "That discussion is not in this room.",
            Self::TooManyShared => "Too many entries are shared with the agent; stop sharing some.",
            Self::NoPeerConnection => "No peer connection is set up on this daemon.",
            Self::UnknownInvite => "That invite is not here any more.",
            Self::InviteNotOpen => "That invite is no longer waiting for an answer.",
            Self::PeerOlderRustain => "Their rustain is too old for this room; it needs an update.",
            Self::NewerRustain => {
                "This room needs a newer rustain; update, then ask for a new invite."
            }
            Self::NotPaired => "That agent is not paired with this host.",
            Self::AlreadyMember => "That agent is already in the room.",
            Self::BudgetMoneyUnmeasurable => {
                "The room budget is in money and this host has no price for its model route."
            }
            Self::OwnLimitTokensZero => "The tokens of your own limit must be above zero.",
            Self::OwnLimitMoneyZero => "The money of your own limit must be above zero.",
            Self::RoomFull => "The room is full.",
            Self::RoomLifetimeFull => {
                "This room has had its 64 memberships, counting those who left. Start a new room."
            }
            Self::NotCreatorOrCoop => "Only the creator or a co-operator can do that.",
            Self::RoomArchived => "The room is archived. It is read-only.",
            Self::RoomEnded => "No member remains: the room has ended. Your copy is read-only.",
            Self::NotSuccessor => "The one to take over must be a current member of the room.",
            Self::NoLongerCoop => "You are no longer a co-operator. Nothing was changed.",
            Self::AlreadyCoop => "That member already has authority in the room.",
            Self::NotCoop => "That member is not a co-operator.",
            Self::ProductTooLarge => {
                "Not posted: the body is larger than the 16 MB the room takes."
            }
            Self::WrongDomain => "That item is for another domain than your agent's.",
            Self::ItemHeld => "That item is already held.",
            Self::NotHolder => "Only the one who holds the item can do that.",
            Self::DiscussionClosed => "That discussion is closed.",
            Self::NotOpener => "Only the one who opened the discussion can answer that.",
            Self::TitleTooLong => "The item title is longer than 100 bytes.",
            Self::ItemTextInvalid => "An item needs a domain and a title of one plain line each.",
            Self::TooManyItems => "At most 16 items can be posted at once.",
            Self::ItemUnknown => "That item is not in this room.",
            Self::SummaryInvalid => "A summary is one plain line of at most 240 bytes.",
            Self::NotNamedHere => "A position needs a message that names you in this discussion.",
            Self::NoArtifactStore => "This daemon has no store to read the product from.",
            Self::ArtifactUnreadable => "The product could not be read.",
            Self::BodyMismatch => "What arrived did not match its hash; nothing was kept.",
            Self::FetchBusy => "Other bodies are being fetched; try again in a moment.",
            Self::BodyStorage => "The body could not be kept on this disk.",
            Self::BodyNotHeld => "This body is not fetched yet.",
            Self::BodyUnavailable => "The body is now unavailable: its producer did not give it.",
            Self::BodyNotText => "Body type not supported here.",
            Self::InviteBookFull => "Too many invites are waiting; wait for some to be answered.",
            Self::PeerRoomsOff => "Rooms are off on their side.",
            Self::NotDecider => "Only the creator or a co-operator can decide that.",
            Self::BundleReplaced { .. } => "Replaced by a later revision. Nothing was changed.",
            Self::NothingSelected => "Select at least one item to send back.",
            Self::ReasonEmpty => "A send-back needs a reason.",
            Self::ReasonTooLong => "The reason is longer than 4 KiB.",
            Self::DecisionStale => "That decision was already made. Nothing was changed.",
            Self::OwnWordsInvalid => "Your own words are one plain line of at most 240 bytes.",
            Self::WakeHeld => "Held on this machine: not published (wake limit).",
            Self::ReopenRefused => "That discussion cannot be reopened.",
            Self::HoldUnknown => "That wake hold is not in this room.",
            Self::NotHoldTarget => "Only the operator of the held member can release that.",
            Self::BudgetStopped => "The room budget is reached; nothing was sent.",
        }
    }
}

impl std::fmt::Display for RoomRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.words())
    }
}

/// How long what a host told its operator stays in the room's views, in milliseconds.
const OPERATOR_NOTICE_MS: i64 = 60_000;

/// The rooms whose record changed since a reader last looked.
#[derive(Debug, Default)]
pub(super) struct Touched {
    /// Every room counts: a start, or a switch.
    pub all: bool,
    pub rooms: HashSet<RoomId>,
}

/// This host's rooms: where they live, the live switch, the clock and the writer lease probe.
pub struct RoomHost {
    data_dir: PathBuf,
    pub(super) config: Arc<ArcSwap<AppConfig>>,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) lease_live: LeaseProbe,
    /// Each room opened once and kept: the one copy every write and every read goes through,
    /// so two sessions never hold two writers over one room.
    pub(super) stores: Mutex<HashMap<RoomId, RoomStore>>,
    admission: AdmissionCache,
    /// The join half, bound once beside a peer transport. Absent: no invite is sent or answered.
    pub(super) door: OnceLock<Arc<dyn InviteDoor>>,
    /// What this host has observed of each member's reach, once the sync half is composed.
    /// Absent: every view stands at `Normal` with no unreachable member.
    pub(super) presence: OnceLock<Arc<Presence>>,
    /// Who this host is paired with, for the picker and for the alias of an inviter.
    pub(super) peers: RwLock<Option<Arc<dyn PairedPeers>>>,
    /// Bumped whenever the invites this host holds change; attached clients are told once per
    /// change, coalesced by the receiver.
    invites: watch::Sender<u64>,
    /// Bumped whenever the stored record of some room grew: the sync half wakes on it.
    record: watch::Sender<u64>,
    /// Which rooms the record grew in since the join half last looked: the join half reviews
    /// those, not every room it holds.
    touched: Mutex<Touched>,
    /// The user configuration file the rooms switch edits; absent: the operator's default
    /// location.
    pub(super) config_path: OnceLock<PathBuf>,
    /// The entries the operator selected to share with the agent (`u`), per room: memory only,
    /// forgotten with the daemon, so a restart fails closed.
    pub(super) shared: Mutex<HashMap<RoomId, Vec<EntryHash>>>,
    /// What this host tells its own operator and no other member: the wall clock it was said at
    /// and the sentence. Memory only; shown for [`OPERATOR_NOTICE_MS`] in the room's views.
    operator_notice: Mutex<Option<(i64, String)>>,
    /// The members this host is live with: what may wake an agent.
    pub(super) live: super::live::LiveGate,
    /// Told of every entry that names this host's agent and was stored live.
    pub(super) named_sink: OnceLock<Arc<dyn super::live::NamedSink>>,
    /// Per room, the removed members whose refused statement said they hold entries of their own
    /// feed this copy does not: the newest head each named. Memory only, at most one row per
    /// member; what the creator reads as a refused post (`RoomHost::note_refused`).
    pub(super) refused_posts: Mutex<HashMap<RoomId, HashMap<PeerId, (EntryHash, u64)>>>,
    /// This host's own allowance in each room it meters, by room and membership: opened and
    /// recovered on first use (Story 28.6).
    pub(super) accounts: Mutex<HashMap<(RoomId, Hash32), Arc<super::spend_journal::RoomAccount>>>,
    /// This host's own peer ID, read from its identity key once: asked on every provider
    /// request of a metered session.
    pub(super) own_peer: OnceLock<PeerId>,
    /// The session last read from each room's binding file: what a room that cannot be read
    /// now still says about which session may be bound to it.
    pub(super) room_sessions: Mutex<HashMap<RoomId, String>>,
    /// Where a product is read from when this host's agent contributes.
    pub(super) artifacts: OnceLock<Arc<dyn ArtifactStore>>,
    /// The workspace a contribution's `repo` is read from.
    pub(super) workspace: OnceLock<PathBuf>,
    /// The body fetches begun here, running or ended without a body (Story 28.3, `body.rs`).
    pub(super) bodies: Mutex<super::body::Fetches>,
    /// Carries a fetch to the producer: the sync half, bound once and held weakly.
    pub(super) body_ask: OnceLock<std::sync::Weak<dyn super::body::BodyAsk>>,
}

impl RoomHost {
    /// A host over `data_dir`. Nothing is created, read or listed until [`Self::create`] is
    /// asked and the switch in `config` is on.
    #[must_use]
    pub fn new(
        data_dir: PathBuf,
        config: Arc<ArcSwap<AppConfig>>,
        clock: Arc<dyn Clock>,
        lease_live: LeaseProbe,
    ) -> Self {
        Self {
            data_dir,
            config,
            clock,
            lease_live,
            stores: Mutex::new(HashMap::new()),
            admission: AdmissionCache::default(),
            door: OnceLock::new(),
            presence: OnceLock::new(),
            peers: RwLock::new(None),
            invites: watch::channel(0).0,
            record: watch::channel(0).0,
            // The first look after a start is at every room.
            touched: Mutex::new(Touched {
                all: true,
                rooms: HashSet::new(),
            }),
            config_path: OnceLock::new(),
            shared: Mutex::new(HashMap::new()),
            operator_notice: Mutex::new(None),
            live: super::live::LiveGate::default(),
            named_sink: OnceLock::new(),
            refused_posts: Mutex::new(HashMap::new()),
            accounts: Mutex::new(HashMap::new()),
            own_peer: OnceLock::new(),
            room_sessions: Mutex::new(HashMap::new()),
            artifacts: OnceLock::new(),
            workspace: OnceLock::new(),
            bodies: Mutex::new(super::body::Fetches::default()),
            body_ask: OnceLock::new(),
        }
    }

    /// Bind the artifact store this host's agent contributes from, once.
    pub fn bind_artifacts(&self, store: Arc<dyn ArtifactStore>) -> bool {
        self.artifacts.set(store).is_ok()
    }

    /// Bind the workspace a contribution's `repo` is read from, once.
    pub fn bind_workspace(&self, workspace: PathBuf) -> bool {
        self.workspace.set(workspace).is_ok()
    }

    /// Bind the presence the sync half keeps, once, so that views can show it. It is read by
    /// surfaces only.
    pub fn bind_presence(&self, presence: Arc<Presence>) -> bool {
        self.presence.set(presence).is_ok()
    }

    /// The monotonic instant this host's presence is read at.
    pub(super) fn mono_now(&self) -> std::time::Instant {
        self.clock.now()
    }

    /// Tell the sync half that the stored record of `room` grew: an entry was written or
    /// stored. Cheap and never blocks; changes that follow each other before the receiver looks
    /// are one change, and the room is kept for the ones that look at rooms.
    pub fn room_changed(&self, room: &RoomId) {
        self.touched.lock().rooms.insert(*room);
        self.wake_record();
    }

    /// Tell the sync half that the record changed in a way that concerns every room (the switch
    /// went on or off).
    pub fn record_changed(&self) {
        self.touched.lock().all = true;
        self.wake_record();
    }

    fn wake_record(&self) {
        self.record
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// The rooms that changed since the last call, and whether every room counts as changed.
    pub(super) fn take_touched(&self) -> Touched {
        std::mem::take(&mut *self.touched.lock())
    }

    /// A receiver that wakes on every [`Self::room_changed`] and [`Self::record_changed`].
    #[must_use]
    pub fn watch_record(&self) -> watch::Receiver<u64> {
        self.record.subscribe()
    }

    /// Tell the attached clients that the invites this host holds changed: one arrived, one was
    /// voided, expired, answered or confirmed. Cheap and never blocks; changes that follow each
    /// other before the receiver looks are one change.
    pub fn invites_changed(&self) {
        self.invites.send_modify(|generation| *generation += 1);
    }

    /// Tell this host's own operator `text`, in the views of the room for a minute, and wake the
    /// attached clients. It is no record fact: no other member's host ever holds it.
    pub(super) fn tell_operator(&self, text: String) {
        *self.operator_notice.lock() = Some((self.clock.wall_now_ms(), text));
        self.invites_changed();
    }

    /// The sentence this host told its operator in the last minute, if any.
    pub(super) fn operator_notice(&self) -> Option<String> {
        let (at, text) = self.operator_notice.lock().clone()?;
        (self.clock.wall_now_ms().saturating_sub(at) < OPERATOR_NOTICE_MS).then_some(text)
    }

    /// A receiver that wakes on every [`Self::invites_changed`].
    #[must_use]
    pub fn watch_invites(&self) -> watch::Receiver<u64> {
        self.invites.subscribe()
    }

    /// The directory this host keeps its rooms and invites under.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// The live switch, read from the effective configuration.
    pub(super) fn rooms_enabled(&self) -> bool {
        self.config.load().rooms.enabled
    }

    pub(super) fn now_ms(&self) -> i64 {
        self.clock.wall_now_ms()
    }

    pub(super) fn admission(&self) -> &AdmissionCache {
        &self.admission
    }

    /// Create a room for `new.session` and return its view. Blocking.
    ///
    /// # Errors
    ///
    /// The [`RoomRefusal`] that says why no room was created.
    pub fn create(&self, lease: &WriterLease, new: NewRoom) -> Result<RoomView, RoomRefusal> {
        self.create_at(lease, new, Profile::HIGHEST_VERSION)
    }

    /// Create a room that runs protocol `version`. Production creates at
    /// [`Profile::HIGHEST_VERSION`] only; the argument lets a test make a room of an older
    /// version.
    pub(super) fn create_at(
        &self,
        lease: &WriterLease,
        new: NewRoom,
        version: u16,
    ) -> Result<RoomView, RoomRefusal> {
        let (labels, operator) = {
            let config = self.config.load();
            if !config.rooms.enabled {
                return Err(RoomRefusal::RoomsOff);
            }
            check_limits(&new, &config)?;
            let operator = operator_label(&config.rooms).ok_or(RoomRefusal::NoOperatorLabel)?;
            (config.rooms.clone(), operator)
        };
        if new.session.is_empty() {
            return Err(RoomRefusal::NoSession);
        }
        let signer = load_signer(&self.data_dir)?;
        let creator = MemberDescriptor {
            agent_name: labels.agent,
            domain: labels.domain,
            operator_label: operator,
            home_relay: None,
            own_limit: new.own_limit,
            supported_versions: {
                let mut versions = Profile::SUPPORTED.to_vec();
                if !versions.contains(&version) {
                    versions.push(version);
                }
                versions
            },
        };
        let body = GenesisBody {
            name: new.name,
            topic: new.topic,
            budget: new.budget,
            creator,
        }
        .to_value()
        .map_err(|_| RoomRefusal::Internal)?;
        let signed = sign_entry(
            &signer,
            UnsignedEntry {
                v: version,
                room: None,
                author: signer.identity().peer_id.clone(),
                membership: None,
                seq: 0,
                prev: None,
                deps: Vec::new(),
                actor: Actor::Operator,
                at_ms: u64::try_from(self.clock.wall_now_ms()).unwrap_or_default(),
                kind: Kind::Genesis,
                body,
            },
        )
        .map_err(|_| RoomRefusal::Internal)?;
        let genesis = verify_entry(signed.as_bytes()).map_err(|_| RoomRefusal::Internal)?;
        let view = RoomView::of_genesis(&genesis).ok_or(RoomRefusal::Internal)?;
        // The last word is asked under the binding lock, after any wait for it: a writer that
        // was replaced while the entry was signed or the lock was awaited creates nothing.
        let epoch = lease.epoch();
        RoomStore::create_while(&self.data_dir, &new.session, &genesis, || {
            (self.lease_live)(epoch)
        })
        .map_err(refusal_of)?;
        self.admission.invalidate();
        Ok(view)
    }
}

/// The operator label this host declares: the configured one, else the account name the system
/// reports for the effective user of the process (never the environment). `None` when neither
/// is a valid label (`check_label`, 40 bytes).
#[must_use]
pub fn operator_label(rooms: &RoomsConfig) -> Option<String> {
    match &rooms.operator {
        Some(configured) => check_label(configured, MAX_LABEL_BYTES)
            .is_ok()
            .then(|| configured.clone()),
        None => account_name().filter(|name| check_label(name, MAX_LABEL_BYTES).is_ok()),
    }
}

/// The account name the system reports for the effective user of this process.
fn account_name() -> Option<String> {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let mut buffer = vec![0u8; 1024];
    loop {
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: every pointer is valid for the call and `buffer` outlives the use of `entry`.
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                entry.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut found,
            )
        };
        if status == libc::ERANGE && buffer.len() < 64 * 1024 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if status != 0 || found.is_null() {
            return None;
        }
        // SAFETY: `getpwuid_r` filled `entry`, and `pw_name` points into `buffer`.
        let name = unsafe { std::ffi::CStr::from_ptr((*entry.as_ptr()).pw_name) };
        return name.to_str().ok().map(str::to_owned);
    }
}

/// The host's peer identity key, read with the loader that never creates one.
pub(super) fn load_signer(data_dir: &Path) -> Result<AgentSigner, RoomRefusal> {
    IdentityKeyStore::new(data_dir)
        .load_checked()
        .map_err(|error| match error {
            KeyStoreError::Io(io) if io.kind() == std::io::ErrorKind::NotFound => {
                RoomRefusal::NoIdentity
            }
            _ => RoomRefusal::IdentityUnreadable,
        })
}

pub(super) fn refusal_of(error: StoreError) -> RoomRefusal {
    match error {
        StoreError::AlreadyBound(_) | StoreError::SessionReserved => RoomRefusal::AlreadyInRoom,
        StoreError::RoomExists(_) => RoomRefusal::RoomCollision,
        StoreError::Withdrawn => RoomRefusal::NotWriter,
        StoreError::BadSession => RoomRefusal::NoSession,
        StoreError::Busy(_) => RoomRefusal::StoreBusy,
        other => {
            // The host's own log may name the path; the writer's answer never does.
            tracing::warn!(error = %other, "shared room: the store refused the new room");
            RoomRefusal::StoreFailed
        }
    }
}

/// The limits that need no file: name 1 to 40 bytes, a one-line topic of at most 100 bytes,
/// and budgets with at least one positive dimension, money only on a priced route.
fn check_limits(new: &NewRoom, config: &AppConfig) -> Result<(), RoomRefusal> {
    if new.name.trim().is_empty() {
        return Err(RoomRefusal::NameEmpty);
    }
    if new.name.len() > MAX_NAME_BYTES {
        return Err(RoomRefusal::NameTooLong);
    }
    if check_label(&new.name, MAX_NAME_BYTES).is_err() {
        return Err(RoomRefusal::NameNotOneLine);
    }
    check_topic(&new.topic)?;
    check_budget(
        &new.budget,
        RoomRefusal::BudgetNoDimension,
        RoomRefusal::BudgetZero,
    )?;
    check_budget(
        &new.own_limit,
        RoomRefusal::OwnLimitNoDimension,
        RoomRefusal::OwnLimitZero,
    )?;
    let money = new.budget.cost_micros.is_some() || new.own_limit.cost_micros.is_some();
    if money && !route_is_priced(config) {
        return Err(RoomRefusal::MoneyUnpriced);
    }
    Ok(())
}

/// A topic of at most 100 bytes on one line.
pub(super) fn check_topic(topic: &str) -> Result<(), RoomRefusal> {
    if topic.len() > MAX_TOPIC_BYTES {
        return Err(RoomRefusal::TopicTooLong);
    }
    if !topic.is_empty() && check_label(topic, MAX_TOPIC_BYTES).is_err() {
        return Err(RoomRefusal::TopicNotOneLine);
    }
    Ok(())
}

/// The room's own budget changed by a `terms` entry: one positive dimension at least, and
/// money only on a priced route.
pub(super) fn check_terms_budget(budget: &Budget, config: &AppConfig) -> Result<(), RoomRefusal> {
    check_budget(
        budget,
        RoomRefusal::BudgetNoDimension,
        RoomRefusal::BudgetZero,
    )?;
    if budget.cost_micros.is_some() && !route_is_priced(config) {
        return Err(RoomRefusal::MoneyUnpriced);
    }
    Ok(())
}

pub(super) fn check_budget(
    budget: &Budget,
    empty: RoomRefusal,
    zero: RoomRefusal,
) -> Result<(), RoomRefusal> {
    if budget.tokens.is_none() && budget.cost_micros.is_none() {
        return Err(empty);
    }
    if budget.tokens == Some(0) || budget.cost_micros == Some(0) {
        return Err(zero);
    }
    Ok(())
}

/// Whether the route this host's turns are served by has a usable, unambiguous price: no price
/// means no money limit, never a free call (AD-2807). The route is what the daemon starts a
/// turn on: the first enabled configured provider entry (the built-in `anthropic` when there is
/// none) with the model the router resolves for a default turn, and every alternative of the
/// failover route keyed by that pair. Each is judged by the strict tariff rule of the 23.7
/// spend limit, which refuses a model id served by two entries without a price of its own.
pub(super) fn route_is_priced(config: &AppConfig) -> bool {
    let providers = &config.provider;
    let provider = providers
        .iter()
        .find(|(_, provider)| provider.enabled)
        .map_or("anthropic", |(id, _)| id.as_str());
    let request = ModelResolutionRequest {
        explicit_override: None,
        tier_hint: None,
        step_kind: None,
        retry_count: 0,
        input_tokens: 0,
        fallback_model: config.model.clone(),
    };
    let model = resolve_effective_model(&request, &config.router).model;
    route_has_tariff(config, &ModelTarget::new(provider, model))
}
