//! The bundles, conflicts and disagreements of a room as a surface reads them (Story 28.4).
//!
//! Projected from the fold like the rest of [`super::view::RoomView`], over the entries this
//! host holds, never kept as state. A conflict is read from signed markers only (the repository
//! and the paths each marker names), so it shows the moment the second marker arrives, before
//! any body. Every label is built here from the same tables the work block uses, so two hosts
//! that hold the same entries show the same labels.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::decide::Rank;
use super::fold::{BundleState, ConflictState, Decision, EntryStatus, Projection, VerifiedSet};
use super::labels::{contribution_labels, item_labels};
use super::object::{Actor, EntryHash};
use super::object_decide::{BundleAcceptBody, DecisionBody, Outcome, SendBackBody, Target};
use super::profile::Kind;
use super::view::{PostKind, PostView};
use crate::domain::models::PeerId;

/// A decision that was made, and by whom.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecidedView {
    pub entry: EntryHash,
    pub decider: PeerId,
    /// The decider held the creator's authority (else a co-operator's) when it decided.
    pub creator: bool,
    pub outcome: Outcome,
    /// A decision that stands instead of this one, when two were made concurrently.
    pub superseded_by: Option<EntryHash>,
}

impl From<&Decision> for DecidedView {
    fn from(decision: &Decision) -> Self {
        Self {
            entry: decision.entry,
            decider: decision.decider.clone(),
            creator: decision.rank == Rank::Creator,
            outcome: decision.outcome.clone(),
            superseded_by: decision.superseded_by,
        }
    }
}

/// Where a conflict stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConflictStateView {
    Undecided,
    /// A contribution names both in `resolves`; it decides nothing.
    Candidate {
        resolution: EntryHash,
        label: String,
    },
    Resolved {
        decision: EntryHash,
    },
    /// A member of the pair stopped being live: the conflict is gone, not resolved.
    Withdrawn,
}

/// Two contributions of different items that change the same file of the same repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictView {
    /// The lower hash.
    pub a: EntryHash,
    pub b: EntryHash,
    pub a_label: String,
    pub b_label: String,
    /// The paths both markers name.
    pub shared: Vec<String>,
    pub state: ConflictStateView,
    /// Every decision about the pair, the one that stands first.
    pub decisions: Vec<DecidedView>,
}

/// One contribution a bundle points to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleRefView {
    pub item: EntryHash,
    pub item_label: String,
    pub contribution: EntryHash,
    pub contribution_label: String,
    /// The contribution is still the live one of its item.
    pub live: bool,
}

/// Where a bundle revision stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BundleStateView {
    Current,
    Replaced {
        by: EntryHash,
        revision: u32,
    },
    Accepted {
        by: EntryHash,
    },
    SentBack {
        by: EntryHash,
        items: Vec<EntryHash>,
    },
}

/// One revision of a bundle: a list of references, never a body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleView {
    pub entry: EntryHash,
    pub revision: u32,
    pub author: PeerId,
    pub refs: Vec<BundleRefView>,
    pub state: BundleStateView,
    /// Items of the room no line covers: a warning, never a block.
    pub not_in: Vec<EntryHash>,
    /// Conflicts that touch a line of this bundle and are not decided: a warning, never a block.
    pub undecided: Vec<(EntryHash, EntryHash)>,
}

/// A position a member posted on an item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PositionView {
    pub entry: EntryHash,
    pub label: String,
    pub author: PeerId,
}

/// Two members' positions on one item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisagreementView {
    pub item: EntryHash,
    pub item_label: String,
    /// In the order they arrived. There is no tally.
    pub positions: Vec<PositionView>,
    /// The decision about it, the one that stands first.
    pub decisions: Vec<DecidedView>,
}

/// What [`decide_views`] reads from one projection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct DecideViews {
    pub conflicts: Vec<ConflictView>,
    pub bundles: Vec<BundleView>,
    pub disagreements: Vec<DisagreementView>,
    /// The contributions in a conflict that is not decided.
    pub conflicting: BTreeSet<EntryHash>,
}

/// The decisions about `target`, the standing one first, then the others by hash.
fn decisions_about(projection: &Projection, target: &Target) -> Vec<DecidedView> {
    let mut found: Vec<DecidedView> = projection
        .decisions()
        .iter()
        .filter(|decision| decision.target == *target)
        .map(DecidedView::from)
        .collect();
    found.sort_by_key(|decision| (decision.superseded_by.is_some(), decision.entry));
    found
}

/// The conflicts, bundles and disagreements of `projection`, labelled.
pub(super) fn decide_views(projection: &Projection) -> DecideViews {
    let contribution_names = contribution_labels(
        &projection
            .contributions()
            .iter()
            .map(|contribution| contribution.entry)
            .collect(),
    );
    let item_names = item_labels(&projection.items().iter().map(|item| item.entry).collect());
    let contribution_label =
        |entry: &EntryHash| contribution_names.get(entry).cloned().unwrap_or_default();
    let item_label = |entry: &EntryHash| item_names.get(entry).cloned().unwrap_or_default();
    let contribution_of = |entry: &EntryHash| {
        projection
            .contributions()
            .iter()
            .find(|contribution| contribution.entry == *entry)
    };

    let mut conflicting = BTreeSet::new();
    let mut open_pairs: Vec<(EntryHash, EntryHash)> = Vec::new();
    let conflicts: Vec<ConflictView> = projection
        .conflicts()
        .iter()
        .map(|conflict| {
            let shared = match (contribution_of(&conflict.a), contribution_of(&conflict.b)) {
                (Some(a), Some(b)) => {
                    let paths: BTreeSet<&String> = a
                        .touches
                        .iter()
                        .filter(|path| b.touches.contains(path))
                        .collect();
                    paths.into_iter().cloned().collect()
                }
                _ => Vec::new(),
            };
            let state = match &conflict.state {
                ConflictState::Undecided => ConflictStateView::Undecided,
                ConflictState::Candidate { resolution } => ConflictStateView::Candidate {
                    resolution: *resolution,
                    label: contribution_label(resolution),
                },
                ConflictState::Resolved { decision, .. } => ConflictStateView::Resolved {
                    decision: *decision,
                },
                ConflictState::Withdrawn { .. } => ConflictStateView::Withdrawn,
            };
            if matches!(
                state,
                ConflictStateView::Undecided | ConflictStateView::Candidate { .. }
            ) {
                conflicting.insert(conflict.a);
                conflicting.insert(conflict.b);
                open_pairs.push((conflict.a, conflict.b));
            }
            ConflictView {
                a: conflict.a,
                b: conflict.b,
                a_label: contribution_label(&conflict.a),
                b_label: contribution_label(&conflict.b),
                shared,
                state,
                decisions: decisions_about(
                    projection,
                    &Target::Conflict {
                        a: conflict.a,
                        b: conflict.b,
                    },
                ),
            }
        })
        .collect();

    let bundles: Vec<BundleView> = projection
        .bundles()
        .iter()
        .map(|bundle| {
            let refs: Vec<BundleRefView> = bundle
                .refs
                .iter()
                .map(|line| BundleRefView {
                    item: line.item,
                    item_label: item_label(&line.item),
                    contribution: line.contribution,
                    contribution_label: contribution_label(&line.contribution),
                    live: contribution_of(&line.contribution)
                        .is_some_and(|contribution| contribution.live),
                })
                .collect();
            let not_in = projection
                .items()
                .iter()
                .map(|item| item.entry)
                .filter(|item| !bundle.refs.iter().any(|line| line.item == *item))
                .collect();
            let undecided = open_pairs
                .iter()
                .filter(|(a, b)| {
                    bundle
                        .refs
                        .iter()
                        .any(|line| line.contribution == *a || line.contribution == *b)
                })
                .copied()
                .collect();
            let state = match &bundle.state {
                BundleState::Current => BundleStateView::Current,
                BundleState::Replaced { by } => BundleStateView::Replaced {
                    by: *by,
                    revision: projection
                        .bundles()
                        .iter()
                        .find(|later| later.entry == *by)
                        .map_or(bundle.revision.saturating_add(1), |later| later.revision),
                },
                BundleState::Accepted { by } => BundleStateView::Accepted { by: *by },
                BundleState::SentBack { by, items } => BundleStateView::SentBack {
                    by: *by,
                    items: items.clone(),
                },
            };
            BundleView {
                entry: bundle.entry,
                revision: bundle.revision,
                author: bundle.author.clone(),
                refs,
                state,
                not_in,
                undecided,
            }
        })
        .collect();

    let disagreements = projection
        .disagreements()
        .iter()
        .map(|found| DisagreementView {
            item: found.item,
            item_label: item_label(&found.item),
            positions: found
                .positions
                .iter()
                .filter_map(|entry| {
                    Some(PositionView {
                        entry: *entry,
                        label: contribution_label(entry),
                        author: contribution_of(entry)?.author.clone(),
                    })
                })
                .collect(),
            decisions: decisions_about(projection, &Target::Disagreement { item: found.item }),
        })
        .collect();

    DecideViews {
        conflicts,
        bundles,
        disagreements,
        conflicting,
    }
}

/// `Kira (creator)` or `Mina (co-operator)`: the operator label the decider of `by` declared and
/// the authority it decided under.
pub(super) fn decider_label(set: &VerifiedSet, projection: &Projection, by: &EntryHash) -> String {
    let Some(author) = set.get(by).map(|entry| entry.entry().author.clone()) else {
        return "another decider".to_owned();
    };
    let label = projection
        .members()
        .iter()
        .find(|member| member.peer == author)
        .map_or("a decider", |member| {
            member.descriptor.operator_label.as_str()
        });
    // The authority it decided under, not the one it holds now (a succession changes that).
    let role = match projection.decided_as(by) {
        Some(Rank::Creator) => "creator",
        Some(Rank::CoOperator) => "co-operator",
        None if author == *projection.creator() => "creator",
        None => "co-operator",
    };
    format!("{label} ({role})")
}

/// The record's lines for what operators decided: an accept, a send-back, a decision. The words
/// are the host's own; only a send-back's reason and a disagreement's own words are the
/// operator's, and they ride the post's text like any message, shown behind the record's gutter.
/// A decision that lost to another says `Superseded by Kira (creator).`
pub(super) fn decision_posts(set: &VerifiedSet, projection: &Projection) -> Vec<PostView> {
    let contribution_names = contribution_labels(
        &projection
            .contributions()
            .iter()
            .map(|contribution| contribution.entry)
            .collect(),
    );
    let item_names = item_labels(&projection.items().iter().map(|item| item.entry).collect());
    let contribution_label =
        |entry: &EntryHash| contribution_names.get(entry).cloned().unwrap_or_default();
    let item_label = |entry: &EntryHash| item_names.get(entry).cloned().unwrap_or_default();
    let revision_of = |bundle: &EntryHash| {
        projection
            .bundles()
            .iter()
            .find(|found| found.entry == *bundle)
            .map_or(0, |found| found.revision)
    };
    let mut posts = Vec::new();
    for entry in set.iter() {
        let kind = entry.entry().kind;
        if !matches!(kind, Kind::BundleAccept | Kind::SendBack | Kind::Decision)
            || projection.status(&entry.hash()) != Some(EntryStatus::Valid)
        {
            continue;
        }
        let hash = entry.hash();
        let bundle_state = |bundle: &EntryHash| {
            projection
                .bundles()
                .iter()
                .find(|found| found.entry == *bundle)
                .map(|found| found.state.clone())
        };
        let (mut text, item, beaten) =
            match kind {
                Kind::BundleAccept => {
                    let Ok(body) = BundleAcceptBody::from_value(&entry.entry().body) else {
                        continue;
                    };
                    let beaten =
                        match bundle_state(&body.bundle) {
                            Some(
                                BundleState::Accepted { by } | BundleState::SentBack { by, .. },
                            ) if by != hash => Some(by),
                            _ => None,
                        };
                    (
                        format!("Accepted bundle r{}.", revision_of(&body.bundle)),
                        None,
                        beaten,
                    )
                }
                Kind::SendBack => {
                    let Ok(body) = SendBackBody::from_value(&entry.entry().body) else {
                        continue;
                    };
                    let beaten =
                        match bundle_state(&body.bundle) {
                            Some(
                                BundleState::Accepted { by } | BundleState::SentBack { by, .. },
                            ) if by != hash => Some(by),
                            _ => None,
                        };
                    let items: Vec<String> = body.items.iter().map(&item_label).collect();
                    (
                        format!(
                            "Sent back items {} of bundle r{}.\nReason: {}",
                            items.join(", "),
                            revision_of(&body.bundle),
                            super::sent_back::shown_reason(&body.reason)
                        ),
                        None,
                        beaten,
                    )
                }
                _ => {
                    let Ok(body) = DecisionBody::from_value(&entry.entry().body) else {
                        continue;
                    };
                    let beaten = projection
                        .decisions()
                        .iter()
                        .find(|decision| decision.entry == hash)
                        .and_then(|decision| decision.superseded_by);
                    let (words, item) = match (&body.target, &body.outcome) {
                        (Target::Conflict { a, b }, Outcome::Accept { resolution }) => (
                            format!(
                                "Decided {} and {}: accepted {} as the resolution.",
                                contribution_label(a),
                                contribution_label(b),
                                contribution_label(resolution)
                            ),
                            None,
                        ),
                        (Target::Conflict { a, b }, _) => (
                            format!(
                                "Decided {} and {}: kept both.",
                                contribution_label(a),
                                contribution_label(b)
                            ),
                            None,
                        ),
                        (Target::Disagreement { item }, Outcome::Pick { position }) => (
                            format!(
                                "Decided {}: chose position {}.",
                                item_label(item),
                                contribution_label(position)
                            ),
                            Some(*item),
                        ),
                        (Target::Disagreement { item }, Outcome::OwnWords { text }) => (
                            format!("Decided {} in own words: {text}", item_label(item)),
                            Some(*item),
                        ),
                        _ => continue,
                    };
                    (words, item, beaten)
                }
            };
        if let Some(by) = beaten {
            text.push_str(&format!(
                "\nSuperseded by {}.",
                decider_label(set, projection, &by)
            ));
        }
        let author = projection
            .members()
            .iter()
            .find(|member| member.peer == entry.entry().author);
        posts.push(PostView {
            entry: hash,
            author: entry.entry().author.clone(),
            agent_name: author.map(|member| member.descriptor.agent_name.clone()),
            operator_label: author.map(|member| member.descriptor.operator_label.clone()),
            actor: Actor::Operator,
            at_ms: entry.entry().at_ms,
            text,
            outcomes: Vec::new(),
            names: Vec::new(),
            reply_to: None,
            kind: PostKind::Decision,
            item,
        });
    }
    posts
}
