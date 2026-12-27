//! The frames of the approval fallback: what the decoder accepts, what it refuses, and that the
//! private call text shows in no debug output.

use super::object::{EntryHash, Hash32, RoomId};
use super::object_approval::FallbackOutcome;
use super::wire::{
    ApprovalDetail, DetailReply, Fallback, FallbackRefusal, RoomOp, RoomRequest, WireChoice,
    decode_link_text,
};
use crate::adapters::share::PrivateText;
use crate::domain::models::PeerId;

fn peer() -> PeerId {
    PeerId::from_public_key(&[7; 32]).unwrap()
}

fn room() -> RoomId {
    RoomId::from_hash(Hash32::of(b"room"))
}

fn wait() -> EntryHash {
    EntryHash::from_hash(Hash32::of(b"wait"))
}

fn frame(version: u16, op: RoomOp) -> RoomRequest {
    RoomRequest {
        version,
        room: room(),
        to: peer(),
        op,
    }
}

fn round_trip(op: RoomOp) {
    let sent = frame(7, op);
    let text = sent.to_text().expect("encodes");
    assert_eq!(decode_link_text(&text, &peer()).expect("decodes"), sent);
}

#[test]
fn every_fallback_frame_round_trips() {
    let exact = DetailReply::Exact {
        offer: "ab12".into(),
        text: PrivateText::new("Write\n{\n  \"path\": \"/w/a\"\n}"),
    };
    for reply in [
        exact,
        DetailReply::Unavailable,
        DetailReply::Refused(FallbackRefusal::TooSoon),
    ] {
        round_trip(RoomOp::ApprovalDetail(ApprovalDetail::Reply {
            wait: wait(),
            reply,
        }));
    }
    round_trip(RoomOp::ApprovalDetail(ApprovalDetail::Ask { wait: wait() }));
    for choice in [
        WireChoice::AllowOnce {
            offer: "ab12".into(),
        },
        WireChoice::Deny,
    ] {
        round_trip(RoomOp::Fallback(Fallback::Answer {
            wait: wait(),
            choice,
        }));
    }
    for outcome in [
        Ok(FallbackOutcome::AllowOnce),
        Ok(FallbackOutcome::Deny),
        Err(FallbackRefusal::Stale),
    ] {
        round_trip(RoomOp::Fallback(Fallback::Result {
            wait: wait(),
            outcome,
        }));
    }
}

#[test]
fn the_operations_do_not_exist_below_profile_seven() {
    let op = RoomOp::ApprovalDetail(ApprovalDetail::Ask { wait: wait() });
    assert!(frame(6, op.clone()).to_text().is_err(), "not encoded");
    let text = frame(7, op)
        .to_text()
        .unwrap()
        .replace("\"v\":7", "\"v\":6");
    assert!(decode_link_text(&text, &peer()).is_err(), "not decoded");
}

#[test]
fn an_unshowable_or_oversized_call_text_is_not_carried() {
    for text in ["", "a\u{7}b", &"x".repeat(16 * 1024 + 1)] {
        let op = RoomOp::ApprovalDetail(ApprovalDetail::Reply {
            wait: wait(),
            reply: DetailReply::Exact {
                offer: "ab12".into(),
                text: PrivateText::new(text),
            },
        });
        assert!(frame(7, op).to_text().is_err());
    }
}

#[test]
fn a_frame_that_mixes_or_invents_a_choice_is_malformed() {
    let good = frame(
        7,
        RoomOp::Fallback(Fallback::Answer {
            wait: wait(),
            choice: WireChoice::Deny,
        }),
    )
    .to_text()
    .unwrap();
    for bad in [
        good.replace(
            "\"deny\":\"deny\"",
            "\"deny\":\"deny\",\"allow_once\":\"ab\"",
        ),
        good.replace("\"deny\":\"deny\"", "\"always\":\"yes\""),
        good.replace("\"deny\":\"deny\"", "\"allow_once\":\"not an id!\""),
    ] {
        assert!(decode_link_text(&bad, &peer()).is_err(), "{bad}");
    }
    let refused = frame(
        7,
        RoomOp::Fallback(Fallback::Result {
            wait: wait(),
            outcome: Err(FallbackRefusal::Fenced),
        }),
    )
    .to_text()
    .unwrap()
    .replace("fenced", "invented");
    assert!(decode_link_text(&refused, &peer()).is_err());
}

#[test]
fn debug_output_of_a_reply_carries_no_call_text() {
    let op = RoomOp::ApprovalDetail(ApprovalDetail::Reply {
        wait: wait(),
        reply: DetailReply::Exact {
            offer: "ab12".into(),
            text: PrivateText::new("SENTINEL-ARGUMENT"),
        },
    });
    assert!(!format!("{:?}", frame(7, op)).contains("SENTINEL"));
}

#[test]
fn a_member_has_a_bounded_number_of_requests_in_flight_and_gets_the_place_back() {
    use super::approval_link::InFlight;
    use std::sync::Arc;
    let flight = Arc::new(InFlight::default());
    let other = PeerId::from_public_key(&[8; 32]).unwrap();
    let mut held: Vec<_> = (0..4)
        .map(|_| flight.take(room(), &peer()).expect("a place"))
        .collect();
    assert!(
        flight.take(room(), &peer()).is_none(),
        "the fifth is refused"
    );
    assert!(
        flight.take(room(), &other).is_some(),
        "another member is not starved"
    );
    drop(held.pop());
    assert!(
        flight.take(room(), &peer()).is_some(),
        "a finished request frees its place"
    );
}
