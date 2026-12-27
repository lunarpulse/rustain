//! What the door tells the decision queue about decisions, and what it sends for them
//! (Story 28.4, unit D7b).
//!
//! The room's record says which conflicts, bundles and disagreements wait for a decider; this
//! file turns that into the views the three frames paint ([`decide_paint`]), each with the
//! entries its choices stand for. A client that cannot act, or whose agent may not decide, is
//! given nothing, so a card exists only where a decision could be made. A decision is sent as one
//! frame; the card is hidden while the host has not answered, and comes back with the host's
//! sentence if it refuses, so an outcome that did not happen is never shown as done.

use super::decide_paint::{
    Brief, BundleLine, BundleView, ConflictView, DisagreementView, PositionLine, SendBackItem,
    SummaryNote,
};
use super::say::Expect;
use super::words::inert;
use super::{Room, RoomDoor, Toast};
use crate::adapters::shared_room::{
    BodyState, BundleStateView, ConflictStateView, ContributionView, EntryHash, PostKind,
    RoomAction, RoomRefusal, RoomView,
};
use crate::adapters::tui::room_record::{label_for, product_word};

/// Which decision a card or a sent frame is about.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DecideKey {
    /// The pair of contributions, the lower hash first.
    Conflict(EntryHash, EntryHash),
    /// One bundle revision.
    Bundle(EntryHash),
    /// The item the positions are about.
    Disagreement(EntryHash),
}

/// A conflict that waits for a decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictCard {
    pub a: EntryHash,
    pub b: EntryHash,
    pub view: ConflictView,
    /// The candidate that names both in `resolves`: what Accept would accept.
    pub resolution: Option<EntryHash>,
    /// The contributions the frame shows, in the order its Read key fetches them.
    pub reads: Vec<EntryHash>,
}

/// A bundle revision that waits for a decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleCard {
    pub entry: EntryHash,
    pub view: BundleView,
    /// The items a send-back may name, in the order of `view.items`.
    pub items: Vec<EntryHash>,
    pub reads: Vec<EntryHash>,
}

/// A disagreement that waits for a decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisagreementCard {
    pub item: EntryHash,
    pub view: DisagreementView,
    /// The positions, in the order of `view.positions`.
    pub positions: Vec<EntryHash>,
    pub reads: Vec<EntryHash>,
    /// The mediator's latest summary of the item's discussion, made safe to show.
    pub summary: Option<String>,
}

/// Everything this operator may decide now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DecideSet {
    pub conflicts: Vec<ConflictCard>,
    pub bundles: Vec<BundleCard>,
    pub disagreements: Vec<DisagreementCard>,
    /// Conflicts that wait but have no card: past the cards one operator is shown at once and
    /// past the ones the room lists.
    pub more_conflicts: u32,
}

/// Most conflict cards raised at once; the rest is counted, never raised.
pub const MAX_CONFLICT_CARDS: usize = 10;

const NAME_MAX: usize = 40;

fn found<'a>(view: &'a RoomView, entry: &EntryHash) -> Option<&'a ContributionView> {
    view.contributions.iter().find(|each| each.entry == *entry)
}

fn who(view: &RoomView, peer: &crate::domain::models::PeerId) -> String {
    label_for(view, peer, None, None)
}

impl RoomDoor {
    fn brief(&self, view: &RoomView, entry: &EntryHash, touches: &[String]) -> Option<Brief> {
        let work = found(view, entry)?;
        Some(Brief {
            label: work.label.clone(),
            item_label: work.item_label.clone(),
            author: who(view, &work.author),
            product: product_word(&work.product).to_owned(),
            time: self.cursor.time_of(work.at_ms),
            size: work.size,
            body: if work.body == BodyState::Matches {
                "fetched".to_owned()
            } else {
                "not fetched".to_owned()
            },
            summary: work.summary.clone(),
            touches: touches.to_vec(),
        })
    }

    /// The conflicts, bundles and disagreements that wait for this operator.
    #[must_use]
    pub(crate) fn decide_set(&self) -> DecideSet {
        let Room::In(view) = &self.room else {
            return DecideSet::default();
        };
        if !view.may_decide || !self.can_act() {
            return DecideSet::default();
        }
        let mut set = DecideSet::default();
        for conflict in &view.conflicts {
            let resolution = match &conflict.state {
                ConflictStateView::Undecided => None,
                ConflictStateView::Candidate { resolution, .. } => Some(*resolution),
                ConflictStateView::Resolved { .. } | ConflictStateView::Withdrawn => continue,
            };
            let key = DecideKey::Conflict(conflict.a, conflict.b);
            if self.deciding.contains(&key) {
                continue;
            }
            let (Some(a), Some(b)) = (
                self.brief(view, &conflict.a, &conflict.shared),
                self.brief(view, &conflict.b, &conflict.shared),
            ) else {
                continue;
            };
            let mut reads = vec![conflict.a, conflict.b];
            reads.extend(resolution);
            set.conflicts.push(ConflictCard {
                a: conflict.a,
                b: conflict.b,
                view: ConflictView {
                    a,
                    b,
                    shared: conflict.shared.clone(),
                    resolution: resolution.and_then(|entry| self.brief(view, &entry, &[])),
                    decided: None,
                },
                resolution,
                reads,
            });
        }
        let beyond = set.conflicts.len().saturating_sub(MAX_CONFLICT_CARDS);
        set.conflicts.truncate(MAX_CONFLICT_CARDS);
        set.more_conflicts = u32::try_from(beyond)
            .unwrap_or(u32::MAX)
            .saturating_add(view.conflicts_more);
        for bundle in &view.bundles {
            if bundle.state != BundleStateView::Current
                || self.deciding.contains(&DecideKey::Bundle(bundle.entry))
            {
                continue;
            }
            let label_of_item = |entry: &EntryHash| {
                view.items
                    .iter()
                    .find(|item| item.entry == *entry)
                    .map_or_else(String::new, |item| item.label.clone())
            };
            let mut lines = Vec::new();
            let mut items = Vec::new();
            let mut send_items = Vec::new();
            let mut reads = Vec::new();
            for line in &bundle.refs {
                let Some(brief) = self.brief(view, &line.contribution, &[]) else {
                    continue;
                };
                lines.push(BundleLine {
                    brief,
                    covers: line.item_label.clone(),
                    resolves: Vec::new(),
                    stale: !line.live,
                });
                let held = view.items.iter().find(|item| item.entry == line.item);
                send_items.push(SendBackItem {
                    label: line.item_label.clone(),
                    domain: held.map_or_else(String::new, |item| item.domain.clone()),
                    holder: held
                        .and_then(|item| item.holder.as_ref())
                        .map_or_else(|| "nobody".to_owned(), |peer| who(view, peer)),
                    contribution: line.contribution_label.clone(),
                });
                items.push(line.item);
                reads.push(line.contribution);
            }
            set.bundles.push(BundleCard {
                entry: bundle.entry,
                view: BundleView {
                    revision: bundle.revision,
                    author: who(view, &bundle.author),
                    lines,
                    items: send_items,
                    not_in: bundle.not_in.iter().map(label_of_item).collect(),
                    undecided: bundle
                        .undecided
                        .iter()
                        .map(|(a, b)| {
                            format!(
                                "{} and {}",
                                found(view, a).map_or("", |work| work.label.as_str()),
                                found(view, b).map_or("", |work| work.label.as_str())
                            )
                        })
                        .collect(),
                    replaced_by: None,
                },
                items,
                reads,
            });
        }
        for disagreement in &view.disagreements {
            let standing = disagreement
                .decisions
                .iter()
                .any(|decision| decision.superseded_by.is_none());
            if standing
                || self
                    .deciding
                    .contains(&DecideKey::Disagreement(disagreement.item))
            {
                continue;
            }
            let summary = view.posts.iter().rev().find(|post| {
                post.kind == PostKind::Summary && post.item == Some(disagreement.item)
            });
            let mut positions = Vec::new();
            let mut lines = Vec::new();
            for position in &disagreement.positions {
                if let Some(brief) = self.brief(view, &position.entry, &[]) {
                    positions.push(position.entry);
                    lines.push(PositionLine { brief });
                }
            }
            set.disagreements.push(DisagreementCard {
                item: disagreement.item,
                view: DisagreementView {
                    item_label: disagreement.item_label.clone(),
                    positions: lines,
                    summary: summary.map(|post| SummaryNote {
                        time: self.cursor.time_of(post.at_ms),
                        points_to: who(view, &post.author),
                    }),
                    decided: None,
                },
                reads: positions.clone(),
                positions,
                summary: summary.map(|post| inert(&post.text, 240)),
            });
        }
        set
    }

    /// Send one decision. The card it came from stays hidden until the host answers.
    pub(crate) fn send_decision(&mut self, key: DecideKey, action: RoomAction, done: String) {
        if !self.can_act() || self.deciding.contains(&key) {
            return;
        }
        self.deciding.insert(key.clone());
        self.act(action, Expect::Decide { key, done });
    }

    /// Start fetching the body of the first of `reads` this client does not hold, and say so.
    /// The reader of the room shows it once it is here.
    pub(crate) fn fetch_for_card(&mut self, reads: &[EntryHash]) -> String {
        let Room::In(view) = &self.room else {
            return "This session is in no room.".to_owned();
        };
        let next = reads.iter().find_map(|entry| {
            found(view, entry).filter(|work| {
                matches!(
                    work.body,
                    BodyState::NotFetched | BodyState::Unavailable | BodyState::Mismatch
                )
            })
        });
        let Some(work) = next else {
            return "Every body shown here is fetched or on its way. Open the room to read it."
                .to_owned();
        };
        let (entry, label) = (work.entry, inert(&work.label, NAME_MAX));
        self.start_fetch(entry);
        format!("Fetching {label}. Open the room to read it.")
    }

    /// What the host answered to a decision this door sent.
    pub(super) fn decide_answered(
        &mut self,
        expected: &Expect,
        refused: Option<RoomRefusal>,
    ) -> bool {
        let Expect::Decide { key, done } = expected else {
            return false;
        };
        self.deciding.remove(key);
        match refused {
            None => self.toasts.push(Toast::Decided { text: done.clone() }),
            // The host already told this operator the whole sentence (`Replaced by r2.`).
            Some(RoomRefusal::BundleReplaced { .. } | RoomRefusal::DecisionStale) => {}
            Some(reason) => self.toasts.push(Toast::Told {
                text: reason.words().to_owned(),
            }),
        }
        true
    }
}
