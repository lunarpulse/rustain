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
//! - [`setting`]: turning rooms on or off in the operator's own settings file.
//! - [`wire`]: the frame one host sends another about a room (AD-2811).

mod binding;
mod evidence;
mod feeds;
mod fold;
#[cfg(test)]
mod fold_tests;
mod local;
mod object;
mod profile;
mod setting;
mod store;
#[cfg(test)]
mod tests;
pub mod wire;

pub use binding::bound_room;
pub use evidence::{
    HeadRef, MAX_HEAD_REFS, RecordOutcome, SignedHeads, VerifiedHeads, record_outcome, sign_heads,
    verify_heads,
};
pub use fold::{
    EntryStatus, Equivocation, Invite, InviteState, Member, MemberState, Post, Projection, Refusal,
    SetError, TermsChange, VerifiedSet, Void, VoidReason, fold,
};
pub use local::{LeaseProbe, MemberView, NewRoom, RoomHost, RoomRefusal, RoomView};
pub use object::{
    Actor, Budget, ChatBody, EntryHash, FeedKey, GenesisBody, Hash32, InviteBody, JoinBody,
    MemberDescriptor, ObjectError, RefusalReason, RefusedBody, RemoveBody, RoomId,
    SignedAcceptance, SignedEntry, Terms, TermsBody, UnsignedAcceptance, UnsignedEntry,
    VerifiedEntry, check_leave_body, sign_acceptance, sign_entry, verify_entry,
};
pub use profile::{
    Kind, MAX_CHAT_TEXT_LOCAL_BYTES, MAX_CHAT_TEXT_WIRE_BYTES, MAX_DEPS, MAX_ENTRY_BYTES,
    MAX_FEED_BYTES, MAX_FEED_ENTRIES, MAX_MEMBERS, MAX_NAME_BYTES, MAX_PENDING_BYTES,
    MAX_PENDING_OBJECTS, MAX_ROOM_BYTES, MAX_ROOM_ENTRIES, MAX_TOPIC_BYTES, Profile,
};
pub use setting::{DecidingLayer, SettingRefusal, set_rooms};
pub use store::{Arrival, Delta, Draft, RoomStore, StoreError};
