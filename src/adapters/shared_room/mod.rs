//! Shared rooms (Epic 28, Story 28.1): one record that every member host holds, each sender
//! signing its own chain (AD-2801).
//!
//! The name "shared room" keeps this apart from the FR148 orchestration room (AD-2812). Rooms are
//! off by default and nothing here listens, sends or signs unless the trusted switch is on;
//! callers check it before they reach this module.
//!
//! - [`object`]: identifiers, the signed room entry and its canonical bytes (AD-2811).
//! - [`profile`]: the closed rule set of each room protocol version (AD-2814).
//! - [`store`]: the on-disk copy of a room, verified on open (AD-2812).
//! - [`binding`]: the one-session-one-room binding and the locks around it (AD-2808).
//! - [`fold`]: the projection of the signed record (AD-2802).
//! - [`local`]: creating a room on this host, behind the live switch and the writer lease.
//! - [`act`]: the attached writer acting in its room, and the one copy of each room the host keeps.
//! - [`view`]: the room as a surface reads it, projected from the fold.
//! - [`setting`]: turning rooms on or off in the operator's own settings file.
//! - [`wire`]: the frame one host sends another about a room (AD-2811).
//! - [`invites`]: the invites this host holds, of both directions, durable (AD-2804).
//! - [`join`]: inviting a paired peer, answering an invite and confirming the join (AD-2804).
//! - [`live`]: which stored entries may wake an agent: those stored while live with their author.
//! - [`sync`]: head statements, catch-up by pull and the loop that drives them (AD-2801, AD-2805).

mod act;
mod act_bundle;
mod act_decide;
#[cfg(test)]
mod act_decide_tests;
mod act_items;
#[cfg(test)]
mod act_items_tests;
mod act_notices;
mod act_spend;
mod act_stops;
#[cfg(test)]
mod act_talk_tests;
mod admission;
mod approval_clock;
#[cfg(test)]
mod approval_clock_tests;
mod approval_host;
mod approval_link;
#[cfg(test)]
mod approval_link_tests;
mod approval_optin;
#[cfg(test)]
mod approval_optin_tests;
#[cfg(test)]
mod authority_fix_tests;
#[cfg(test)]
mod authority_fold_tests;
#[cfg(test)]
mod authority_perm_tests;
#[cfg(test)]
mod authority_tests;
mod binding;
mod body;
mod bundle_rules;
mod conflict;
mod decide;
#[cfg(test)]
mod decide_profile_tests;
#[cfg(test)]
mod decide_tests;
mod declared;
mod evidence;
mod feeds;
mod fold;
#[cfg(test)]
mod fold_approval_tests;
mod fold_authority;
#[cfg(test)]
mod fold_decide_tests;
mod fold_graph;
#[cfg(test)]
mod fold_items_tests;
#[cfg(test)]
mod fold_merged_tests;
#[cfg(test)]
mod fold_spend_tests;
#[cfg(test)]
mod fold_talk_tests;
#[cfg(test)]
mod fold_tests;
mod invites;
#[cfg(test)]
mod item_tests;
mod join;
mod labels;
mod link;
mod live;
mod local;
mod object;
mod object_approval;
#[cfg(test)]
mod object_approval_tests;
mod object_decide;
#[cfg(test)]
mod object_decide_tests;
mod object_spend;
mod presence;
mod product;
mod profile;
mod sent_back;
mod setting;
mod share_body;
#[cfg(test)]
mod spend_host_tests;
mod spend_journal;
#[cfg(test)]
mod spend_journal_tests;
mod store;
mod switch;
mod sync;
#[cfg(test)]
mod talk_tests;
#[cfg(test)]
mod tests;
mod tool;
mod view;
mod view_approval;
mod view_attention;
mod view_decide;
#[cfg(test)]
mod view_decide_tests;
mod view_spend;
mod wake_window;
pub mod wire;
#[cfg(test)]
mod wire_capture_tests;
#[cfg(test)]
mod work_bundle_tests;
#[cfg(test)]
mod work_flow_tests;
mod work_tool;

pub use act::{
    AgentSay, InviteAction, InviteChoice, InviteDoor, MAX_CARDS, MAX_SHARED, PairedPeer,
    PairedPeers, Prepared, RoomAction,
};
pub use act_decide::{ConflictChoice, DisagreementChoice, MAX_SEND_BACK_REASON_BYTES};
pub use act_items::{
    AgentWork, MAX_ITEM_TITLE_BYTES, MAX_ITEMS_PER_POST, MAX_READ_BYTES, NewItem, WorkReceipt,
    product_notice,
};
pub use act_spend::RoomGate;
pub use admission::{PermitScope, RoomAuthority, RoomPermit};
pub use approval_clock::{DEADLOCK_AFTER, DeadlockClock, WaitClocks, all_taken_wait, skewed_now};
pub use approval_host::OpenWait;
pub use approval_link::{
    ApprovalLink, Detail, FallbackBackend, PrivateOffer, REPLY_WAIT, RoomAnswer,
};
pub use binding::bound_room;
pub use body::{
    BODY_QUOTA_BYTES, BodyAsk, BodyError, BodyRead, BodyStream, Chunk, FETCH_DEADLINE,
    MAX_FETCHES_IN_FLIGHT, MAX_SERVES_IN_FLIGHT,
};
pub use bundle_rules::latest_revision;
pub use conflict::{Facts, MAX_CONFLICTS, Pairs, conflict_pairs, conflict_pairs_capped};
pub use decide::{Cand, Rank, effective, superseded};
pub use declared::{declared, inert};
pub use evidence::{
    HeadRef, MAX_HEAD_REFS, RecordOutcome, SignedHeads, VerifiedHeads, covering, record_outcome,
    sign_heads, verify_heads,
};
pub use fold::{
    BudgetCrossing, Bundle, BundleState, CloseProposal, CloseReason, Concern, Conflict,
    ConflictOutcome, ConflictState, Contribution, Decision, DecisionView, Disagreement,
    DiscussionState, EntryStatus, Equivocation, FallbackSetting, FeedReport, ForcedClose, Invite,
    InviteState, Item, ItemState, Member, MemberState, OwnLimit, OwnReach, Phase, Post, Projection,
    Refusal, Restoration, Role, RoleChange, RoomSpend, RoomWait, RuleFiring, SetError, Summary,
    TermsChange, Totals, VerifiedSet, Void, VoidReason, Wake, WakeHold, fold,
};
pub use invites::{
    BookError, Deadline, InviteBook, InviteDecline, InviteRefusal, InviteVoid, MAX_BOOK_BYTES,
    MAX_RECEIVED, MAX_RECEIVED_PER_PEER, MAX_SENT, ReceivedInvite, ReceivedState, SentInvite,
    SentState,
};
pub use join::{Monotonic, PairedGrant, PairedKeys, RoomJoin, SystemMonotonic};
pub use labels::{MIN_LABEL_DIGITS, contribution_labels, item_labels};
pub use link::{
    Announced, Backoff, PairedRoutes, RoomLink, RoomOps, RoomRoute, RoomRoutes, RoomTransport,
    RouteAsk, SEND_WAIT, SendError, StoreOps, StoreRoutes, Switch,
};
pub use live::{NamedSink, StandingHold};
pub use local::{LeaseProbe, NewRoom, RoomHost, RoomRefusal, operator_label};
pub use object::{
    Actor, ArchiveBody, Budget, ChatBody, ChatBodyV2, ChatBodyV5, CloseProposalBody,
    ContributionBody, CoopBody, DiscussionCloseBody, EntryHash, FeedKey, GenesisBody, Hash32,
    InviteBody, ItemBody, JoinBody, MAX_LABEL_BYTES, MediatorBody, MediatorBodyV5,
    MemberDescriptor, ObjectError, RefusalReason, RefusedBody, ReleaseBody, RemoveBody, RoomId,
    SignedAcceptance, SignedEntry, SuccessionBody, SummaryBody, TakeBody, Terms, TermsBody,
    UnsignedAcceptance, UnsignedEntry, VerifiedEntry, WakeBody, WakeClass, check_label,
    check_leave_body, sign_acceptance, sign_entry, verify_entry,
};
pub use object_approval::{
    ApprovalClearBody, ApprovalWaitBody, FallbackAppliedBody, FallbackOutcome,
    FallbackPermissionBody, MAX_WAIT_ID_BYTES, WaitClass,
};
pub use object_decide::{
    BundleAcceptBody, BundleBody, BundleRef, DecisionBody, MAX_BUNDLE_REFS, MAX_OWN_WORDS_BYTES,
    Outcome, SendBackBody, Target,
};
pub use object_spend::{
    Dimension, ForceCloseBody, HoldBody, HoldReleaseBody, LimitBody, LimitReachedBody, ReopenBody,
    SpendBody, StopReason,
};
pub use presence::{
    FAILED_PROBES_TO_FLIP, PROBE_INTERVAL, Presence, Reach, Standing, authority_holders,
    has_attendance, standing, standing_for, unreachable_members,
};
pub use product::{
    MAX_CHUNK_BYTES, MAX_PRODUCT_BYTES, MAX_TOUCHED_PATHS, Product, ProductError, check_size,
    touched_paths,
};
pub use profile::{
    Kind, MAX_CHAT_TEXT_LOCAL_BYTES, MAX_CHAT_TEXT_WIRE_BYTES, MAX_COVERS, MAX_DEPS,
    MAX_ENTRY_BYTES, MAX_FEED_BYTES, MAX_FEED_ENTRIES, MAX_MEMBERS, MAX_NAME_BYTES, MAX_NAMES,
    MAX_NOTE_BYTES, MAX_PENDING_BYTES, MAX_PENDING_OBJECTS, MAX_REASON_BYTES, MAX_ROOM_BYTES,
    MAX_ROOM_ENTRIES, MAX_SUMMARY_BYTES, MAX_TOPIC_BYTES, Profile,
};
pub use profile::{MAX_DOMAIN_BYTES, MAX_PAIR_RESOLVES, MAX_PATH_BYTES, MAX_RESOLVES};
pub use sent_back::{MAX_SHOWN_REASON_BYTES, SentBackNote, shown_reason};
pub use setting::{DecidingLayer, SettingRefusal, set_rooms};
pub use share_body::MAX_SHARED_BODY_BYTES;
pub use spend_journal::{
    AccountReading, Cumulative, JOURNAL_FILE, RoomAccount, RoomReservation, SpendError,
};
pub use store::{Arrival, Delta, Draft, RoomStore, StoreError};
pub use switch::{RoomMembership, RoomsLayer, RoomsSwitch, SwitchAction, SwitchRefusal};
pub use sync::{MAX_ROUNDS, RoomSync};
pub use tool::{ROOM_TOOL_NAME, RoomTool};
pub use view::{
    BodyState, CardBlock, CardInviter, CardMember, CardShares, ContributionView, DeclaredLabels,
    DiscussionView, EntryKind, INVITE_LIFETIME_MS, InviteCard, InviteView, ItemStateView, ItemView,
    MemberOutcome, MemberStateView, MemberView, OutcomeView, PhaseView, PostKind, PostView,
    RestoredView, RoomView, SentInviteView, ViewAudience, VoidView, VoidWhy,
};
pub use view_approval::{ApprovalsView, FallbackMemberView, WaitView};
pub use view_attention::FALLBACK_VERSION;
pub use view_decide::{
    BundleRefView, BundleStateView, BundleView, ConflictStateView, ConflictView, DecidedView,
    DisagreementView, PositionView,
};
pub use view_spend::{
    AcceptedView, Attention, Band, DimensionView, DiscussionStopView, HoldView, LeftView,
    MemberSpendView, SpendView, StopKind, StopNotice, spend_view, standing_notices, stop_notices,
};
pub use wake_window::{WINDOW as WAKE_WINDOW, WakeWindow};
pub use wire::{ChangedTerms, FallbackRefusal, MAX_BODY_CHUNKS, MAX_BODY_FRAME_BYTES};
pub use work_tool::{WORK_TOOL_NAME, WorkTool};
