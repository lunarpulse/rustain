//! The bodies of the four kinds Story 28.5 adds (AD-2809, profile 7): `fallback_permission`,
//! `approval_wait`, `approval_clear` and `fallback_applied`. Each parses strictly (exactly its
//! fields, the canonical form) and checks its own bounds; who may write it, and whether what it
//! names exists, are the fold's questions, not these.
//!
//! None of them carries a call: a wait names a request by its public ID and class, and nothing
//! else about it. The private text of a call never enters the record.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::object::{EntryHash, ObjectError, check_label, invalid};
use crate::domain::models::PeerId;

/// Bytes of the request ID a wait names.
pub const MAX_WAIT_ID_BYTES: usize = 128;

/// Parse `body` as exactly `T` and refuse any spelling other than the canonical one.
fn parse<'a, T>(body: &'a Value, what: &'static str) -> Result<T, ObjectError>
where
    T: Deserialize<'a> + Serialize,
{
    let parsed = T::deserialize(body).map_err(|_| invalid("body", what))?;
    let written = serde_json::to_value(&parsed).map_err(|_| ObjectError::Malformed)?;
    if written != *body {
        return Err(ObjectError::Noncanonical);
    }
    Ok(parsed)
}

fn write<T: Serialize>(body: &T) -> Result<Value, ObjectError> {
    serde_json::to_value(body).map_err(|_| ObjectError::Malformed)
}

/// What kind of approval a waiting call needs. Only an ordinary wait can ever be answered from
/// another host; the other two are shown and counted, never answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitClass {
    /// An ordinary tool approval.
    Ordinary,
    /// An elevated one: it widens what the agent may do.
    Elevated,
    /// A consent the operator gives about itself.
    Consent,
}

/// The body of a `fallback_permission`: the member's operator turns the fallback on or off for
/// this membership. Absent means off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackPermissionBody {
    pub on: bool,
}

impl FallbackPermissionBody {
    /// # Errors
    ///
    /// The body is not exactly `{on}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse(body, "not a fallback permission body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }
}

/// The body of an `approval_wait`: a call of the author's agent has waited for its operator.
/// The entry's own hash names this occurrence; `id` is the request's public ID and may repeat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalWaitBody {
    pub id: String,
    pub class: WaitClass,
}

impl ApprovalWaitBody {
    /// # Errors
    ///
    /// The body is not exactly `{id, class}`, or the ID is not one visible line of at most
    /// [`MAX_WAIT_ID_BYTES`] bytes.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse(body, "not an approval wait body")?;
        check_label(&parsed.id, MAX_WAIT_ID_BYTES)?;
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }
}

/// The body of an `approval_clear`: the wait it names is over, however it ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalClearBody {
    pub wait: EntryHash,
}

impl ApprovalClearBody {
    /// # Errors
    ///
    /// The body is not exactly `{wait}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse(body, "not an approval clear body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }
}

/// What the waiting host accepted from the creator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackOutcome {
    /// The host accepted an allow-once answer.
    AllowOnce,
    /// The host accepted a deny answer.
    Deny,
}

/// The body of a `fallback_applied`: the waiting host accepted `creator`'s answer to `wait`.
/// It records that the host accepted the answer, not that the tool succeeded, and it changes no
/// policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackAppliedBody {
    pub wait: EntryHash,
    pub creator: PeerId,
    pub outcome: FallbackOutcome,
    /// The entry that shows `creator` held the creator's authority when the host accepted its
    /// answer: the `succession` that installed it, or the genesis for the founder. The fold
    /// judges the authority at that entry, so a handover that arrives before the record is
    /// written (or repaired) does not void an answer that was valid when it was accepted. Without
    /// it the authority is judged at this entry itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<EntryHash>,
}

impl FallbackAppliedBody {
    /// # Errors
    ///
    /// The body is not exactly `{wait, creator, outcome}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse(body, "not a fallback applied body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }
}
