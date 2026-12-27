//! The bodies of the four kinds Story 28.4 adds (AD-2814, profile 5): `bundle`,
//! `bundle_accept`, `send_back` and `decision`. Each parses strictly (exactly its fields, the
//! canonical form) and checks its own bounds; who may write it, and whether what it names
//! exists, are the fold's questions, not these.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::object::{EntryHash, ObjectError, check_label, invalid, is_plain_chat};
use super::profile::MAX_ENTRY_BYTES;

/// Contributions one bundle may point at.
pub const MAX_BUNDLE_REFS: usize = 16;
/// Bytes of the operator's own words in a decision, counted in UTF-8 bytes.
pub const MAX_OWN_WORDS_BYTES: usize = 240;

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

/// Whether `items` is a strictly ascending list.
fn ascending(items: &[EntryHash]) -> bool {
    items.windows(2).all(|pair| pair[0] < pair[1])
}

/// One line of a bundle: a contribution that stands for its item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleRef {
    pub item: EntryHash,
    pub contribution: EntryHash,
}

/// The body of a `bundle`: the integrating agent's list of the contributions that make up one
/// feature, at a revision. A bundle never carries a product.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleBody {
    /// The first bundle of the lineage; absent on revision 1.
    pub lineage: Option<EntryHash>,
    /// From 1; a later revision replaces the earlier ones of its lineage.
    pub revision: u32,
    /// Ascending by item, one contribution per item, at most [`MAX_BUNDLE_REFS`].
    pub refs: Vec<BundleRef>,
}

impl BundleBody {
    /// # Errors
    ///
    /// The body is not exactly `{lineage, revision, refs}`; the revision is 0; the lineage is
    /// absent after the first revision or present on it; `refs` has more than
    /// [`MAX_BUNDLE_REFS`] lines or its items are not strictly ascending.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse(body, "not a bundle body")?;
        if parsed.revision == 0 || parsed.lineage.is_some() != (parsed.revision > 1) {
            return Err(invalid(
                "lineage",
                "present exactly on a revision after the first",
            ));
        }
        if parsed.refs.len() > MAX_BUNDLE_REFS
            || !parsed
                .refs
                .windows(2)
                .all(|pair| pair[0].item < pair[1].item)
        {
            return Err(invalid("refs", "not a short list ascending by item"));
        }
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }
}

/// The body of a `bundle_accept`: a decider accepts one revision of a bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleAcceptBody {
    pub bundle: EntryHash,
}

impl BundleAcceptBody {
    /// # Errors
    ///
    /// The body is not exactly `{bundle}`.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        parse(body, "not a bundle accept body")
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }
}

/// The body of a `send_back`: a decider returns some items of one bundle revision to their
/// holders, with a reason they will read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendBackBody {
    pub bundle: EntryHash,
    /// Strictly ascending, at least one, at most [`MAX_BUNDLE_REFS`].
    pub items: Vec<EntryHash>,
    /// One block of plain text (newline and tab allowed) with a visible character, within
    /// [`MAX_ENTRY_BYTES`]; the 4 KiB shown by a host is a limit of its authoring frame, not of
    /// the record.
    pub reason: String,
}

impl SendBackBody {
    /// # Errors
    ///
    /// The body is not exactly `{bundle, items, reason}`; `items` is empty, longer than
    /// [`MAX_BUNDLE_REFS`] or not strictly ascending; the reason is empty, all white space,
    /// above [`MAX_ENTRY_BYTES`] or holds a control (other than newline and tab) or
    /// bidirectional character.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse(body, "not a send back body")?;
        if parsed.items.is_empty()
            || parsed.items.len() > MAX_BUNDLE_REFS
            || !ascending(&parsed.items)
        {
            return Err(invalid("items", "not a short strictly ascending list"));
        }
        if parsed.reason.len() > MAX_ENTRY_BYTES
            || !is_plain_chat(&parsed.reason)
            || !parsed.reason.chars().any(|c| !c.is_whitespace())
        {
            return Err(invalid("reason", "not one plain block of visible text"));
        }
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }
}

/// What a decision is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    /// Two conflicting contributions, `a` the lower hash.
    Conflict { a: EntryHash, b: EntryHash },
    /// An item on which members posted different positions.
    Disagreement { item: EntryHash },
}

/// What the decider chose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    /// A conflict: the contribution that resolves it stands.
    Accept { resolution: EntryHash },
    /// A conflict: both stay as they are.
    KeepBoth,
    /// A disagreement: this position is chosen.
    Pick { position: EntryHash },
    /// A disagreement: the operator's own words, at most [`MAX_OWN_WORDS_BYTES`] bytes.
    OwnWords { text: String },
}

/// The body of a `decision`, written by an operator (never an agent).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionBody {
    pub target: Target,
    pub outcome: Outcome,
}

impl DecisionBody {
    /// # Errors
    ///
    /// The body is not exactly `{target, outcome}`; a conflict's `a` is not below its `b`; the
    /// outcome does not fit the target (a conflict takes `accept` or `keep_both`, a
    /// disagreement `pick` or `own_words`); or the own words are not one visible line of at
    /// most [`MAX_OWN_WORDS_BYTES`] bytes.
    pub fn from_value(body: &Value) -> Result<Self, ObjectError> {
        let parsed: Self = parse(body, "not a decision body")?;
        if let Target::Conflict { a, b } = parsed.target {
            if a >= b {
                return Err(invalid("target", "a conflict names its lower hash first"));
            }
        }
        let fits = matches!(
            (&parsed.target, &parsed.outcome),
            (
                Target::Conflict { .. },
                Outcome::Accept { .. } | Outcome::KeepBoth
            ) | (
                Target::Disagreement { .. },
                Outcome::Pick { .. } | Outcome::OwnWords { .. }
            )
        );
        if !fits {
            return Err(invalid("outcome", "does not fit the target"));
        }
        if let Outcome::OwnWords { text } = &parsed.outcome {
            check_label(text, MAX_OWN_WORDS_BYTES)?;
        }
        Ok(parsed)
    }

    /// # Errors
    ///
    /// The body cannot be written as JSON.
    pub fn to_value(&self) -> Result<Value, ObjectError> {
        write(self)
    }
}
