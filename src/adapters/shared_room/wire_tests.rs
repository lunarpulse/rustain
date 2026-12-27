//! Tests of the room link frames. They drive `encode_link`, `decode_link` and the envelope
//! signature path; no byte value is pinned as a wire fixture (captures come with the transport
//! stories).

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::SigningKey;
use serde_json::{Value, json};

use super::*;
use crate::adapters::rap::{PeerDeliveryError, translate_verified_peer_envelope, verify_envelope};
use crate::adapters::shared_room::{
    Actor, ChatBody, GenesisBody, Kind, MemberDescriptor, SignedEntry, UnsignedEntry, sign_entry,
};

const NOW_MS: i64 = 1_000_000;

fn signer(seed: u8) -> AgentSigner {
    AgentSigner::from_signing_key(SigningKey::from_bytes(&[seed; 32]))
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn hash(label: &str) -> EntryHash {
    EntryHash::from_hash(Hash32::of(label.as_bytes()))
}

fn genesis(author: &AgentSigner) -> SignedEntry {
    let body = GenesisBody {
        name: "Docs room".to_owned(),
        topic: "ship the docs".to_owned(),
        budget: Budget {
            tokens: Some(100_000),
            cost_micros: None,
        },
        creator: MemberDescriptor {
            agent_name: "kira-agent".to_owned(),
            domain: "docs".to_owned(),
            operator_label: "Kira".to_owned(),
            home_relay: None,
            own_limit: Budget {
                tokens: Some(10_000),
                cost_micros: None,
            },
            supported_versions: vec![1],
        },
    };
    sign_entry(
        author,
        UnsignedEntry {
            v: 1,
            room: None,
            author: author.identity().peer_id.clone(),
            membership: None,
            seq: 0,
            prev: None,
            deps: Vec::new(),
            actor: Actor::Operator,
            at_ms: 1,
            kind: Kind::Genesis,
            body: body.to_value().expect("genesis body encodes"),
        },
    )
    .expect("genesis signs")
}

fn chat(author: &AgentSigner, genesis: &SignedEntry, text: &str) -> SignedEntry {
    let room = RoomId::from_hash(*genesis.hash().as_hash());
    sign_entry(
        author,
        UnsignedEntry {
            v: 1,
            room: Some(room),
            author: author.identity().peer_id.clone(),
            membership: Some(*room.as_hash()),
            seq: 1,
            prev: Some(genesis.hash()),
            deps: Vec::new(),
            actor: Actor::Operator,
            at_ms: 2,
            kind: Kind::Chat,
            body: ChatBody {
                text: text.to_owned(),
            }
            .to_value()
            .expect("chat body encodes"),
        },
    )
    .expect("chat signs")
}

struct Fixture {
    sender: AgentSigner,
    local: PeerId,
    genesis: SignedEntry,
    chat: SignedEntry,
    room: RoomId,
}

impl Fixture {
    fn new() -> Self {
        let sender = signer(1);
        let genesis = genesis(&sender);
        Self {
            local: signer(2).identity().peer_id.clone(),
            chat: chat(&sender, &genesis, "hello"),
            room: RoomId::from_hash(*genesis.hash().as_hash()),
            genesis,
            sender,
        }
    }

    fn entry(&self, signed: &SignedEntry) -> ObjectBytes {
        ObjectBytes::entry(signed.as_bytes().to_vec()).expect("entry within bound")
    }

    /// A frame text with `op` as its one operation, for this room and this local host.
    fn text(&self, op: &Value) -> String {
        json!({"v": 1, "room": self.room, "to": self.local, "op": op}).to_string()
    }

    /// Seal `text` as a verified hop from the sender, exactly as ingress would present it.
    fn hop(&self, text: &str) -> VerifiedHop {
        let envelope = seal(
            &self.sender,
            &self.room,
            text.to_owned(),
            &FeedPosition::start(),
            NOW_MS,
        )
        .expect("frame seals");
        VerifiedHop::new(envelope)
    }

    fn decode(&self, text: &str) -> Result<RoomRequest, LinkError> {
        decode_link(&self.hop(text), &self.local)
    }

    fn request(&self, op: RoomOp) -> RoomRequest {
        RoomRequest {
            version: 1,
            room: self.room,
            to: self.local.clone(),
            op,
        }
    }

    fn invite(&self) -> Invite {
        Invite {
            genesis: self.entry(&self.genesis),
            closure: vec![self.entry(&self.chat)],
            invite: self.entry(&self.chat),
            terms: Terms {
                name: "Docs room".to_owned(),
                topic: String::new(),
                budget: Budget {
                    tokens: Some(100_000),
                    cost_micros: Some(2_000_000),
                },
            },
            roster: vec![
                RosterLine {
                    peer: self.sender.identity().peer_id.clone(),
                    operator_label: "Kira".to_owned(),
                    agent_name: "kira-agent".to_owned(),
                },
                RosterLine {
                    peer: self.local.clone(),
                    operator_label: "Mina".to_owned(),
                    agent_name: "mina-agent".to_owned(),
                },
            ],
        }
    }

    fn every_operation(&self) -> Vec<RoomOp> {
        let statement = ObjectBytes::statement(b"opaque statement".to_vec()).expect("statement");
        let page = vec![self.entry(&self.genesis), self.entry(&self.chat)];
        vec![
            RoomOp::Invite(Box::new(self.invite())),
            RoomOp::InviteVoid {
                invite: hash("invite"),
                reason: VoidReason::TermsChanged,
                changed: ChangedTerms::default(),
            },
            RoomOp::InviteVoid {
                invite: hash("invite"),
                reason: VoidReason::TermsChanged,
                changed: ChangedTerms {
                    name: false,
                    topic: true,
                    tokens: false,
                    money: true,
                },
            },
            RoomOp::InviteVoid {
                invite: hash("invite"),
                reason: VoidReason::Archived,
                changed: ChangedTerms::default(),
            },
            RoomOp::Answer {
                invite: hash("invite"),
                answer: Answer::Accept(statement.clone()),
            },
            RoomOp::Answer {
                invite: hash("invite"),
                answer: Answer::Decline(DeclineReason::Declined),
            },
            RoomOp::Answer {
                invite: hash("invite"),
                answer: Answer::Decline(DeclineReason::Unpriced),
            },
            RoomOp::JoinResult {
                invite: hash("invite"),
                outcome: JoinOutcome::Joined {
                    join: self.entry(&self.chat),
                    closure: page.clone(),
                },
            },
            RoomOp::JoinResult {
                invite: hash("invite"),
                outcome: JoinOutcome::Refused(JoinRefusal::RoomFull),
            },
            RoomOp::Heads { statement },
            RoomOp::Pull(Pull {
                feeds: vec![FeedWant {
                    feed: FeedKey::creator(self.sender.identity().peer_id.clone(), &self.room),
                    from_seq: 3,
                    locator: vec![hash("held")],
                }],
                hashes: vec![hash("missing")],
                max_objects: 64,
                max_bytes: 512 * 1024,
            }),
            RoomOp::Entries {
                entries: page.clone(),
                more: true,
            },
            RoomOp::Push { entries: page },
        ]
    }
}

fn op_name(op: &RoomOp) -> String {
    let fixture = Fixture::new();
    let text = fixture.request(op.clone()).to_text().expect("text");
    let frame: Value = serde_json::from_str(&text).expect("json");
    frame["op"]
        .as_object()
        .and_then(|op| op.keys().next().cloned())
        .expect("one operation")
}

#[test]
fn every_operation_round_trips_through_a_signed_envelope_and_the_wire() {
    let fixture = Fixture::new();
    let mut names = Vec::new();
    for op in fixture.every_operation() {
        names.push(op_name(&op));
        let request = fixture.request(op);
        let envelope = encode_link(&fixture.sender, &request, &FeedPosition::start(), NOW_MS)
            .expect("frame encodes");
        assert_eq!(envelope.header.kind, MessageKind::Room);
        assert!(envelope.body.is_string(), "the body is the frame text");
        verify_envelope(&envelope, NOW_MS, None).expect("signature holds");

        let wire = serde_json::to_vec(&envelope).expect("envelope serializes");
        let received: AgentEnvelope<Value> = serde_json::from_slice(&wire).expect("parses");
        verify_envelope(&received, NOW_MS, None).expect("signature holds after the wire");
        let hop = VerifiedHop::new(received);
        assert_eq!(hop.signer(), &fixture.sender.identity().peer_id);
        assert_eq!(decode_link(&hop, &fixture.local), Ok(request));
    }
    names.sort();
    names.dedup();
    assert_eq!(
        names,
        [
            "answer",
            "entries",
            "heads",
            "invite",
            "invite_void",
            "join_result",
            "pull",
            "push"
        ],
        "the closed set is covered"
    );
}

#[test]
fn carried_bytes_come_out_exactly_as_they_went_in() {
    let fixture = Fixture::new();
    // Bytes no canonical JSON writer would produce, and not even UTF-8: any parse or rewrite on
    // the way changes them.
    let odd: Vec<Vec<u8>> = vec![
        b"{ \"z\": 1,  \"a\": [2, 1] }\n".to_vec(),
        vec![0xff, 0x00, b'{', b' ', 0x80],
        fixture.genesis.as_bytes().to_vec(),
        fixture.chat.as_bytes().to_vec(),
    ];
    let entries: Vec<ObjectBytes> = odd
        .iter()
        .map(|bytes| ObjectBytes::entry(bytes.clone()).expect("within bound"))
        .collect();
    let request = fixture.request(RoomOp::Push { entries });
    let text = request.to_text().expect("text");
    let RoomRequest {
        op: RoomOp::Push { entries },
        ..
    } = fixture.decode(&text).expect("decodes")
    else {
        panic!("not a push");
    };
    let got: Vec<&[u8]> = entries.iter().map(ObjectBytes::as_bytes).collect();
    let want: Vec<&[u8]> = odd.iter().map(Vec::as_slice).collect();
    assert_eq!(got, want);

    // The invite's genesis and a heads statement are carried the same way.
    let statement = ObjectBytes::statement(odd[0].clone()).expect("statement");
    let RoomRequest {
        op: RoomOp::Heads { statement: back },
        ..
    } = fixture
        .decode(
            &fixture
                .request(RoomOp::Heads { statement })
                .to_text()
                .expect("text"),
        )
        .expect("decodes")
    else {
        panic!("not heads");
    };
    assert_eq!(back.as_bytes(), odd[0].as_slice());
    let RoomRequest {
        op: RoomOp::Invite(invite),
        ..
    } = fixture
        .decode(
            &fixture
                .request(RoomOp::Invite(Box::new(fixture.invite())))
                .to_text()
                .expect("text"),
        )
        .expect("decodes")
    else {
        panic!("not an invite");
    };
    assert_eq!(invite.genesis.as_bytes(), fixture.genesis.as_bytes());
}

#[test]
fn a_frame_for_another_host_is_refused() {
    let fixture = Fixture::new();
    let request = fixture.request(RoomOp::Heads {
        statement: ObjectBytes::statement(b"s".to_vec()).expect("statement"),
    });
    let text = request.to_text().expect("text");
    // Right frame, delivered to a host that is not the signed destination.
    let other = signer(3).identity().peer_id.clone();
    let refused = decode_link(&fixture.hop(&text), &other);
    assert_eq!(refused, Err(LinkError::WrongDestination));
    assert_eq!(refused.unwrap_err().refusal(), LinkRefusal::NotForThisHost);
    // The destination is judged before the operation is read.
    let unreadable = fixture.text(&json!({"frobnicate": {}}));
    assert_eq!(
        decode_link(&fixture.hop(&unreadable), &other),
        Err(LinkError::WrongDestination)
    );
    assert!(
        fixture.decode(&text).is_ok(),
        "the destination itself accepts"
    );
}

#[test]
fn only_a_room_envelope_is_a_link_frame() {
    let fixture = Fixture::new();
    let text = fixture
        .request(fixture.every_operation().remove(1))
        .to_text()
        .expect("text");
    let sender = AgentId::from_peer_path(&format!(
        "{}/{LINK_SENDER_SUFFIX}",
        fixture.sender.identity().peer_id
    ))
    .expect("sender id");
    let envelope = fixture
        .sender
        .sign(
            sender.clone(),
            sender,
            CorrelationId::new("c"),
            MessageKind::PeerMessage,
            String::new(),
            1,
            NOW_MS,
            "n".to_owned(),
            Vec::new(),
            Value::String(text),
        )
        .expect("signs");
    assert_eq!(
        decode_link(&VerifiedHop::new(envelope), &fixture.local),
        Err(LinkError::NotRoomFrame)
    );
    // A room envelope whose body is not the frame string is malformed, not a panic.
    let hop = {
        let mut envelope = encode_link(
            &fixture.sender,
            &fixture.request(fixture.every_operation().remove(1)),
            &FeedPosition::start(),
            NOW_MS,
        )
        .expect("encodes");
        envelope.body = json!({"v": 1});
        VerifiedHop::new(envelope)
    };
    assert_eq!(decode_link(&hop, &fixture.local), Err(LinkError::Malformed));
}

#[test]
fn the_generic_translator_refuses_a_room_envelope() {
    let fixture = Fixture::new();
    for op in fixture.every_operation() {
        let envelope = encode_link(
            &fixture.sender,
            &fixture.request(op),
            &FeedPosition::start(),
            NOW_MS,
        )
        .expect("encodes");
        assert!(matches!(
            translate_verified_peer_envelope(envelope),
            Err(PeerDeliveryError::InvalidKind)
        ));
    }
    // The kind alone decides: a Room envelope with a body that is exactly what a peer message
    // body looks like is still refused.
    let mut envelope = encode_link(
        &fixture.sender,
        &fixture.request(fixture.every_operation().remove(1)),
        &FeedPosition::start(),
        NOW_MS,
    )
    .expect("encodes");
    envelope.body = Value::String("hello".to_owned());
    assert!(matches!(
        translate_verified_peer_envelope(envelope),
        Err(PeerDeliveryError::InvalidKind)
    ));
}

#[test]
fn an_unknown_operation_a_second_operation_or_none_is_refused() {
    let fixture = Fixture::new();
    let push = json!({"entries": ["AA"]});
    let cases: [(&str, Value, LinkError); 5] = [
        (
            "unknown",
            json!({"frobnicate": {}}),
            LinkError::UnknownOperation,
        ),
        (
            "two",
            json!({"push": push.clone(), "heads": {"statement": "AA"}}),
            LinkError::TwoOperations,
        ),
        (
            "known and unknown",
            json!({"push": push.clone(), "frobnicate": {}}),
            LinkError::TwoOperations,
        ),
        ("none", json!({}), LinkError::NoOperation),
        // Fetching a body is a later story's operation: outside version 1's closed set.
        (
            "later story",
            json!({"fetch": {}}),
            LinkError::UnknownOperation,
        ),
    ];
    for (label, op, want) in cases {
        assert_eq!(fixture.decode(&fixture.text(&op)), Err(want), "{label}");
    }
    assert!(
        fixture
            .decode(&fixture.text(&json!({"push": push})))
            .is_ok()
    );
}

#[test]
fn an_extra_field_is_refused_at_every_level() {
    let fixture = Fixture::new();
    let op = json!({"push": {"entries": ["AA"]}});
    let ok = fixture.text(&op);
    assert!(fixture.decode(&ok).is_ok());

    let mut top: Value = serde_json::from_str(&ok).expect("json");
    top["extra"] = json!(1);
    assert_eq!(
        fixture.decode(&top.to_string()),
        Err(LinkError::UnknownField)
    );

    let mut nested: Value = serde_json::from_str(&ok).expect("json");
    nested["op"]["push"]["extra"] = json!(1);
    assert_eq!(
        fixture.decode(&nested.to_string()),
        Err(LinkError::UnknownField)
    );

    // Inside a listed object too.
    let mut operations = fixture.every_operation();
    let at = operations
        .iter()
        .position(|op| matches!(op, RoomOp::Pull(_)))
        .expect("a pull");
    let mut pull: Value = serde_json::from_str(
        &fixture
            .request(operations.remove(at))
            .to_text()
            .expect("text"),
    )
    .expect("json");
    pull["op"]["pull"]["feeds"][0]["extra"] = json!(1);
    assert_eq!(
        fixture.decode(&pull.to_string()),
        Err(LinkError::UnknownField)
    );

    let mut lacking: Value = serde_json::from_str(&ok).expect("json");
    lacking.as_object_mut().expect("object").remove("to");
    assert_eq!(
        fixture.decode(&lacking.to_string()),
        Err(LinkError::MissingField)
    );
}

#[test]
fn a_duplicate_field_is_refused_where_it_sits() {
    let fixture = Fixture::new();
    let room = fixture.room;
    let to = &fixture.local;
    let entries = r#"{"entries":["AA"]}"#;
    let cases = [
        // Top level.
        format!(
            r#"{{"v":1,"room":"{room}","room":"{room}","to":"{to}","op":{{"push":{entries}}}}}"#
        ),
        // Same operation twice is a duplicate, not "two operations".
        format!(
            r#"{{"v":1,"room":"{room}","to":"{to}","op":{{"push":{entries},"push":{entries}}}}}"#
        ),
        // In the operation's arguments.
        format!(
            r#"{{"v":1,"room":"{room}","to":"{to}","op":{{"push":{{"entries":["AA"],"entries":["AA"]}}}}}}"#
        ),
        // In a listed object.
        format!(
            r#"{{"v":1,"room":"{room}","to":"{to}","op":{{"pull":{{"feeds":[{{"author":"{to}","author":"{to}","membership":"{room}","from":0}}],"hashes":[],"max_objects":1,"max_bytes":1}}}}}}"#
        ),
    ];
    for text in cases {
        assert_eq!(
            fixture.decode(&text),
            Err(LinkError::DuplicateField),
            "{text}"
        );
    }
}

#[test]
fn lists_above_their_bounds_are_refused_and_the_bounds_themselves_pass() {
    let fixture = Fixture::new();
    let push = |count: usize| fixture.text(&json!({"push": {"entries": vec!["AA"; count]}}));
    assert!(fixture.decode(&push(MAX_PAGE_OBJECTS)).is_ok());
    assert_eq!(
        fixture.decode(&push(MAX_PAGE_OBJECTS + 1)),
        Err(LinkError::ListTooLong)
    );

    let feed = json!({
        "author": fixture.sender.identity().peer_id,
        "membership": fixture.room,
        "from": 0,
        "locator": []
    });
    let pull = |feeds: usize, hashes: usize| {
        fixture.text(&json!({"pull": {
            "feeds": vec![feed.clone(); feeds],
            "hashes": vec![hash("h"); hashes],
            "max_objects": 1,
            "max_bytes": 1
        }}))
    };
    assert!(
        fixture
            .decode(&pull(MAX_PULL_FEEDS, MAX_PULL_HASHES))
            .is_ok()
    );
    assert_eq!(
        fixture.decode(&pull(MAX_PULL_FEEDS + 1, 0)),
        Err(LinkError::ListTooLong),
        "heads"
    );
    assert_eq!(
        fixture.decode(&pull(1, MAX_PULL_HASHES + 1)),
        Err(LinkError::ListTooLong),
        "deps"
    );
    let located = |held: usize| {
        fixture.text(&json!({"pull": {
            "feeds": [{
                "author": fixture.sender.identity().peer_id,
                "membership": fixture.room,
                "from": 0,
                "locator": vec![hash("h"); held]
            }],
            "hashes": [],
            "max_objects": 1,
            "max_bytes": 1
        }}))
    };
    assert!(fixture.decode(&located(MAX_LOCATOR)).is_ok());
    assert_eq!(
        fixture.decode(&located(MAX_LOCATOR + 1)),
        Err(LinkError::ListTooLong),
        "locator"
    );

    // The invite's closure and roster, edited into an otherwise valid invite.
    let invite = fixture
        .request(RoomOp::Invite(Box::new(fixture.invite())))
        .to_text()
        .expect("text");
    let widened = |list: &str, count: usize| {
        let mut frame: Value = serde_json::from_str(&invite).expect("json");
        let items = frame["op"]["invite"][list]
            .as_array()
            .expect("list")
            .clone();
        frame["op"]["invite"][list] =
            Value::Array(items.iter().cycle().take(count).cloned().collect());
        frame.to_string()
    };
    assert!(fixture.decode(&widened("roster", MAX_ROSTER)).is_ok());
    assert_eq!(
        fixture.decode(&widened("roster", MAX_ROSTER + 1)),
        Err(LinkError::ListTooLong)
    );
    assert!(
        fixture
            .decode(&widened("closure", MAX_PAGE_OBJECTS))
            .is_ok()
    );
    assert_eq!(
        fixture.decode(&widened("closure", MAX_PAGE_OBJECTS + 1)),
        Err(LinkError::ListTooLong)
    );
}

#[test]
fn objects_and_pages_above_their_bounds_are_refused() {
    let fixture = Fixture::new();
    let sized = |count: usize, each: usize| {
        let entry = b64(&vec![7u8; each]);
        fixture.text(&json!({"push": {"entries": vec![entry; count]}}))
    };
    // 8 × 60 KiB fills the page's 512 KiB; one more does not fit.
    assert!(fixture.decode(&sized(8, 60 * 1024)).is_ok());
    assert_eq!(
        fixture.decode(&sized(9, 60 * 1024)),
        Err(LinkError::PageTooLarge)
    );
    // One entry at its bound passes; one byte over does not.
    assert!(fixture.decode(&sized(1, MAX_ENTRY_BYTES)).is_ok());
    assert_eq!(
        fixture.decode(&sized(1, MAX_ENTRY_BYTES + 1)),
        Err(LinkError::ObjectTooLarge)
    );
    let heads =
        |bytes: usize| fixture.text(&json!({"heads": {"statement": b64(&vec![7u8; bytes])}}));
    assert!(fixture.decode(&heads(MAX_STATEMENT_BYTES)).is_ok());
    assert_eq!(
        fixture.decode(&heads(MAX_STATEMENT_BYTES + 1)),
        Err(LinkError::ObjectTooLarge)
    );
}

#[test]
fn a_huge_declared_length_is_refused_before_it_is_read() {
    let fixture = Fixture::new();
    // Not base64 at all: had the string been decoded first this would be "malformed". It is
    // refused for its length, so nothing was decoded or allocated for it.
    let junk = "!".repeat(MAX_ENTRY_BYTES * 2);
    assert_eq!(
        fixture.decode(&fixture.text(&json!({"push": {"entries": [junk]}}))),
        Err(LinkError::ObjectTooLarge)
    );
    // The whole frame text is judged before it is parsed: this is not JSON.
    let padded = " ".repeat(MAX_LINK_BODY_BYTES + 1);
    assert_eq!(fixture.decode(&padded), Err(LinkError::Oversized));
    assert_eq!(LinkError::Oversized.refusal(), LinkRefusal::TooLarge);

    let pull = |objects: u64, bytes: u64| {
        fixture.text(&json!({"pull": {
            "feeds": [],
            "hashes": [hash("h")],
            "max_objects": objects,
            "max_bytes": bytes
        }}))
    };
    assert!(fixture.decode(&pull(64, 512 * 1024)).is_ok());
    assert_eq!(fixture.decode(&pull(65, 1)), Err(LinkError::PageTooLarge));
    assert_eq!(
        fixture.decode(&pull(1, 512 * 1024 + 1)),
        Err(LinkError::PageTooLarge)
    );
    assert_eq!(
        fixture.decode(&pull(1, u64::MAX)),
        Err(LinkError::PageTooLarge)
    );
    assert_eq!(fixture.decode(&pull(0, 1)), Err(LinkError::Malformed));
}

#[test]
fn an_unsupported_version_is_its_own_refusal() {
    let fixture = Fixture::new();
    // The same frame, with a field no version-1 frame has: under version 1 it is an unknown
    // field, under a version this host does not implement it is the version that is refused,
    // and nothing else is judged.
    let at = |version: Value| {
        json!({
            "v": version,
            "room": fixture.room,
            "to": fixture.local,
            "op": {"from_the_future": {"x": 1}},
            "also": "new"
        })
        .to_string()
    };
    assert_eq!(fixture.decode(&at(json!(1))), Err(LinkError::UnknownField));
    for unsupported in [json!(7), json!(0), json!(65_536), json!(u64::MAX)] {
        assert_eq!(
            fixture.decode(&at(unsupported)),
            Err(LinkError::UnsupportedVersion)
        );
    }
    assert_eq!(fixture.decode(&at(json!("1"))), Err(LinkError::Malformed));
    assert_eq!(
        LinkError::UnsupportedVersion.refusal(),
        LinkRefusal::UnsupportedVersion
    );
    assert_ne!(
        LinkError::Malformed.refusal(),
        LinkRefusal::UnsupportedVersion
    );

    let mut request = fixture.request(fixture.every_operation().remove(1));
    request.version = 7;
    assert!(matches!(
        encode_link(&fixture.sender, &request, &FeedPosition::start(), NOW_MS),
        Err(EncodeError::Link(LinkError::UnsupportedVersion))
    ));
}

#[test]
fn an_invite_whose_genesis_is_not_its_rooms_is_refused() {
    let fixture = Fixture::new();
    let other = genesis(&signer(9));
    let mut invite = fixture.invite();
    invite.genesis = fixture.entry(&other);
    let request = fixture.request(RoomOp::Invite(Box::new(invite.clone())));
    assert!(matches!(request.to_text(), Err(LinkError::RoomMismatch)));
    // A sender that skips the encoder is refused by the decoder all the same.
    let honest = fixture
        .request(RoomOp::Invite(Box::new(fixture.invite())))
        .to_text()
        .expect("text");
    let mut frame: Value = serde_json::from_str(&honest).expect("json");
    frame["op"]["invite"]["genesis"] = json!(b64(invite.genesis.as_bytes()));
    assert_eq!(
        fixture.decode(&frame.to_string()),
        Err(LinkError::RoomMismatch)
    );
}

#[test]
fn error_texts_echo_nothing_that_was_received() {
    let fixture = Fixture::new();
    let marker = "ZX-MARKER-91";
    let room = fixture.room;
    let to = &fixture.local;
    let cases = [
        format!(r#"{{"v":1,"room":"{room}","to":"{to}","op":{{"{marker}":{{}}}}}}"#),
        format!(
            r#"{{"v":1,"room":"{room}","to":"{to}","op":{{"push":{{"entries":["AA"],"{marker}":1}}}}}}"#
        ),
        format!(
            r#"{{"v":1,"room":"{room}","to":"{to}","{marker}":1,"op":{{"push":{{"entries":["AA"]}}}}}}"#
        ),
        format!(r#"{{"v":1,"room":"{marker}","to":"{to}","op":{{}}}}"#),
        format!(r#"{{"v":1,"room":"{room}","to":"{marker}","op":{{}}}}"#),
        format!(r#"{{"v":"{marker}","room":"{room}","to":"{to}","op":{{}}}}"#),
        format!(
            r#"{{"v":1,"room":"{room}","to":"{to}","op":{{"{marker}":{{}},"{marker}2":{{}}}}}}"#
        ),
        format!(r#"{{"v":1,"room":"{room}","room":"{marker}","to":"{to}","op":{{}}}}"#),
        format!(
            r#"{{"v":1,"room":"{room}","to":"{to}","op":{{"push":{{"entries":["{marker}!"]}}}}}}"#
        ),
        format!("{marker} not json"),
    ];
    for text in cases {
        let error = fixture.decode(&text).expect_err("refused");
        for shown in [error.to_string(), format!("{error:?}")] {
            assert!(!shown.contains(marker), "{shown}");
        }
    }
}

#[test]
fn the_encoder_refuses_what_the_decoder_would() {
    let fixture = Fixture::new();
    let entry = fixture.entry(&fixture.chat);
    let too_many = fixture.request(RoomOp::Push {
        entries: vec![entry.clone(); MAX_PAGE_OBJECTS + 1],
    });
    assert_eq!(too_many.to_text(), Err(LinkError::ListTooLong));
    let empty = fixture.request(RoomOp::Push {
        entries: Vec::new(),
    });
    assert_eq!(empty.to_text(), Err(LinkError::Malformed));
    let heavy = ObjectBytes::entry(vec![1u8; MAX_ENTRY_BYTES]).expect("at bound");
    let overfull = fixture.request(RoomOp::Push {
        entries: vec![heavy; 9],
    });
    assert_eq!(overfull.to_text(), Err(LinkError::PageTooLarge));
    let greedy = fixture.request(RoomOp::Pull(Pull {
        feeds: Vec::new(),
        hashes: vec![hash("h")],
        max_objects: 65,
        max_bytes: 1,
    }));
    assert_eq!(greedy.to_text(), Err(LinkError::PageTooLarge));
    assert_eq!(
        ObjectBytes::entry(vec![0; MAX_ENTRY_BYTES + 1]),
        Err(LinkError::ObjectTooLarge)
    );
    assert_eq!(
        ObjectBytes::statement(Vec::new()),
        Err(LinkError::Malformed)
    );
}

#[test]
fn a_reply_is_a_short_token_and_an_unknown_class_is_still_a_refusal() {
    for reply in [
        RoomReply::Accepted,
        RoomReply::Refused(LinkRefusal::RoomsOff),
        RoomReply::Refused(LinkRefusal::UnknownRoom),
        RoomReply::Refused(LinkRefusal::NotMember),
        RoomReply::Refused(LinkRefusal::NotAuthorized),
        RoomReply::Refused(LinkRefusal::NotForThisHost),
        RoomReply::Refused(LinkRefusal::UnsupportedVersion),
        RoomReply::Refused(LinkRefusal::Malformed),
        RoomReply::Refused(LinkRefusal::TooLarge),
        RoomReply::Refused(LinkRefusal::UnknownBody),
    ] {
        let answer = reply.to_answer();
        assert!(answer.len() <= MAX_FRAME_ANSWER_BYTES);
        assert_eq!(RoomReply::from_answer(&answer), Ok(reply));
    }
    assert_eq!(
        RoomReply::from_answer("refused:from_a_newer_build"),
        Ok(RoomReply::Refused(LinkRefusal::Unclassified))
    );
    assert_eq!(RoomReply::from_answer("ok"), Err(LinkError::Malformed));
    assert_eq!(
        RoomReply::from_answer(&"a".repeat(MAX_FRAME_ANSWER_BYTES + 1)),
        Err(LinkError::Oversized)
    );
}

/// An unknown version addressed to another host is a frame for another host, never the
/// "needs a newer rustain" refusal: the destination is judged first (AD-2811).
#[test]
fn a_future_version_for_another_host_is_not_for_this_host() {
    let fixture = Fixture::new();
    let other = signer(3).identity().peer_id.clone();
    let future = json!({
        "v": 7,
        "room": fixture.room,
        "to": other,
        "op": {"from_the_future": {}}
    })
    .to_string();
    assert_eq!(fixture.decode(&future), Err(LinkError::WrongDestination));
    // Control: the same frame addressed here is the version refusal.
    let here = future.replace(other.as_str(), fixture.local.as_str());
    assert_eq!(fixture.decode(&here), Err(LinkError::UnsupportedVersion));
}

/// Text that is one line to a terminal but not to a reader (line separators, direction
/// overrides, zero-width characters) is refused wherever a frame carries a name, a topic or a
/// label, on the way out and on the way in.
#[test]
fn display_unsafe_text_is_refused_in_terms_and_roster_labels() {
    let fixture = Fixture::new();
    let invite = fixture
        .request(RoomOp::Invite(Box::new(fixture.invite())))
        .to_text()
        .expect("text");
    let with = |path: &[&str], text: &str| {
        let mut frame: Value = serde_json::from_str(&invite).expect("json");
        let mut at = &mut frame["op"]["invite"];
        for key in path {
            at = &mut at[*key];
        }
        *at = json!(text);
        frame.to_string()
    };
    let name = ["terms", "name"];
    let topic = ["terms", "topic"];
    assert!(fixture.decode(&with(&name, "Docs room")).is_ok(), "control");
    for unsafe_text in ["a\u{2028}b", "a\u{202e}b", "\u{200b}", "a\u{2066}b", "a\nb"] {
        for path in [&name[..], &topic[..]] {
            let text = with(path, unsafe_text);
            assert_eq!(fixture.decode(&text), Err(LinkError::Malformed), "{path:?}");
        }
    }
    // The roster is a JSON array: edit its first line directly.
    let mut frame: Value = serde_json::from_str(&invite).expect("json");
    frame["op"]["invite"]["roster"][0]["operator"] = json!("Ki\u{202e}ra");
    assert_eq!(
        fixture.decode(&frame.to_string()),
        Err(LinkError::Malformed)
    );
    frame["op"]["invite"]["roster"][0]["operator"] = json!("Kira");
    frame["op"]["invite"]["roster"][0]["agent"] = json!("\u{2029}");
    assert_eq!(
        fixture.decode(&frame.to_string()),
        Err(LinkError::Malformed)
    );

    // The encoder refuses the same text before anything is signed.
    for unsafe_text in ["a\u{2028}b", "\u{202e}", "\u{200b}"] {
        let mut named = fixture.invite();
        named.terms.name = unsafe_text.to_owned();
        let mut labelled = fixture.invite();
        labelled.roster[0].agent_name = unsafe_text.to_owned();
        for bad in [named, labelled] {
            let request = fixture.request(RoomOp::Invite(Box::new(bad)));
            assert!(request.to_text().is_err(), "{unsafe_text:?}");
        }
    }
}

#[test]
fn a_void_frame_names_the_terms_that_changed_from_a_closed_list_or_none() {
    let fixture = Fixture::new();
    let void = |changed: Option<Value>| {
        let mut args = json!({"invite": hash("invite"), "reason": "terms_changed"});
        if let (Some(changed), Some(fields)) = (changed, args.as_object_mut()) {
            fields.insert("changed".to_owned(), changed);
        }
        fixture.decode(&fixture.text(&json!({"invite_void": args})))
    };
    let named = |request: Result<RoomRequest, LinkError>| match request.map(|found| found.op) {
        Ok(RoomOp::InviteVoid { changed, .. }) => Ok(changed),
        Ok(_) => panic!("a void frame"),
        Err(error) => Err(error),
    };

    assert_eq!(named(void(None)), Ok(ChangedTerms::default()));
    assert_eq!(
        named(void(Some(json!(["topic", "money"])))),
        Ok(ChangedTerms {
            name: false,
            topic: true,
            tokens: false,
            money: true,
        })
    );
    assert_eq!(
        named(void(Some(json!(["budget"])))),
        Err(LinkError::Malformed),
        "a name outside the list"
    );
    assert_eq!(
        named(void(Some(json!([
            "name", "topic", "tokens", "money", "name"
        ])))),
        Err(LinkError::ListTooLong)
    );
    assert_eq!(
        named(void(Some(json!("topic")))),
        Err(LinkError::Malformed),
        "a list, not a word"
    );
}

#[test]
fn an_ended_void_is_said_and_read_only_in_a_room_whose_profile_can_be_archived() {
    let fixture = Fixture::new();
    let void = json!({"invite_void": {"invite": hash("invite"), "reason": "ended"}});
    assert_eq!(
        fixture.decode(&fixture.text(&void)),
        Err(LinkError::Malformed),
        "a room of version 1 has no archive, so it has no end to void an invite with"
    );

    let said = RoomOp::InviteVoid {
        invite: hash("invite"),
        reason: VoidReason::Ended,
        changed: ChangedTerms::default(),
    }
    .to_value(&fixture.room)
    .expect("encodes");
    assert_eq!(said["invite_void"]["reason"], json!("ended"));
}

// ── Story 28.3, I5: `fetch` and `body` ────────────────────────────────────────────────────────

fn body_args(hash: Hash32, seq: u32, last: bool, bytes: &[u8]) -> String {
    json!({"hash": hash, "seq": seq, "last": last, "bytes": b64(bytes)}).to_string()
}

fn decode_chunk(text: &str) -> Result<RoomOp, LinkError> {
    decode_body(parse_fields(text).expect("an object"))
}

#[test]
fn the_body_operations_do_not_exist_in_a_room_whose_profile_has_no_contributions() {
    let fixture = Fixture::new();
    let the_hash = Hash32::of(b"body");
    let without: Vec<u16> = Profile::SUPPORTED
        .iter()
        .copied()
        .filter(|version| !bodies_known(*version))
        .collect();
    assert!(without.contains(&1), "the first profile has no bodies");
    for version in without {
        for op in [
            RoomOp::Fetch { hash: the_hash },
            RoomOp::Body {
                hash: the_hash,
                seq: 0,
                last: true,
                bytes: vec![1],
            },
        ] {
            let request = RoomRequest {
                version,
                room: fixture.room,
                to: fixture.local.clone(),
                op,
            };
            assert_eq!(
                request.to_text(),
                Err(LinkError::UnknownOperation),
                "the sender builds nothing a receiver would not know (version {version})"
            );
        }
        for (name, args) in [
            ("fetch", json!({"hash": the_hash})),
            (
                "body",
                serde_json::from_str(&body_args(the_hash, 0, true, b"x")).expect("json"),
            ),
        ] {
            let text =
                json!({"v": version, "room": fixture.room, "to": fixture.local, "op": {name: args}})
                    .to_string();
            assert_eq!(
                fixture.decode(&text),
                Err(LinkError::UnknownOperation),
                "{name} at version {version}"
            );
        }
    }
}

#[test]
fn a_fetch_names_one_hash_and_nothing_else() {
    let hash = Hash32::of(b"body");
    let args = |text: &str| decode_fetch(parse_fields(text).expect("an object"));
    assert_eq!(
        args(&json!({"hash": hash}).to_string()),
        Ok(RoomOp::Fetch { hash })
    );
    // A path, a listing, a second field and a missing hash are not fetches.
    for text in [
        r#"{"hash":"../../etc/passwd"}"#,
        r#"{"hash":"/etc/passwd"}"#,
        r#"{"hash":"ABCDEF"}"#,
        r#"{"path":"/etc/passwd"}"#,
        r"{}",
    ] {
        assert!(args(text).is_err(), "{text}");
    }
    assert_eq!(
        args(&json!({"hash": hash, "path": "x"}).to_string()),
        Err(LinkError::UnknownField)
    );
}

#[test]
fn a_chunk_is_judged_against_its_bounds_before_and_after_it_is_read() {
    let hash = Hash32::of(b"body");
    let whole = vec![7_u8; MAX_CHUNK_BYTES];
    assert_eq!(
        decode_chunk(&body_args(hash, 3, false, &whole)),
        Ok(RoomOp::Body {
            hash,
            seq: 3,
            last: false,
            bytes: whole
        }),
        "a chunk of exactly the bound passes"
    );
    assert_eq!(
        decode_chunk(&body_args(hash, 0, false, &vec![7_u8; MAX_CHUNK_BYTES + 1])),
        Err(LinkError::ObjectTooLarge)
    );
    assert_eq!(
        decode_chunk(&body_args(hash, 0, false, &[])),
        Err(LinkError::Malformed),
        "only the last chunk may be empty"
    );
    assert!(decode_chunk(&body_args(hash, 0, true, &[])).is_ok());
    assert!(decode_chunk(&body_args(hash, MAX_BODY_CHUNKS - 1, true, b"x")).is_ok());
    assert_eq!(
        decode_chunk(&body_args(hash, MAX_BODY_CHUNKS, true, b"x")),
        Err(LinkError::Malformed),
        "no body has so many chunks"
    );
    // A declared length far above the bound is refused unread.
    let huge = format!(
        r#"{{"hash":"{hash}","seq":0,"last":true,"bytes":"{}"}}"#,
        "A".repeat(encoded_len(MAX_CHUNK_BYTES) + 16)
    );
    assert_eq!(decode_chunk(&huge), Err(LinkError::ObjectTooLarge));
    for text in [
        format!(r#"{{"hash":"{hash}","seq":0,"last":true,"bytes":"!!"}}"#),
        format!(r#"{{"hash":"{hash}","seq":-1,"last":true,"bytes":"AA"}}"#),
        format!(r#"{{"hash":"{hash}","seq":0,"bytes":"AA"}}"#),
    ] {
        assert!(decode_chunk(&text).is_err(), "{text}");
    }
    assert_eq!(
        decode_chunk(&format!(
            r#"{{"hash":"{hash}","seq":0,"last":true,"bytes":"AA","path":"x"}}"#
        )),
        Err(LinkError::UnknownField)
    );
}

#[test]
fn the_encoder_refuses_the_chunk_the_decoder_would() {
    let fixture = Fixture::new();
    let hash = Hash32::of(b"body");
    for (seq, last, bytes) in [
        (0, false, vec![0_u8; MAX_CHUNK_BYTES + 1]),
        (0, false, Vec::new()),
        (MAX_BODY_CHUNKS, true, vec![1]),
    ] {
        let op = RoomOp::Body {
            hash,
            seq,
            last,
            bytes,
        };
        assert!(op.to_value(&fixture.room).is_err());
    }
}

#[test]
fn a_body_frame_has_a_bound_of_its_own_and_no_other_frame_borrows_it() {
    let fixture = Fixture::new();
    let hash = Hash32::of(b"body");
    let op = RoomOp::Body {
        hash,
        seq: 0,
        last: false,
        bytes: vec![0xA5; MAX_CHUNK_BYTES],
    };
    let text = json!({
        "v": Profile::HIGHEST_VERSION + 2,
        "room": fixture.room,
        "to": fixture.local,
        "op": op.to_value(&fixture.room).expect("a chunk of the bound"),
    })
    .to_string();
    assert!(text.starts_with(BODY_FRAME_PREFIX), "{}", &text[..40]);
    assert!(
        text.len() > MAX_LINK_BODY_BYTES && text.len() <= MAX_BODY_FRAME_BYTES,
        "a whole chunk does not fit the ordinary bound, and fits its own: {}",
        text.len()
    );
    // Past the size check the version is the next thing judged: this build has no such room.
    assert_eq!(
        decode_link_text(&text, &fixture.local),
        Err(LinkError::UnsupportedVersion)
    );
    // The same size under any other operation is oversized, and so is a body frame above its
    // own bound.
    let padded = format!(
        r#"{{"op":{{"push":{{"entries":["{}"]}}}},"room":"{}","to":"{}","v":1}}"#,
        "A".repeat(MAX_LINK_BODY_BYTES),
        fixture.room,
        fixture.local
    );
    assert_eq!(
        decode_link_text(&padded, &fixture.local),
        Err(LinkError::Oversized)
    );
    let over = format!("{BODY_FRAME_PREFIX}{}", " ".repeat(MAX_BODY_FRAME_BYTES));
    assert_eq!(
        decode_link_text(&over, &fixture.local),
        Err(LinkError::Oversized)
    );
}
