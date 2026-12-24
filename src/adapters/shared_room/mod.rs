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

mod binding;
mod object;
mod profile;
mod store;
#[cfg(test)]
mod tests;

pub use binding::bound_room;
pub use object::{
    Actor, Budget, ChatBody, EntryHash, FeedKey, GenesisBody, Hash32, MemberDescriptor,
    ObjectError, RoomId, SignedEntry, UnsignedEntry, VerifiedEntry, sign_entry, verify_entry,
};
pub use profile::{
    Kind, MAX_CHAT_TEXT_LOCAL_BYTES, MAX_CHAT_TEXT_WIRE_BYTES, MAX_DEPS, MAX_ENTRY_BYTES,
    MAX_FEED_BYTES, MAX_FEED_ENTRIES, MAX_NAME_BYTES, MAX_ROOM_BYTES, MAX_ROOM_ENTRIES,
    MAX_TOPIC_BYTES, Profile,
};
pub use store::{RoomStore, StoreError};
