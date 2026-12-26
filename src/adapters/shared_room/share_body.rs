//! What the operator may share with the agent from a contribution (`u`, Story 28.3): the verified
//! body of a valid contribution, when it is text, held on this host and small enough for a model
//! to read whole. The marker alone (its summary) is nothing to share; the entry itself does not
//! carry the body.

use super::body::BodyStore;
use super::local::{RoomHost, RoomRefusal};
use super::object::EntryHash;
use super::store::RoomStore;

/// The most of a body that may ride a request as a shared selection.
pub const MAX_SHARED_BODY_BYTES: usize = 32 * 1024;

impl RoomHost {
    /// Whether `entry` is a valid contribution whose body may be shared: `Ok(false)` for an
    /// entry that is no contribution (the caller judges it as it judges any other entry).
    /// Reads only the body's file, never the room: the caller holds the room's lock.
    ///
    /// # Errors
    ///
    /// The contribution is valid but its body is above [`MAX_SHARED_BODY_BYTES`], is not held
    /// verified on this host, or is not text.
    pub(super) fn shareable_body(
        &self,
        store: &RoomStore,
        entry: &EntryHash,
    ) -> Result<bool, RoomRefusal> {
        let projection = store.projected();
        if projection.status(entry) != Some(super::fold::EntryStatus::Valid) {
            return Ok(false);
        }
        let Some(contribution) = projection
            .contributions()
            .iter()
            .find(|contribution| contribution.entry == *entry)
        else {
            return Ok(false);
        };
        if contribution.size > MAX_SHARED_BODY_BYTES as u64 {
            return Err(RoomRefusal::UnknownEntry);
        }
        let (bytes, _) = BodyStore::of(self.data_dir(), store.room())
            .read(&contribution.content_hash, MAX_SHARED_BODY_BYTES)
            .map_err(|_| RoomRefusal::BodyNotHeld)?;
        if std::str::from_utf8(&bytes).is_err() {
            return Err(RoomRefusal::BodyNotText);
        }
        Ok(true)
    }
}
