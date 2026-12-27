//! The agent's bundle (Story 28.4, ADR-28-4-01, O-1 and O-5): the contributions that make up
//! one feature, posted as a list of references and never as a product.
//!
//! Any current member's agent may post one; it carries no authority, and only the room's
//! creator or a co-operator accepts or sends back. The host judges what the fold judges again:
//! a reference names a live contribution of its item at posting time, one per item, in
//! ascending item order, at most [`MAX_BUNDLE_REFS`]. The revision is the host's, not the
//! model's: a bundle continues the lineage of the author's latest bundle that is still open
//! (current or sent back), and starts a new lineage after one was accepted.

use super::fold::{BundleState, Projection};
use super::local::RoomRefusal;
use super::object::EntryHash;
use super::object_decide::{BundleBody, BundleRef, MAX_BUNDLE_REFS};
use crate::domain::models::PeerId;

/// The body of the bundle `me` posts with `refs`, as the room stands in `projection`.
pub(super) fn bundle_body(
    projection: &Projection,
    me: &PeerId,
    refs: &[BundleRef],
) -> Result<BundleBody, RoomRefusal> {
    if refs.is_empty() {
        return Err(RoomRefusal::NothingSelected);
    }
    if refs.len() > MAX_BUNDLE_REFS {
        return Err(RoomRefusal::TooManyItems);
    }
    let mut lines: Vec<BundleRef> = refs.to_vec();
    lines.sort_by_key(|line| line.item);
    // One contribution stands for one item.
    if lines.windows(2).any(|pair| pair[0].item == pair[1].item) {
        return Err(RoomRefusal::EntryRefused);
    }
    for line in &lines {
        let found = projection
            .contributions()
            .iter()
            .find(|contribution| contribution.entry == line.contribution)
            .ok_or(RoomRefusal::UnknownEntry)?;
        if found.item != line.item || !found.live {
            return Err(RoomRefusal::EntryRefused);
        }
    }
    let (lineage, revision) = next_revision(projection, me);
    Ok(BundleBody {
        lineage,
        revision,
        refs: lines,
    })
}

/// The lineage and revision of a new bundle by `me`: the next revision of its latest open
/// bundle, else revision 1 of a new lineage.
fn next_revision(projection: &Projection, me: &PeerId) -> (Option<EntryHash>, u32) {
    let open = projection.bundles().iter().rev().find(|bundle| {
        bundle.author == *me
            && matches!(
                bundle.state,
                BundleState::Current | BundleState::SentBack { .. }
            )
    });
    match open {
        Some(bundle) => (Some(bundle.lineage), bundle.revision.saturating_add(1)),
        None => (None, 1),
    }
}
