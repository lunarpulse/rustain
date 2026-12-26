//! The feed position this host holds toward each paired peer, one per peer.
//!
//! A peer's receiver admits this host's frames in one chain, whatever their kind: the next
//! frame must carry the next sequence and the hash of the one before. Every sender of frames to
//! a peer (the paired conversation, the guest links) therefore signs against the same position
//! under the same lock, so that one frame is sent and answered before the next is signed.
//! Separate positions would take turns invalidating each other's.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::domain::models::{FeedPosition, PeerId};

#[derive(Default)]
pub struct FeedLanes {
    lanes: parking_lot::Mutex<HashMap<PeerId, Arc<Mutex<FeedPosition>>>>,
}

impl FeedLanes {
    /// The position toward `peer`, behind the lock a sender holds from signing a frame until
    /// the receiver has answered it.
    #[must_use]
    pub fn lane(&self, peer: &PeerId) -> Arc<Mutex<FeedPosition>> {
        Arc::clone(
            self.lanes
                .lock()
                .entry(peer.clone())
                .or_insert_with(|| Arc::new(Mutex::new(FeedPosition::start()))),
        )
    }
}
