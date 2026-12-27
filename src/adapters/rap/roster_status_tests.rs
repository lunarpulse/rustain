//! The wire's rules: a closed set, strict decoding, bounded values, no authority and no content
//! on it, and a lane that moves the feed position only when a frame was accepted.

use std::collections::VecDeque;

use super::*;
use crate::domain::models::{FrameVerdict, PathObservation};
use crate::domain::ports::{PeerAddress, PeerTransportError};

fn peer(seed: u8) -> PeerId {
    PeerId::from_public_key(&[seed; 32]).unwrap()
}

fn session() -> StatusSession {
    StatusSession::parse("srv-1").unwrap()
}

fn working() -> StatusSummary {
    StatusSummary {
        state: StatusState::Working,
        reason: None,
        spend: None,
        allowance: None,
    }
}

fn every_op() -> Vec<StatusOp> {
    vec![
        StatusOp::Subscribe(StatusScope {
            session: session(),
            epoch: 7,
            cost: true,
        }),
        StatusOp::Report(StatusUpdate {
            session: session(),
            epoch: 7,
            incarnation: 3,
            seq: 12,
            summary: StatusSummary {
                state: StatusState::Blocked,
                reason: Some(StatusReason::Permission),
                spend: Some(420_000),
                allowance: Some(2_000_000),
            },
        }),
        StatusOp::End(StatusEnd {
            session: session(),
            epoch: 7,
        }),
    ]
}

fn frame_text(op: &str) -> String {
    format!(r#"{{"op":{op},"to":"{}","v":1}}"#, peer(1).as_str())
}

#[test]
fn every_operation_survives_the_wire() {
    for op in every_op() {
        let frame = StatusFrame { to: peer(1), op };
        let text = encode_status(&frame).unwrap();
        assert!(text.len() <= MAX_STATUS_BODY_BYTES);
        assert_eq!(decode_status(&text).unwrap(), frame);
    }
}

/// Absent is not zero: `$0.00` is a value on the wire, no price is no field.
#[test]
fn a_zero_price_travels_and_an_absent_one_leaves_no_field() {
    let report = |summary| {
        encode_status(&StatusFrame {
            to: peer(1),
            op: StatusOp::Report(StatusUpdate {
                session: session(),
                epoch: 1,
                incarnation: 1,
                seq: 1,
                summary,
            }),
        })
        .unwrap()
    };
    let zero = report(StatusSummary {
        spend: Some(0),
        ..working()
    });
    assert!(zero.contains("\"spend\":0"), "{zero}");
    let none = report(working());
    assert!(
        !none.contains("spend") && !none.contains("allowance"),
        "{none}"
    );
    assert!(!none.contains("reason"), "{none}");
    let StatusOp::Report(back) = decode_status(&zero).unwrap().op else {
        panic!("a report");
    };
    assert_eq!(back.summary.spend, Some(0));
}

#[test]
fn the_wire_has_a_field_for_state_and_price_and_for_nothing_else() {
    let report = r#"{"report":{"session":"srv-1","epoch":1,"incarnation":1,"seq":1,"summary":{"state":"working"#;
    for extra in ["prompt", "title", "path", "decisionId", "args"] {
        let text = frame_text(&format!(r#"{report}","{extra}":"x"}}}}}}"#));
        assert_eq!(decode_status(&text), Err(StatusError::Malformed), "{extra}");
    }
    let outer = frame_text(&format!(r#"{report}"}}}}}}"#)).replace("\"v\":1", "\"v\":1,\"x\":1");
    assert_eq!(decode_status(&outer), Err(StatusError::Malformed));
}

#[test]
fn a_frame_this_build_cannot_read_is_refused_with_a_word_that_echoes_nothing() {
    let report = r#"{"report":{"session":"srv-1","epoch":1,"incarnation":1,"seq":1,"summary":{"state":"working"}}}"#;
    assert!(decode_status(&frame_text(report)).is_ok(), "control");

    let wrong_version = frame_text(report).replace("\"v\":1", "\"v\":2");
    assert_eq!(
        decode_status(&wrong_version),
        Err(StatusError::UnsupportedVersion)
    );
    // The version is judged before the rest is read.
    assert_eq!(
        decode_status(r#"{"v":2,"op":"anything"}"#),
        Err(StatusError::UnsupportedVersion)
    );
    assert_eq!(
        decode_status(&frame_text(r#"{"revoke":{"session":"srv-1","epoch":1}}"#)),
        Err(StatusError::Malformed)
    );
    assert_eq!(decode_status("not json"), Err(StatusError::Malformed));
    let repeated = frame_text(report).replacen("\"v\":1", "\"v\":1,\"v\":1", 1);
    assert_eq!(decode_status(&repeated), Err(StatusError::Malformed));
    let twice = frame_text(r#"{"end":{"session":"a","epoch":1,"epoch":2}}"#);
    assert_eq!(decode_status(&twice), Err(StatusError::Malformed));
    assert_eq!(
        decode_status(&"x".repeat(MAX_STATUS_BODY_BYTES + 1)),
        Err(StatusError::TooLarge)
    );
}

#[test]
fn values_out_of_bounds_are_refused_on_both_ends_of_the_wire() {
    let summary = |state, reason, spend| StatusSummary {
        state,
        reason,
        spend,
        allowance: None,
    };
    let bad = [
        // A reason where none can apply, and the wrong family of reason.
        summary(StatusState::Working, Some(StatusReason::Permission), None),
        summary(StatusState::Finished, Some(StatusReason::Error), None),
        summary(StatusState::Blocked, Some(StatusReason::Error), None),
        summary(StatusState::Failed, Some(StatusReason::Question), None),
        summary(StatusState::Working, None, Some(MAX_MICROS + 1)),
    ];
    for summary in bad {
        assert_eq!(
            summary.check(),
            Err(StatusError::OutOfBounds),
            "{summary:?}"
        );
        let frame = StatusFrame {
            to: peer(1),
            op: StatusOp::Report(StatusUpdate {
                session: session(),
                epoch: 1,
                incarnation: 1,
                seq: 1,
                summary,
            }),
        };
        assert_eq!(encode_status(&frame), Err(StatusError::OutOfBounds));
        // And a hostile sender's own bytes meet the same check.
        let text = serde_json::to_string(&serde_json::json!({
            "op": {"report": {"session": "srv-1", "epoch": 1, "incarnation": 1, "seq": 1,
                              "summary": summary}},
            "to": peer(1).as_str(), "v": 1
        }))
        .unwrap();
        assert_eq!(decode_status(&text), Err(StatusError::OutOfBounds));
    }
    for ok in [
        summary(
            StatusState::Blocked,
            Some(StatusReason::Peer),
            Some(MAX_MICROS),
        ),
        summary(StatusState::Failed, Some(StatusReason::Error), Some(0)),
        summary(StatusState::Finished, None, None),
    ] {
        assert_eq!(ok.check(), Ok(()), "{ok:?}");
    }
}

#[test]
fn a_session_name_is_short_and_plain() {
    assert!(StatusSession::parse("srv-1.main:2_a").is_ok());
    let too_long = "s".repeat(MAX_SESSION_BYTES + 1);
    for bad in [
        "",
        "has space",
        "a/b",
        "line\nbreak",
        "é",
        too_long.as_str(),
    ] {
        assert_eq!(
            StatusSession::parse(bad),
            Err(StatusError::OutOfBounds),
            "{bad:?}"
        );
    }
    assert!(StatusSession::parse(&"s".repeat(MAX_SESSION_BYTES)).is_ok());
    let text = frame_text(r#"{"end":{"session":"a b","epoch":1}}"#);
    assert_eq!(decode_status(&text), Err(StatusError::Malformed));
}

#[test]
fn every_reply_fits_the_answer_and_reads_back() {
    let widest = StatusSnapshot {
        incarnation: u64::MAX,
        seq: u64::MAX,
        summary: StatusSummary {
            state: StatusState::Blocked,
            reason: Some(StatusReason::Permission),
            spend: Some(MAX_MICROS),
            allowance: Some(MAX_MICROS),
        },
    };
    let mut replies = vec![StatusReply::Accepted, StatusReply::Snapshot(widest)];
    replies.extend(StatusRefusal::ALL.map(StatusReply::Refused));
    for reply in replies {
        let token = reply.token();
        assert!(token.len() <= MAX_FRAME_ANSWER_BYTES, "{token}");
        assert_eq!(StatusReply::parse(&token), Some(reply));
    }
    for junk in [
        "",
        "OK",
        "refused:",
        "refused:nope",
        "snapshot:{}",
        r#"snapshot:{"incarnation":1,"seq":1,"summary":{"state":"working","extra":1}}"#,
        r#"snapshot:{"incarnation":1,"seq":1,"summary":{"state":"working","reason":"permission"}}"#,
    ] {
        assert_eq!(StatusReply::parse(junk), None, "{junk:?}");
    }
}

#[test]
fn a_sealed_frame_reads_back_only_for_its_own_destination_and_kind() {
    let signer = AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[5; 32]));
    let frame = StatusFrame {
        to: peer(1),
        op: every_op().remove(1),
    };
    let envelope =
        seal_status_with_nonce(&signer, &frame, &FeedPosition::start(), 1_000, [1; 12]).unwrap();
    assert_eq!(envelope.header.kind, MessageKind::Status);
    let local = signer.identity().peer_id.as_str();
    assert_eq!(
        envelope.header.sender.as_str(),
        format!("{local}/{STATUS_SENDER_SUFFIX}"),
        "rooted at the sender's own peer id, naming no one else"
    );
    assert_eq!(read_status(&envelope, &peer(1)), Ok(frame));
    assert_eq!(
        read_status(&envelope, &peer(2)),
        Err(StatusRefusal::Malformed)
    );

    let mut wrong_kind = envelope.clone();
    wrong_kind.header.kind = MessageKind::Share;
    assert_eq!(
        read_status(&wrong_kind, &peer(1)),
        Err(StatusRefusal::Malformed)
    );
    let mut not_text = envelope;
    not_text.body = serde_json::json!({"op": 1});
    assert_eq!(
        read_status(&not_text, &peer(1)),
        Err(StatusRefusal::Malformed)
    );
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

fn lane_of(
    answers: Vec<Result<FrameVerdict, PeerTransportError>>,
) -> (StatusLane, Arc<Script>, Arc<FeedLanes>) {
    let script = Arc::new(Script {
        answers: parking_lot::Mutex::new(answers.into()),
        seen: parking_lot::Mutex::new(Vec::new()),
    });
    let lanes = Arc::new(FeedLanes::default());
    let signer = AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[1; 32]));
    (
        StatusLane::new(signer, script.clone(), Arc::new(|| 1_000), lanes.clone()),
        script,
        lanes,
    )
}

fn end() -> StatusOp {
    StatusOp::End(StatusEnd {
        session: session(),
        epoch: 1,
    })
}

#[tokio::test]
async fn an_accepted_frame_moves_the_shared_position_and_a_lost_one_does_not() {
    let (lane, script, lanes) = lane_of(vec![
        answer("ok"),
        Err(PeerTransportError::Closed),
        answer("refused:stale"),
    ]);
    let to = peer(2);

    assert_eq!(lane.deliver(&to, end()).await, Ok(StatusReply::Accepted));
    let after_one = lanes.lane(&to).lock().await.next_sequence;
    assert_eq!(after_one, 2, "the position moved with the accepted frame");

    assert_eq!(
        lane.deliver(&to, end()).await,
        Err(StatusLaneFailure::NotSent)
    );
    assert_eq!(
        lanes.lane(&to).lock().await.next_sequence,
        after_one,
        "a frame that was not written spends no position"
    );

    // A refusal word is an answer; the frame was taken.
    assert_eq!(
        lane.deliver(&to, end()).await,
        Ok(StatusReply::Refused(StatusRefusal::Stale))
    );
    assert_eq!(*script.seen.lock(), vec![1, 2, 2]);
}

#[tokio::test]
async fn an_accepted_frame_with_no_readable_answer_is_unanswered_not_failed() {
    let (lane, _, _) = lane_of(vec![answer("garbage")]);
    assert_eq!(
        lane.deliver(&peer(2), end()).await,
        Err(StatusLaneFailure::Unanswered)
    );
}

#[tokio::test]
async fn a_receivers_correction_is_believed_once_only() {
    let corrected = FrameVerdict::refused(
        crate::domain::models::FrameRefusal::FeedPositionMismatch,
        PathObservation::Direct,
    )
    .with_expected(FeedPosition {
        next_sequence: 5,
        prev_hash: Vec::new(),
    });
    let (lane, script, _) = lane_of(vec![Ok(corrected.clone()), answer("ok")]);
    assert_eq!(
        lane.deliver(&peer(2), end()).await,
        Ok(StatusReply::Accepted)
    );
    assert_eq!(*script.seen.lock(), vec![1, 5]);

    let (lane, script, _) = lane_of(vec![Ok(corrected.clone()), Ok(corrected)]);
    assert_eq!(
        lane.deliver(&peer(2), end()).await,
        Err(StatusLaneFailure::Unanswered)
    );
    assert_eq!(script.seen.lock().len(), 2);
}
