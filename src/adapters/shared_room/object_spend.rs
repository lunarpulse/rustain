//! The bodies of the seven kinds Story 28.6 adds (AD-2807, AD-2808, profile 8): `spend`,
//! `limit`, `limit_reached`, `force_close`, `reopen`, `hold` and `hold_release`. Each parses
//! strictly (exactly its fields, the canonical form) and checks its own bounds; who may write
//! it, and whether what it names exists, are the profile's and the fold's questions.
//!
//! None of them carries a prompt, a reply, a path or a price list: a spend report is two
//! numbers, and the rest names entries by hash.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::object::{Budget, EntryHash, FeedKey, Hash32, ObjectError, invalid};
use crate::domain::models::PeerId;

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

/// One thing a budget limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dimension {
    Tokens,
    Cost,
}

impl Dimension {
    /// Both dimensions, in the order a screen lists them.
    pub const ALL: [Self; 2] = [Self::Tokens, Self::Cost];

    /// The limit `budget` sets for this dimension, if any.
    #[must_use]
    pub fn limit_of(self, budget: &Budget) -> Option<u64> {
        match self {
            Self::Tokens => budget.tokens,
            Self::Cost => budget.cost_micros,
        }
    }
}

/// Why a discussion was closed without its opener answering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// Thirty chats went by with no contribution of the item's holder.
    Length,
    /// The room's budget is reached.
    Budget,
}

/// The body of a `spend`: the author feed's cumulative spend since its membership began.
///
/// `tokens` counts every reserved or measured token the feed's host has charged. `cost_micros`
/// is the cost in USD micros, rounded up; `None` means the cost is not known, never zero. A
/// later report may not turn a known cost into a smaller one, nor an unknown cost into a known
/// one (the fold voids it): an unknown part is never forgotten.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpendBody {
    pub tokens: u64,
    pub cost_micros: Option<u64>,
}

impl SpendBody {
    /// # Errors
    ///
    /// The body is not exactly `{tokens, cost_micros}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse(body, "not a spend body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }

    /// The reported value of `dimension`; `None` for an unknown cost.
    #[must_use]
    pub fn of(&self, dimension: Dimension) -> Option<u64> {
        match dimension {
            Dimension::Tokens => Some(self.tokens),
            Dimension::Cost => self.cost_micros,
        }
    }

    /// Whether `self` may follow `earlier` in one feed: nothing known shrinks and nothing
    /// unknown becomes known.
    #[must_use]
    pub fn follows(&self, earlier: &Self) -> bool {
        self.tokens >= earlier.tokens
            && match (earlier.cost_micros, self.cost_micros) {
                (Some(before), Some(now)) => now >= before,
                (Some(_) | None, None) => true,
                (None, Some(_)) => false,
            }
    }
}

/// The body of a `limit`: the author's operator sets the own limit of this membership. It
/// replaces the limit the member's descriptor or an earlier `limit` set, and never clears spend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitBody {
    pub limit: Budget,
}

impl LimitBody {
    /// # Errors
    ///
    /// The body is not exactly `{limit}`, or the limit sets no dimension or a zero one.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse(body, "not a limit body")?;
        parsed.limit.check("limit")?;
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }
}

/// The body of a `limit_reached`: the author's host attests that its settled spend reached the
/// own limit of `dimension`. It does not say a request was too large for the remainder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitReachedBody {
    pub dimension: Dimension,
}

impl LimitReachedBody {
    /// # Errors
    ///
    /// The body is not exactly `{dimension}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse(body, "not a limit reached body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }
}

/// The body of a `force_close`: the discussion of `item` at `epoch` (the number of effective
/// reopens before it, 0 for the first) closes for `reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForceCloseBody {
    pub item: EntryHash,
    pub epoch: u32,
    pub reason: StopReason,
}

impl ForceCloseBody {
    /// # Errors
    ///
    /// The body is not exactly `{item, epoch, reason}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse(body, "not a force close body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }
}

/// The body of a `reopen`: the opener's operator reopens `item`, naming the close in force.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReopenBody {
    pub item: EntryHash,
    pub close: EntryHash,
}

impl ReopenBody {
    /// # Errors
    ///
    /// The body is not exactly `{item, close}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse(body, "not a reopen body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }
}

/// The body of a `hold`: the author, the target host, attests that the feed `(waker,
/// membership)` named it too often without progress, and names the naming that crossed the
/// limit. The sender never sets another host's clock: only the target writes this.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldBody {
    pub waker: PeerId,
    pub membership: Hash32,
    pub naming: EntryHash,
}

impl HoldBody {
    /// # Errors
    ///
    /// The body is not exactly `{waker, membership, naming}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse(body, "not a hold body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }

    /// The feed the hold names.
    #[must_use]
    pub fn waker_feed(&self) -> FeedKey {
        FeedKey {
            author: self.waker.clone(),
            membership: self.membership,
        }
    }
}

/// The body of a `hold_release`: the hold it names, written by the same target feed, is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldReleaseBody {
    pub hold: EntryHash,
}

impl HoldReleaseBody {
    /// # Errors
    ///
    /// The body is not exactly `{hold}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse(body, "not a hold release body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }
}
