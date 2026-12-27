//! The agent's bundle (Story 28.4, ADR-28-4-01, O-1 and O-5): the contributions that make up
//! one feature, posted as a list of references and never as a product.
//!
//! Any current member's agent may post one; it carries no authority, and only the room's
//! creator or a co-operator accepts or sends back. The host judges what the fold judges again:
//! a reference names a live contribution of its item at posting time, one per item, in
//! ascending item order, at most [`MAX_BUNDLE_REFS`]. The revision is the host's, not the
//! model's: a bundle continues the lineage of the author's newest bundle, after the latest revision of it,
//! and starts a new lineage when that latest revision was accepted.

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

/// The lineage and revision of a new bundle by `me`: the next revision after the latest of the
/// lineage of its newest bundle, or revision 1 of a new lineage when that latest one was
/// accepted (the feature is done). The latest is judged over the whole lineage, never over the
/// one bundle of `me` that happens to be open: a revision that was sent back keeps that state
/// after a later one replaced it.
fn next_revision(projection: &Projection, me: &PeerId) -> (Option<EntryHash>, u32) {
    let Some(mine) = projection
        .bundles()
        .iter()
        .rev()
        .find(|bundle| bundle.author == *me)
    else {
        return (None, 1);
    };
    let latest = projection
        .bundles()
        .iter()
        .filter(|bundle| bundle.lineage == mine.lineage)
        .min_by_key(|bundle| (std::cmp::Reverse(bundle.revision), bundle.entry))
        .unwrap_or(mine);
    match next_revision_after(
        latest.revision,
        matches!(latest.state, BundleState::Accepted { .. }),
    ) {
        Some(next) => (Some(latest.lineage), next),
        None => (None, 1),
    }
}

/// The revision after `latest`, or `None` for a new lineage: an accepted lineage is done, and one
/// that cannot count higher is not continued.
pub(super) fn next_revision_after(latest: u32, accepted: bool) -> Option<u32> {
    latest.checked_add(1).filter(|_| !accepted)
}
