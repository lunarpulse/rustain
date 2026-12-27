//! The operator decides on the host (Story 28.4, ADR-28-4-01): accept a bundle revision, send
//! some of its items back, decide a conflict, decide a disagreement.
//!
//! Every one is the operator's own act, `actor operator`: no model writes it and none is woken
//! by it (a send-back wakes the holders it names, through the normal naming rules, and nothing
//! else does). The host judges each on its own copy before it signs anything: who may decide,
//! whether the revision is still the latest, whether the target exists and is still open. The
//! fold judges the same rules again on every host, in the decision's own causal past.
//!
//! A refusal is one fixed sentence. The two that name something (`Replaced by r2.`, `That
//! decision was already made by Kira (creator).`) tell this host's operator the full sentence
//! through the host's own notice, as a body too large to post does; the refusal itself carries
//! no text.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::act::{RoomAction, authority_refusal};
use super::fold::{Bundle, BundleState, ConflictState, Projection};
use super::local::{RoomHost, RoomRefusal};
use super::object::{EntryHash, ObjectError, check_label, is_plain_chat};
use super::object_decide::{
    BundleAcceptBody, DecisionBody, MAX_BUNDLE_REFS, MAX_OWN_WORDS_BYTES, Outcome, SendBackBody,
    Target,
};
use super::profile::Kind;
use super::store::RoomStore;
use super::view_decide::decider_label;
use crate::domain::models::PeerId;

/// The longest reason a host's authoring frame takes, in bytes. The record bounds it only by
/// the entry limit.
pub const MAX_SEND_BACK_REASON_BYTES: usize = 4 * 1024;

/// What the operator chose for a conflict. `Accept` is offered only with a candidate: a
/// contribution that names both in `resolves`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum ConflictChoice {
    Accept { resolution: EntryHash },
    KeepBoth,
}

/// What the operator chose for a disagreement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum DisagreementChoice {
    Pick { position: EntryHash },
    OwnWords { text: String },
}

/// The limits of a decision frame that need no file: a reason, items to send back, own words.
pub(super) fn check_decide(action: &RoomAction) -> Result<(), RoomRefusal> {
    match action {
        RoomAction::SendBack { items, reason, .. } => {
            if items.is_empty() {
                return Err(RoomRefusal::NothingSelected);
            }
            if reason.trim().is_empty() {
                return Err(RoomRefusal::ReasonEmpty);
            }
            if reason.len() > MAX_SEND_BACK_REASON_BYTES {
                return Err(RoomRefusal::ReasonTooLong);
            }
            if !is_plain_chat(reason) {
                return Err(RoomRefusal::TextNotPlain);
            }
            Ok(())
        }
        RoomAction::DecideDisagreement {
            outcome: DisagreementChoice::OwnWords { text },
            ..
        } => check_label(text, MAX_OWN_WORDS_BYTES).map_err(|_| RoomRefusal::OwnWordsInvalid),
        _ => Ok(()),
    }
}

/// How many revisions deep a replacement chain is followed.
const MAX_CHAIN: usize = 64;

impl RoomHost {
    /// The entry an operator's decision makes, judged on this host's copy. `me` is this host's
    /// agent, the operator's member.
    pub(super) fn decide_parts(
        &self,
        store: &RoomStore,
        projection: &Projection,
        me: &PeerId,
        action: &RoomAction,
    ) -> Result<(Kind, Result<Value, ObjectError>), RoomRefusal> {
        if !store.profile().has(Kind::Decision) {
            return Err(RoomRefusal::EntryRefused);
        }
        if !projection.may_decide(me) {
            return Err(match authority_refusal(projection, me) {
                RoomRefusal::NoLongerCoop => RoomRefusal::NoLongerCoop,
                _ => RoomRefusal::NotDecider,
            });
        }
        match action {
            RoomAction::AcceptBundle { bundle } => {
                self.current_bundle(store, projection, bundle)?;
                Ok((
                    Kind::BundleAccept,
                    BundleAcceptBody { bundle: *bundle }.to_value(),
                ))
            }
            RoomAction::SendBack {
                bundle,
                items,
                reason,
            } => {
                let found = self.current_bundle(store, projection, bundle)?;
                let mut named: Vec<EntryHash> = items.clone();
                named.sort();
                named.dedup();
                if named.len() > MAX_BUNDLE_REFS {
                    return Err(RoomRefusal::TooManyItems);
                }
                if !named
                    .iter()
                    .all(|item| found.refs.iter().any(|line| line.item == *item))
                {
                    return Err(RoomRefusal::ItemUnknown);
                }
                Ok((
                    Kind::SendBack,
                    SendBackBody {
                        bundle: *bundle,
                        items: named,
                        reason: reason.clone(),
                    }
                    .to_value(),
                ))
            }
            RoomAction::DecideConflict { a, b, outcome } => {
                let (low, high) = if a < b { (*a, *b) } else { (*b, *a) };
                let conflict = projection
                    .conflicts()
                    .iter()
                    .find(|conflict| conflict.a == low && conflict.b == high)
                    .ok_or(RoomRefusal::UnknownEntry)?;
                match (&conflict.state, outcome) {
                    (ConflictState::Resolved { decision, .. }, _) => {
                        return Err(self.stale(store, projection, decision));
                    }
                    (ConflictState::Withdrawn { .. }, _)
                    | (ConflictState::Undecided, ConflictChoice::Accept { .. }) => {
                        return Err(RoomRefusal::EntryRefused);
                    }
                    (
                        ConflictState::Candidate { resolution },
                        ConflictChoice::Accept { resolution: chosen },
                    ) if resolution != chosen => return Err(RoomRefusal::EntryRefused),
                    _ => {}
                }
                let outcome = match outcome {
                    ConflictChoice::Accept { resolution } => Outcome::Accept {
                        resolution: *resolution,
                    },
                    ConflictChoice::KeepBoth => Outcome::KeepBoth,
                };
                Ok((
                    Kind::Decision,
                    DecisionBody {
                        target: Target::Conflict { a: low, b: high },
                        outcome,
                    }
                    .to_value(),
                ))
            }
            RoomAction::DecideDisagreement { item, outcome } => {
                let disagreement = projection
                    .disagreements()
                    .iter()
                    .find(|found| found.item == *item)
                    .ok_or(RoomRefusal::UnknownEntry)?;
                if let Some(decided) = projection.decisions().iter().find(|decision| {
                    decision.target == Target::Disagreement { item: *item }
                        && decision.superseded_by.is_none()
                }) {
                    return Err(self.stale(store, projection, &decided.entry));
                }
                let outcome = match outcome {
                    DisagreementChoice::Pick { position } => {
                        if !disagreement.positions.contains(position) {
                            return Err(RoomRefusal::EntryRefused);
                        }
                        Outcome::Pick {
                            position: *position,
                        }
                    }
                    DisagreementChoice::OwnWords { text } => {
                        Outcome::OwnWords { text: text.clone() }
                    }
                };
                Ok((
                    Kind::Decision,
                    DecisionBody {
                        target: Target::Disagreement { item: *item },
                        outcome,
                    }
                    .to_value(),
                ))
            }
            _ => Err(RoomRefusal::Internal),
        }
    }

    /// The bundle `entry` when it is still the one that can be acted on. A replaced revision
    /// answers [`RoomRefusal::BundleReplaced`], and a revision already accepted or sent back
    /// answers [`RoomRefusal::DecisionStale`]; both tell this host's operator the whole sentence.
    fn current_bundle<'a>(
        &self,
        store: &RoomStore,
        projection: &'a Projection,
        entry: &EntryHash,
    ) -> Result<&'a Bundle, RoomRefusal> {
        let held = |wanted: &EntryHash| projection.bundles().iter().find(|b| b.entry == *wanted);
        let found = held(entry).ok_or(RoomRefusal::UnknownEntry)?;
        match &found.state {
            BundleState::Current => Ok(found),
            BundleState::Replaced { by } => {
                // The latest revision, which may be several later.
                let mut latest = held(by).map_or(found.revision.saturating_add(1), |b| b.revision);
                let mut next = held(by);
                for _ in 0..MAX_CHAIN {
                    let Some(bundle) = next else { break };
                    latest = bundle.revision;
                    next = match &bundle.state {
                        BundleState::Replaced { by } => held(by),
                        _ => None,
                    };
                }
                self.tell_operator(format!("Replaced by r{latest}. Nothing was changed."));
                Err(RoomRefusal::BundleReplaced {
                    latest_revision: latest,
                })
            }
            BundleState::Accepted { by } | BundleState::SentBack { by, .. } => {
                Err(self.stale(store, projection, by))
            }
        }
    }

    /// Someone decided first: say who to this host's operator, and refuse.
    fn stale(&self, store: &RoomStore, projection: &Projection, by: &EntryHash) -> RoomRefusal {
        self.tell_operator(format!(
            "That decision was already made by {}. Nothing was changed.",
            decider_label(store.set(), projection, by)
        ));
        RoomRefusal::DecisionStale
    }
}
