//! What a valid, effective send-back means to one member's agent (Story 28.4, unit D5).
//!
//! A send-back returns some items of one bundle revision to their holders. It concerns a host's
//! agent when the fold says the send-back stands (an accept or another decision that won the
//! tie leaves the bundle in another state) and the agent holds at least one of the items it
//! names. It carries the reason into the agent's block, escaped and delimited like any text
//! another member wrote; a decision of any other kind concerns nobody.

use super::fold::{BundleState, ItemState, Projection};
use super::object::EntryHash;
use crate::domain::models::PeerId;

/// A send-back as one holder reads it: which revision, which of its own items.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentBackNote {
    pub bundle: EntryHash,
    pub revision: u32,
    /// The items of the send-back the reader holds, in the send-back's own order.
    pub items: Vec<EntryHash>,
}

impl Projection {
    /// The note of the send-back entry `entry` for `me`, when it is the send-back that stands
    /// for its bundle and `me` holds one of the items it names.
    #[must_use]
    pub fn sent_back_to(&self, me: &PeerId, entry: &EntryHash) -> Option<SentBackNote> {
        let bundle = self.bundles().iter().find(
            |bundle| matches!(&bundle.state, BundleState::SentBack { by, .. } if by == entry),
        )?;
        let BundleState::SentBack { items, .. } = &bundle.state else {
            return None;
        };
        let mine: Vec<EntryHash> = items
            .iter()
            .filter(|item| {
                self.item(item).is_some_and(
                    |held| matches!(&held.state, ItemState::Taken { holder, .. } if holder == me),
                )
            })
            .copied()
            .collect();
        (!mine.is_empty()).then_some(SentBackNote {
            bundle: bundle.entry,
            revision: bundle.revision,
            items: mine,
        })
    }
}
