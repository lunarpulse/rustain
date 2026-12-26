//! The lane's rules: the feed position moves only when a frame was accepted, a receiver's
//! correction is believed once, and what came back is the receiver's token or nothing.

use std::collections::VecDeque;

use serde_json::Value;

use super::*;
use crate::adapters::rap::FeedLanes;
use crate::domain::models::{AgentEnvelope, FrameRefusal, FrameVerdict, PathObservation, PeerId};
use crate::domain::ports::{PeerAddress, PeerTransportError};

fn peer() -> PeerId {
    PeerId::from_public_key(&[2; 32]).unwrap()
}

/// Answers from a script and remembers the positions it was sent at.
struct Script {
    answers: parking_lot::Mutex<VecDeque<Result<FrameVerdict, PeerTransportError>>>,
    seen: parking_lot::Mutex<Vec<u64>>,
}

#[async_trait]
impl PeerTransport for Script {
    fn local_address(&self) -> Result<PeerAddress, PeerTransportError> {
        PeerAddress::from_bytes(vec![1])
    }

    async fn dial(&self, _: &PeerId) -> Result<(), PeerTransportError> {
        Ok(())
    }

    async fn send_to(
        &self,
        _: &PeerId,
        envelope: AgentEnvelope<Value>,
    ) -> Result<FrameVerdict, PeerTransportError> {
        self.seen.lock().push(envelope.header.sequence);
        self.answers
            .lock()
            .pop_front()
            .unwrap_or(Err(PeerTransportError::Closed))
    }

    fn inbound(
        &self,
    ) -> Result<tokio::sync::mpsc::Receiver<crate::domain::ports::InboundFrame>, PeerTransportError>
    {
        Err(PeerTransportError::InboundUnavailable)
    }

    async fn shutdown(&self) -> Result<(), PeerTransportError> {
        Ok(())
    }
}

fn answer(token: &str) -> Result<FrameVerdict, PeerTransportError> {
    Ok(FrameVerdict::accepted(PathObservation::Direct).with_answer(token.to_owned()))
}

fn lane_of(answers: Vec<Result<FrameVerdict, PeerTransportError>>) -> (ShareLane, Arc<Script>) {
    let script = Arc::new(Script {
        answers: parking_lot::Mutex::new(answers.into()),
        seen: parking_lot::Mutex::new(Vec::new()),
    });
    let signer = AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[1; 32]));
    (
        ShareLane::new(
            signer,
            script.clone(),
            Arc::new(|| 1_000),
            Arc::new(FeedLanes::default()),
        ),
        script,
    )
}

fn end() -> ShareOp {
    ShareOp::End(super::super::wire::EndBody {
        link: super::super::LinkId::from_bytes([1; 16]),
        why: super::super::EndReason::LinkRevoked,
    })
}

#[tokio::test]
async fn the_position_moves_with_each_accepted_frame_and_the_answer_is_the_receivers_token() {
    let (lane, script) = lane_of(vec![answer("ok"), answer("refused:fenced"), answer("ok")]);
    assert_eq!(lane.deliver(&peer(), end()).await, Ok(ShareReply::Accepted));
    assert_eq!(
        lane.deliver(&peer(), end()).await,
        Ok(ShareReply::Refused(super::super::ShareRefusal::Fenced)),
        "a refusal word is an answer, and the frame's position was spent"
    );
    assert_eq!(lane.deliver(&peer(), end()).await, Ok(ShareReply::Accepted));
    assert_eq!(*script.seen.lock(), vec![1, 2, 3]);
}

#[tokio::test]
async fn a_frame_that_is_not_accepted_does_not_move_the_position() {
    let (lane, script) = lane_of(vec![
        Err(PeerTransportError::Closed),
        Ok(FrameVerdict::unanswered()),
        answer("ok"),
    ]);
    assert_eq!(
        lane.deliver(&peer(), end()).await,
        Err(LaneFailure::NotSent)
    );
    assert_eq!(
        lane.deliver(&peer(), end()).await,
        Err(LaneFailure::Unanswered)
    );
    assert_eq!(lane.deliver(&peer(), end()).await, Ok(ShareReply::Accepted));
    assert_eq!(*script.seen.lock(), vec![1, 1, 1]);
}

#[tokio::test]
async fn a_receivers_correction_is_believed_once_and_an_unreadable_answer_is_unanswered() {
    let mut corrected =
        FrameVerdict::refused(FrameRefusal::FeedPositionMismatch, PathObservation::Direct);
    corrected = corrected.with_expected(FeedPosition {
        next_sequence: 5,
        prev_hash: Vec::new(),
    });
    let (lane, script) = lane_of(vec![Ok(corrected.clone()), answer("ok")]);
    assert_eq!(lane.deliver(&peer(), end()).await, Ok(ShareReply::Accepted));
    assert_eq!(*script.seen.lock(), vec![1, 5]);

    // A second refusal in a row is reported, not obeyed again.
    let (lane, script) = lane_of(vec![Ok(corrected.clone()), Ok(corrected)]);
    assert_eq!(
        lane.deliver(&peer(), end()).await,
        Err(LaneFailure::Unanswered)
    );
    assert_eq!(script.seen.lock().len(), 2);

    let (lane, _) = lane_of(vec![answer("what is this")]);
    assert_eq!(
        lane.deliver(&peer(), end()).await,
        Err(LaneFailure::Unanswered)
    );
}

fn lane_on(
    feeds: &Arc<FeedLanes>,
    answers: Vec<Result<FrameVerdict, PeerTransportError>>,
) -> (ShareLane, Arc<Script>) {
    let script = Arc::new(Script {
        answers: parking_lot::Mutex::new(answers.into()),
        seen: parking_lot::Mutex::new(Vec::new()),
    });
    let signer = AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[1; 32]));
    (
        ShareLane::new(
            signer,
            script.clone(),
            Arc::new(|| 1_000),
            Arc::clone(feeds),
        ),
        script,
    )
}

/// The receiver admits every kind of frame from this host in one chain: a sender that shares
/// the feed positions (the paired conversation's link does) takes the next sequence after the
/// share lane's frame, and the share lane the one after its own, with no refusal between.
#[tokio::test]
async fn a_sender_of_another_kind_signs_against_the_same_chain() {
    let feeds = Arc::new(FeedLanes::default());
    let (share, share_seen) = lane_on(&feeds, vec![answer("ok"), answer("ok")]);
    let (other, other_seen) = lane_on(&feeds, vec![answer("ok")]);
    assert_eq!(
        share.deliver(&peer(), end()).await,
        Ok(ShareReply::Accepted)
    );
    assert_eq!(
        other.deliver(&peer(), end()).await,
        Ok(ShareReply::Accepted)
    );
    assert_eq!(
        share.deliver(&peer(), end()).await,
        Ok(ShareReply::Accepted)
    );
    assert_eq!(*share_seen.seen.lock(), vec![1, 3]);
    assert_eq!(*other_seen.seen.lock(), vec![2]);
}
