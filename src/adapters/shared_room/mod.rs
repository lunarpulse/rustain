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
#[cfg(test)]
mod act_talk_tests;
mod admission;
#[cfg(test)]
mod authority_fix_tests;
#[cfg(test)]
mod authority_fold_tests;
#[cfg(test)]
mod authority_perm_tests;
#[cfg(test)]
mod authority_tests;
mod binding;
mod evidence;
mod feeds;
mod fold;
mod fold_authority;
mod fold_graph;
#[cfg(test)]
mod fold_merged_tests;
#[cfg(test)]
mod fold_talk_tests;
#[cfg(test)]
mod fold_tests;
mod invites;
mod join;
mod link;
mod live;
mod local;
mod object;
mod presence;
mod profile;
mod setting;
mod store;
mod switch;
mod sync;
#[cfg(test)]
mod talk_tests;
#[cfg(test)]
mod tests;
mod tool;
mod view;
pub mod wire;
#[cfg(test)]
mod wire_capture_tests;

pub use act::{
    AgentSay, InviteAction, InviteChoice, InviteDoor, MAX_CARDS, MAX_SHARED, PairedPeer,
    PairedPeers, Prepared, RoomAction,
};
pub use admission::{PermitScope, RoomAuthority, RoomPermit};
pub use binding::bound_room;
pub use evidence::{
    HeadRef, MAX_HEAD_REFS, RecordOutcome, SignedHeads, VerifiedHeads, covering, record_outcome,
    sign_heads, verify_heads,
};
pub use fold::{
    CloseProposal, EntryStatus, Equivocation, Invite, InviteState, Member, MemberState, Phase,
    Post, Projection, Refusal, Restoration, Role, RoleChange, SetError, Summary, TermsChange,
    VerifiedSet, Void, VoidReason, Wake, fold,
};
pub use invites::{
    BookError, Deadline, InviteBook, InviteDecline, InviteRefusal, InviteVoid, MAX_BOOK_BYTES,
    MAX_RECEIVED, MAX_RECEIVED_PER_PEER, MAX_SENT, ReceivedInvite, ReceivedState, SentInvite,
    SentState,
};
pub use join::{Monotonic, PairedGrant, PairedKeys, RoomJoin, SystemMonotonic};
pub use link::{
    Announced, Backoff, PairedRoutes, RoomLink, RoomOps, RoomRoute, RoomRoutes, RoomTransport,
    RouteAsk, SEND_WAIT, SendError, StoreOps, StoreRoutes, Switch,
};
pub use live::NamedSink;
pub use local::{LeaseProbe, NewRoom, RoomHost, RoomRefusal, operator_label};
pub use object::{
    Actor, ArchiveBody, Budget, ChatBody, ChatBodyV2, CloseProposalBody, CoopBody, EntryHash,
    FeedKey, GenesisBody, Hash32, InviteBody, JoinBody, MAX_LABEL_BYTES, MediatorBody,
    MemberDescriptor, ObjectError, RefusalReason, RefusedBody, RemoveBody, RoomId,
    SignedAcceptance, SignedEntry, SuccessionBody, SummaryBody, Terms, TermsBody,
    UnsignedAcceptance, UnsignedEntry, VerifiedEntry, WakeBody, WakeClass, check_label,
    check_leave_body, sign_acceptance, sign_entry, verify_entry,
};
pub use presence::{
    FAILED_PROBES_TO_FLIP, PROBE_INTERVAL, Presence, Reach, Standing, authority_holders,
    has_attendance, standing, standing_for, unreachable_members,
};
pub use profile::{
    Kind, MAX_CHAT_TEXT_LOCAL_BYTES, MAX_CHAT_TEXT_WIRE_BYTES, MAX_COVERS, MAX_DEPS,
    MAX_ENTRY_BYTES, MAX_FEED_BYTES, MAX_FEED_ENTRIES, MAX_MEMBERS, MAX_NAME_BYTES, MAX_NAMES,
    MAX_NOTE_BYTES, MAX_PENDING_BYTES, MAX_PENDING_OBJECTS, MAX_REASON_BYTES, MAX_ROOM_BYTES,
    MAX_ROOM_ENTRIES, MAX_SUMMARY_BYTES, MAX_TOPIC_BYTES, Profile,
};
pub use setting::{DecidingLayer, SettingRefusal, set_rooms};
pub use store::{Arrival, Delta, Draft, RoomStore, StoreError};
pub use switch::{RoomMembership, RoomsLayer, RoomsSwitch, SwitchAction, SwitchRefusal};
pub use sync::{MAX_ROUNDS, RoomSync};
pub use tool::{ROOM_TOOL_NAME, RoomTool};
pub use view::{
    CardBlock, CardInviter, CardMember, CardShares, DeclaredLabels, EntryKind, INVITE_LIFETIME_MS,
    InviteCard, InviteView, MemberOutcome, MemberStateView, MemberView, OutcomeView, PhaseView,
    PostKind, PostView, RestoredView, RoomView, SentInviteView, ViewAudience, VoidView, VoidWhy,
};
pub use wire::ChangedTerms;
