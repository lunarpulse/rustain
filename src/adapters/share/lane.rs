//! The sender of share frames (Story 26.4): signs each frame into the sender's own share feed
//! to one paired peer and learns what became of it.
//!
//! One lane per peer keeps the feed position, as the conversation link does for its own feed:
//! the position moves only when the receiver accepted the frame, and a receiver that names a
//! different position is believed once, within the bound `guided_retry` allows. The lane
//! never retries a frame past that one correction, and never decides anything about the
//! answer: it hands back the receiver's token, or says that none came.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;

use super::door::seal_share;
use super::feed::ShareSend;
use super::wire::{ShareFrame, ShareOp, ShareReply};
use crate::adapters::rap::{AgentSigner, entry_hash};
use crate::domain::models::{FeedPosition, PeerId};
use crate::domain::ports::PeerTransport;

/// Why a frame has no answer to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaneFailure {
    /// The frame was not written: it could not be signed, or the connection failed.
    NotSent,
    /// It was written and nothing readable came back (refused by the transport, cut, or an
    /// answer this build cannot read). It may have been taken.
    Unanswered,
}

pub struct ShareLane {
    signer: AgentSigner,
    transport: Arc<dyn PeerTransport>,
    wall_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    lanes: parking_lot::Mutex<HashMap<PeerId, Arc<tokio::sync::Mutex<FeedPosition>>>>,
}

impl ShareLane {
    #[must_use]
    pub fn new(
        signer: AgentSigner,
        transport: Arc<dyn PeerTransport>,
        wall_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            signer,
            transport,
            wall_ms,
            lanes: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    fn lane(&self, peer: &PeerId) -> Arc<tokio::sync::Mutex<FeedPosition>> {
        Arc::clone(
            self.lanes
                .lock()
                .entry(peer.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(FeedPosition::start()))),
        )
    }

    /// Sign and send `op` to `to`, and read the receiver's answer token.
    ///
    /// # Errors
    /// [`LaneFailure`]: nothing was sent, or nothing readable came back.
    pub async fn deliver(&self, to: &PeerId, op: ShareOp) -> Result<ShareReply, LaneFailure> {
        let frame = ShareFrame { to: to.clone(), op };
        let lane = self.lane(to);
        let mut position = lane.lock().await;
        let mut corrected = false;
        loop {
            let envelope = seal_share(&self.signer, &frame, &position, (self.wall_ms)())
                .map_err(|_| LaneFailure::NotSent)?;
            let sequence = envelope.header.sequence;
            let hash = entry_hash(&envelope.header).map_err(|_| LaneFailure::NotSent)?;
            let verdict = self
                .transport
                .send_to(to, envelope)
                .await
                .map_err(|_| LaneFailure::NotSent)?;
            if verdict.outcome().is_accepted() {
                *position = FeedPosition::advanced(sequence, hash);
                return verdict
                    .answer()
                    .and_then(ShareReply::parse)
                    .ok_or(LaneFailure::Unanswered);
            }
            match verdict.guided_retry(&position) {
                Some(next) if !corrected => {
                    *position = next;
                    corrected = true;
                }
                _ => return Err(LaneFailure::Unanswered),
            }
        }
    }
}

#[async_trait]
impl ShareSend for ShareLane {
    async fn send(&self, to: &PeerId, op: ShareOp) -> bool {
        matches!(
            self.deliver(to, op).await,
            Ok(ShareReply::Accepted | ShareReply::Granted(_))
        )
    }
}

#[cfg(test)]
#[path = "lane_tests.rs"]
mod tests;
