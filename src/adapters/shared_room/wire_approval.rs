//! The two operations of room profile 7 that carry a private answer (Story 28.5, F5):
//! `approval_detail` (the creator's host asks the waiting host for one wait's exact call, and the
//! waiting host answers) and `fallback` (the creator's host answers one wait, and the waiting
//! host says what it did). A child of `wire`: it reads the frame with the same strict helpers.
//!
//! The call text rides only in an `approval_detail` reply, from the waiting host to the member
//! that asked, inside a signed frame bound to that member's host. It is never part of a room
//! entry, and no `Debug` of a frame shows it ([`PrivateText`]).

use serde_json::{Value, json};

use super::{Fields, LinkError, RoomOp, entry_hash, leaf, token};
use crate::adapters::share::PrivateText;
use crate::adapters::shared_room::object::EntryHash;
use crate::adapters::shared_room::object_approval::FallbackOutcome;

/// Bytes of the call text one reply carries: the bound of a guest offer.
pub const MAX_DETAIL_TEXT_BYTES: usize = 16 * 1024;
/// Bytes of an offer id.
pub const MAX_OFFER_ID_BYTES: usize = 64;

/// Why the waiting host did not do what the creator's host asked. Classes only; the sender words
/// its own message. `NotConfirmed` is never sent: it is what the asker says when no answer came.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackRefusal {
    /// The asker is not this room's current creator.
    NotCreator,
    /// The asker or this host is not a current member of a profile-7 room.
    NotMember,
    /// This member's operator has not turned the fallback on, here or in the record.
    PermissionOff,
    /// This host has not seen its own 1,800 s of every holder waiting.
    TooSoon,
    /// The wait is not one this host published, or it is over.
    UnknownWait,
    /// The offer is not the open one for this wait and creator, or the call changed.
    Stale,
    /// A protected, restricted or foreign call: shown in the room, never answered from it.
    NotPermitted,
    /// The authority this answer rode on ended while it was being judged.
    Fenced,
    /// Rooms off, no session bound, or no approval runtime here.
    Unavailable,
    /// Another review of this wait is being served.
    Busy,
    /// No answer came back, so nothing is known to have happened. Local only.
    NotConfirmed,
}

impl FallbackRefusal {
    const ALL: [Self; 10] = [
        Self::NotCreator,
        Self::NotMember,
        Self::PermissionOff,
        Self::TooSoon,
        Self::UnknownWait,
        Self::Stale,
        Self::NotPermitted,
        Self::Fenced,
        Self::Unavailable,
        Self::Busy,
    ];

    const fn token(self) -> &'static str {
        match self {
            Self::NotCreator => "not_creator",
            Self::NotMember => "not_member",
            Self::PermissionOff => "permission_off",
            Self::TooSoon => "too_soon",
            Self::UnknownWait => "unknown_wait",
            Self::Stale => "stale",
            Self::NotPermitted => "not_permitted",
            Self::Fenced => "fenced",
            Self::Unavailable => "unavailable",
            Self::Busy => "busy",
            // Never encoded; an encoder that reaches it sends the most cautious class.
            Self::NotConfirmed => "unavailable",
        }
    }

    fn from_token(text: &str) -> Result<Self, LinkError> {
        Self::ALL
            .into_iter()
            .find(|class| class.token() == text)
            .ok_or(LinkError::Malformed)
    }
}

/// What the waiting host says to an `approval_detail` ask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetailReply {
    /// The whole call and the offer that authorizes one allow of exactly it.
    Exact {
        offer: String,
        text: PrivateText,
    },
    /// The call exists but cannot be shown whole here. There is no offer: nothing can be
    /// allowed, and a deny still can.
    Unavailable,
    Refused(FallbackRefusal),
}

/// One `approval_detail` frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalDetail {
    /// Creator's host to the waiting host.
    Ask { wait: EntryHash },
    /// Waiting host back to the host that asked.
    Reply { wait: EntryHash, reply: DetailReply },
}

/// What the creator's host answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireChoice {
    /// Allow once, by the offer the exact detail came with.
    AllowOnce { offer: String },
    /// Deny the exact wait. Needs no detail.
    Deny,
}

/// One `fallback` frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fallback {
    /// Creator's host to the waiting host. Names the exact wait, never "the latest".
    Answer { wait: EntryHash, choice: WireChoice },
    /// Waiting host back: it accepted the answer (and says which), or it did not.
    Result {
        wait: EntryHash,
        outcome: Result<FallbackOutcome, FallbackRefusal>,
    },
}

fn offer_id(raw: &serde_json::value::RawValue) -> Result<String, LinkError> {
    let text: String = leaf(raw)?;
    if text.is_empty()
        || text.len() > MAX_OFFER_ID_BYTES
        || !text.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return Err(LinkError::Malformed);
    }
    Ok(text)
}

/// The call text: within its bound, printable (newline and tab allowed), not empty.
fn check_detail(text: &str) -> Result<(), LinkError> {
    if text.is_empty()
        || text.len() > MAX_DETAIL_TEXT_BYTES
        || text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err(LinkError::Malformed);
    }
    Ok(())
}

pub(super) fn decode_detail(mut args: Fields<'_>) -> Result<RoomOp, LinkError> {
    let wait = entry_hash(args.take("wait")?)?;
    let detail = match (args.take_opt("reply"), args.take_opt("ask")) {
        (None, Some(ask)) => {
            if token(ask)? != "ask" {
                return Err(LinkError::Malformed);
            }
            ApprovalDetail::Ask { wait }
        }
        (Some(reply), None) => {
            let mut fields = super::parse_fields(reply.get())?;
            let reply = match (
                fields.take_opt("exact"),
                fields.take_opt("unavailable"),
                fields.take_opt("refused"),
            ) {
                (Some(exact), None, None) => {
                    let mut inner = super::parse_fields(exact.get())?;
                    let offer = offer_id(inner.take("offer")?)?;
                    let text: String = leaf(inner.take("text")?)?;
                    inner.finish()?;
                    check_detail(&text)?;
                    DetailReply::Exact {
                        offer,
                        text: PrivateText::new(text),
                    }
                }
                (None, Some(flag), None) => {
                    if token(flag)? != "unavailable" {
                        return Err(LinkError::Malformed);
                    }
                    DetailReply::Unavailable
                }
                (None, None, Some(class)) => {
                    DetailReply::Refused(FallbackRefusal::from_token(token(class)?)?)
                }
                _ => return Err(LinkError::Malformed),
            };
            fields.finish()?;
            ApprovalDetail::Reply { wait, reply }
        }
        _ => return Err(LinkError::Malformed),
    };
    args.finish()?;
    Ok(RoomOp::ApprovalDetail(detail))
}

pub(super) fn decode_fallback(mut args: Fields<'_>) -> Result<RoomOp, LinkError> {
    let wait = entry_hash(args.take("wait")?)?;
    let fallback = match (args.take_opt("answer"), args.take_opt("result")) {
        (Some(answer), None) => {
            let mut fields = super::parse_fields(answer.get())?;
            let choice = match (fields.take_opt("allow_once"), fields.take_opt("deny")) {
                (Some(offer), None) => WireChoice::AllowOnce {
                    offer: offer_id(offer)?,
                },
                (None, Some(flag)) => {
                    if token(flag)? != "deny" {
                        return Err(LinkError::Malformed);
                    }
                    WireChoice::Deny
                }
                _ => return Err(LinkError::Malformed),
            };
            fields.finish()?;
            Fallback::Answer { wait, choice }
        }
        (None, Some(result)) => {
            let mut fields = super::parse_fields(result.get())?;
            let outcome = match (fields.take_opt("applied"), fields.take_opt("refused")) {
                (Some(applied), None) => Ok(match token(applied)? {
                    "allow_once" => FallbackOutcome::AllowOnce,
                    "deny" => FallbackOutcome::Deny,
                    _ => return Err(LinkError::Malformed),
                }),
                (None, Some(class)) => Err(FallbackRefusal::from_token(token(class)?)?),
                _ => return Err(LinkError::Malformed),
            };
            fields.finish()?;
            Fallback::Result { wait, outcome }
        }
        _ => return Err(LinkError::Malformed),
    };
    args.finish()?;
    Ok(RoomOp::Fallback(fallback))
}

pub(super) fn detail_value(detail: &ApprovalDetail) -> Result<(&'static str, Value), LinkError> {
    let value = match detail {
        ApprovalDetail::Ask { wait } => json!({ "wait": wait, "ask": "ask" }),
        ApprovalDetail::Reply { wait, reply } => {
            let reply = match reply {
                DetailReply::Exact { offer, text } => {
                    check_detail(text.expose())?;
                    if offer.is_empty() || offer.len() > MAX_OFFER_ID_BYTES {
                        return Err(LinkError::Malformed);
                    }
                    json!({ "exact": { "offer": offer, "text": text.expose() } })
                }
                DetailReply::Unavailable => json!({ "unavailable": "unavailable" }),
                DetailReply::Refused(class) => json!({ "refused": class.token() }),
            };
            json!({ "wait": wait, "reply": reply })
        }
    };
    Ok(("approval_detail", value))
}

pub(super) fn fallback_value(fallback: &Fallback) -> (&'static str, Value) {
    let value = match fallback {
        Fallback::Answer { wait, choice } => {
            let answer = match choice {
                WireChoice::AllowOnce { offer } => json!({ "allow_once": offer }),
                WireChoice::Deny => json!({ "deny": "deny" }),
            };
            json!({ "wait": wait, "answer": answer })
        }
        Fallback::Result { wait, outcome } => {
            let result = match outcome {
                Ok(FallbackOutcome::AllowOnce) => json!({ "applied": "allow_once" }),
                Ok(FallbackOutcome::Deny) => json!({ "applied": "deny" }),
                Err(class) => json!({ "refused": class.token() }),
            };
            json!({ "wait": wait, "result": result })
        }
    };
    ("fallback", value)
}
