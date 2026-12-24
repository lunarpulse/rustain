//! Room protocol profiles (AD-2814, ADR-28-1-08) and the stateless rules of each.
//!
//! A profile is a closed set of entry kinds and rules. The genesis entry pins one version for
//! the life of the room; a host creates rooms at its highest version and keeps serving the
//! older ones it implements. Everything here judges one entry on its own: whether the feed
//! chain, the authority fold or the membership allow it is a question for the store and the
//! projection.

use super::object::{Actor, ChatBody, GenesisBody, ObjectError, UnsignedEntry, invalid};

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
}

impl Kind {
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

/// The closed rule set of one room protocol version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Profile {
    version: u16,
    kinds: &'static [Kind],
}

impl Profile {
    /// The highest version this host implements: new rooms are created at it.
    pub const HIGHEST_VERSION: u16 = 1;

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
            other => Err(ObjectError::UnsupportedVersion(other)),
        }
    }

    #[must_use]
    pub fn version(&self) -> u16 {
        self.version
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
                GenesisBody::from_value(&entry.body, self.version)?;
            }
            kind => {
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
                if kind == Kind::Chat {
                    if entry.actor != Actor::Operator {
                        return Err(invalid("actor", "chat is written by the operator"));
                    }
                    ChatBody::from_value(&entry.body)?;
                } else if !entry.body.is_object() {
                    return Err(invalid("body", "not an object"));
                }
            }
        }
        Ok(())
    }
}
