//! Guest links over the paired connection (Story 26.4, ADR-26-4-01): one paired host lets
//! another watch, and then steer, the live session of its agent.
//!
//! This is the share protocol of the two hosts, not an attach: no guest ever reaches the
//! daemon socket. Roles come in one at a time ([`grant::ACTIVE_ROLES`]): a host offers, mints and
//! serves only the roles that are active, and a request to hold or send anything else is
//! answered `Sharing is off.`
//!
//! - [`grant`]: the roles, their options, the fence a grant lives inside and which roles are
//!   active.
//! - [`link`]: the text a person copies from one host to the other.
//! - [`wire`]: the frames the two hosts exchange (`MessageKind::Share`) and their strict decoder.
//! - [`door`]: how a frame is signed into an envelope and read out of a verified one, and the
//!   door an ingress hands it to.

pub mod clock;
pub mod door;
pub mod feed;
pub mod grant;
pub mod holder;
pub mod issuer;
pub mod lane;
pub mod link;
pub mod offers;
pub mod projection;
pub mod say;
pub mod setting;
pub mod wire;
#[cfg(test)]
mod wire_tests;

pub use grant::{ACTIVE_ROLES, GrantError, GrantFence, GrantOptions, Role, RoleSet};
pub use link::{HolderProof, LinkError, LinkId, LinkSecret, LinkText, ShareLink};
pub use wire::{
    ChunkBody, ChunkData, ClaimBody, CountsBody, Cursor, DecideBody, Decision, DeltaBody, EndBody,
    EndReason, GrantFacts, MAX_CHUNK_BYTES, MAX_SHARE_BODY_BYTES, MAX_SNAPSHOT_BYTES, OfferBody,
    OfferChoice, OfferKind, PrivateText, PullBody, ResumeBody, RevokeBody, SHARE_WIRE_VERSION,
    ShareError, ShareFrame, ShareOp, ShareRefusal, ShareReply, StopBody, TurnBody, WithdrawBody,
    decode_share, encode_share,
};

/// What the daemon answers every share request until a later slice serves it.
pub const SHARING_OFF: &str = "Sharing is off.";
