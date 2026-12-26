//! The revision rule of a bundle (Story 28.4): a bundle is replaced by a later revision of its
//! lineage, and only the latest can be accepted or sent back.

use super::object::EntryHash;

/// The latest bundle of one lineage from `(bundle, revision)` pairs: the highest revision, and
/// the lowest hash among bundles posted concurrently at the same revision, so every host names
/// the same one. `None` for an empty lineage.
#[must_use]
pub fn latest_revision(revs: &[(EntryHash, u32)]) -> Option<EntryHash> {
    revs.iter()
        .min_by_key(|(entry, revision)| (std::cmp::Reverse(*revision), *entry))
        .map(|(entry, _)| *entry)
}
