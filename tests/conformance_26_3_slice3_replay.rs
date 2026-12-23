//! Story 26.3, Task 0b: the captured conversation exchange, replayed through the
//! production decoders before any byte-specific assertion is pinned.
//!
//! `tests/fixtures/conversation-26-3/` holds what the production components wrote
//! and read over real QUIC (the candidate exchange) and what a REAL `rustain daemon`
//! binary answered when it was sent conversation frames while no conversation was
//! composed (the default). Provenance, redactions and the gaps are in the capture
//! README under `_bmad-output/planning-artifacts/research/conversation-26-3-capture-2026-12-19/`.
//! Every envelope must verify under the production verifier, every body must decode
//! with the production frame type and re-encode byte-for-byte equal, and every
//! verdict must map to the receipt the proof function gives it.

use std::path::Path;

use rustain::adapters::rap::{
    Answer, Frame, WIRE_VERSION, decision_pending_from_verdict, proof_from_verdict, verify_envelope,
};
use rustain::domain::models::conversation_delivery::{
    DeliveryReceipt, HeldReason, LastConfirmed, RefusalReason,
};
use rustain::domain::models::{AgentEnvelope, FrameOutcome, FrameRefusal, MessageKind};

fn entries(name: &str) -> Vec<serde_json::Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/conversation-26-3")
        .join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
        .lines()
        .map(|line| serde_json::from_str(line).expect("a fixture line is JSON"))
        .collect()
}

fn outcome_of(text: &str) -> FrameOutcome {
    match text {
        "accepted" => FrameOutcome::Accepted,
        "unanswered" => FrameOutcome::Unanswered,
        refused => {
            let class = refused.strip_prefix("refused:").expect("refused:<class>");
            FrameOutcome::Refused(
                serde_json::from_value::<FrameRefusal>(serde_json::json!(class)).expect("class"),
            )
        }
    }
}

/// What a sender may conclude from a content frame's verdict, per case.
fn expected_content(case: &str, nth: usize) -> DeliveryReceipt {
    match (case, nth) {
        ("ask-reply-answered", _) => DeliveryReceipt::Queued,
        ("held", 0) => DeliveryReceipt::Held(HeldReason::UnsolicitedDefault),
        ("held", _) => DeliveryReceipt::Held(HeldReason::ExplicitHold),
        ("consent-declined", _) => DeliveryReceipt::Refused(RefusalReason::ConsentDeclined),
        ("interrupt-not-permitted", _) => {
            DeliveryReceipt::Refused(RefusalReason::InterruptNotPermitted)
        }
        ("late-settling-unavailable-then-receipt", _) => {
            DeliveryReceipt::Unknown(LastConfirmed::Nothing)
        }
        // A fresh admission denial proves no effect and nothing about its cause.
        ("revoked-after-negotiation", _) => DeliveryReceipt::Refused(RefusalReason::NotAdmitted),
        ("replayed-content", _) => DeliveryReceipt::Unknown(LastConfirmed::Nothing),
        other => panic!("no expectation for {other:?}"),
    }
}

#[test]
fn the_candidate_exchange_verifies_decodes_re_encodes_unchanged_and_maps_to_the_right_receipt() {
    let captured = entries("candidate-exchange.jsonl");
    assert!(captured.len() >= 20, "{}", captured.len());
    let mut content_seen = std::collections::HashMap::<String, usize>::new();
    let mut seen_cases = std::collections::BTreeSet::new();
    for entry in &captured {
        let case = entry["case"].as_str().expect("case").to_owned();
        seen_cases.insert(case.clone());
        let envelope: AgentEnvelope<serde_json::Value> =
            serde_json::from_value(entry["envelope"].clone()).expect("an envelope");
        assert_eq!(envelope.header.kind, MessageKind::Conversation, "{case}");
        verify_envelope(&envelope, envelope.header.not_after - 1, None)
            .unwrap_or_else(|error| panic!("{case}: the captured signature must verify: {error}"));

        let body = &envelope.body;
        let verdict = &entry["verdict"];
        let outcome = outcome_of(verdict["outcome"].as_str().expect("outcome"));
        let answer = verdict["answer"].as_str();

        match serde_json::from_value::<Frame>(body.clone()) {
            Ok(frame) => {
                assert_eq!(
                    &serde_json::to_value(&frame).unwrap(),
                    body,
                    "{case}: re-encode"
                );
                match frame {
                    Frame::Hello(hello) if hello.v == WIRE_VERSION => {
                        if outcome.is_accepted() {
                            let offer = Answer::decode(answer.expect("an offer")).expect("offer");
                            assert!(
                                matches!(&offer, Answer::Offer { v, to, .. }
                                    if *v == WIRE_VERSION && to == envelope.signer.peer_id.as_str()),
                                "{case}: the offer is addressed to the hello's sender: {offer:?}"
                            );
                            assert_eq!(serde_json::to_string(&offer).unwrap(), answer.unwrap());
                        } else {
                            assert!(
                                answer.is_none(),
                                "{case}: a refused hello carries no answer"
                            );
                        }
                    }
                    Frame::Hello(hello) => {
                        assert_eq!(hello.v, 2, "{case}");
                        assert_eq!(outcome, FrameOutcome::Refused(FrameRefusal::Malformed));
                    }
                    Frame::Content(content) => {
                        assert_eq!(content.v, WIRE_VERSION, "{case}");
                        let nth = content_seen.entry(case.clone()).or_insert(0);
                        let receipt = proof_from_verdict(outcome, answer, LastConfirmed::Nothing);
                        assert_eq!(receipt, expected_content(&case, *nth), "{case} #{nth}");
                        *nth += 1;
                        // Only the frame parked on an open consent card is typed pending, in
                        // the real bytes: `{"op":"pending","v":1}` beside `refused:unavailable`.
                        assert_eq!(
                            decision_pending_from_verdict(outcome, answer),
                            case == "late-settling-unavailable-then-receipt",
                            "{case} #{nth}"
                        );
                        if let Some(text) = answer {
                            let typed = Answer::decode(text).expect("a verdict answer");
                            assert_eq!(serde_json::to_string(&typed).unwrap(), text);
                        }
                        if case == "replayed-content" {
                            let expected = &verdict["expected"];
                            assert!(
                                expected["next_sequence"].as_u64().unwrap() >= 2,
                                "{expected}"
                            );
                        }
                    }
                    Frame::Receipt(receipt) => {
                        // Receipt traffic is body-free and itself receives no receipt.
                        assert_eq!(case, "late-settling-unavailable-then-receipt");
                        assert_eq!(receipt.receipt, DeliveryReceipt::Queued);
                        assert!(outcome.is_accepted() && answer.is_none());
                    }
                }
            }
            Err(_) => {
                assert_eq!(case, "unknown-op", "only an unknown op is undecodable");
                assert_eq!(outcome, FrameOutcome::Refused(FrameRefusal::Malformed));
            }
        }
    }
    for case in [
        "ask-reply-answered",
        "replayed-content",
        "held",
        "consent-declined",
        "interrupt-not-permitted",
        "late-settling-unavailable-then-receipt",
        "revoked-after-negotiation",
        "unknown-op",
        "future-version",
        "cold-receiver-hello",
        "unpaired-receiver-hello",
    ] {
        assert!(
            seen_cases.contains(case),
            "the capture lost the case {case}"
        );
    }
}

#[test]
fn a_real_default_daemon_refused_every_conversation_frame_it_was_sent() {
    let captured = entries("real-daemon-default-refusal.jsonl");
    assert_eq!(captured.len(), 2);
    for entry in &captured {
        let envelope: AgentEnvelope<serde_json::Value> =
            serde_json::from_value(entry["envelope"].clone()).expect("an envelope");
        verify_envelope(&envelope, envelope.header.not_after - 1, None).expect("signed frame");
        assert_eq!(
            outcome_of(entry["verdict"]["outcome"].as_str().unwrap()),
            FrameOutcome::Refused(FrameRefusal::Malformed),
            "a default daemon takes no conversation frame"
        );
        assert!(
            entry["verdict"]["answer"].is_null(),
            "and offers no incarnation"
        );
    }
}
