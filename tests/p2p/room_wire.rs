//! Story 28.1, Task 0b (RR-281-9): the room wire and the room objects, captured once and pinned.
//!
//! `tests/fixtures/room_wire/v<N>/` holds, for room protocol version N, what one room of
//! several hosts produced from fixed seeds and a fixed clock:
//!
//! - `manifest.json`: the roles, their public keys and peer ids, and what is normalised;
//! - `genesis.json`: the genesis vector (RR-281-9): the unsigned canonical bytes, the signed
//!   preimage, the signed bytes, the signature, the room ID and the first reference to it;
//! - `entries.json`: every entry kind of the version as the exact signed bytes with its hash;
//! - `projection.json`: what those entries fold to;
//! - `frames.json`: every room frame kind with its direction, sent over real iroh QUIC between
//!   hosts, the bytes the sender wrote, what the receiver decoded and the reply;
//! - `refusals.json`: the refusal and silence of a real room host for the cases that must stay
//!   closed (wrong destination, unadmitted, removed, paired stranger, rooms off).
//!
//! **The capture is a deliberate act**: `capture_room_wire` is `#[ignore]` and writes only where
//! `RUSTAIN_CAPTURE_ROOM_WIRE` names (see `scripts/capture-room-wire.sh`). The ordinary test
//! `room_wire_fixtures_hold` reads every `v*` directory and proves that today's code decodes,
//! re-encodes and folds what is there to the same bytes and the same projection, so a later
//! change of version 1 goes red. A later version adds a directory of its own with the same file
//! names and may add roles to [`ROLES`] and keys to the projection summary; it never edits a
//! directory that was captured.
//!
//! **Determinism.** Every seed below is a disposable test seed, written in this file and never
//! in a fixture; a fixture holds public keys only. Entry times, frame times, positions and
//! nonces are fixed here. Ed25519 signing is deterministic, so nothing in the fixtures is
//! normalised: `manifest.json` lists `"normalised": []`. Frames are encoded with
//! `encode_link_with_nonce`; the production `encode_link` draws its nonce from the system RNG
//! and its frames can never be captured byte for byte.

use std::collections::BTreeMap;

use async_trait::async_trait;
use rustain::adapters::rap::verify_envelope;
use rustain::adapters::shared_room::wire::{
    Answer, ChangedTerms, DeclineReason, FeedWant, Invite, JoinOutcome, JoinRefusal, LinkError,
    ObjectBytes, Pull, RosterLine, Terms as LinkTerms, VoidReason, decode_link_text,
    encode_link_with_nonce,
};
use rustain::adapters::shared_room::{ChatBody, HeadRef};
use rustain::adapters::shared_room::{
    EntryStatus, FeedKey, InviteState, MemberState, Profile, Projection, RefusalReason,
    RefusedBody, SignedAcceptance, TermsBody, VerifiedSet, fold, sign_heads,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::*;

/// The roles of the captures, with their disposable seeds. The seeds live here and nowhere
/// else; a fixture names a role and its public key.
const ROLES: [(&str, u8); 8] = [
    ("kira", 17),
    ("mina", 31),
    ("joon", 32),
    ("ravi", 33),
    ("sam", 34),
    ("pearl", 35),
    ("pat", 41),
    ("zed", 77),
];

/// Where a deliberate capture is written.
const CAPTURE_ENV: &str = "RUSTAIN_CAPTURE_ROOM_WIRE";
/// The entry clock: each entry is one second after the one before.
const BASE_MS: u64 = 1_700_000_000_000;

fn role_seed(role: &str) -> u8 {
    ROLES
        .iter()
        .find(|(name, _)| *name == role)
        .unwrap_or_else(|| panic!("role {role:?} has no seed: add it to ROLES"))
        .1
}

fn role_signer(role: &str) -> AgentSigner {
    signer(role_seed(role))
}

fn role_peer(role: &str) -> PeerId {
    peer_of(role_seed(role))
}

fn role_of(peer: &PeerId) -> String {
    ROLES
        .iter()
        .find(|(_, seed)| peer_of(*seed) == *peer)
        .map_or_else(|| "?".to_owned(), |(name, _)| (*name).to_owned())
}

fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/room_wire")
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn text_of(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("room objects are UTF-8 JSON")
}

fn write_json(dir: &Path, name: &str, value: &Value) {
    let mut text = serde_json::to_string_pretty(value).expect("fixture encodes");
    text.push('\n');
    std::fs::write(dir.join(name), text).unwrap_or_else(|error| panic!("write {name}: {error}"));
}

fn read_json(dir: &Path, name: &str) -> Value {
    let text = std::fs::read_to_string(dir.join(name))
        .unwrap_or_else(|error| panic!("read {}/{name}: {error}", dir.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse {name}: {error}"))
}

// ── the scene: one room, every entry kind of version 1 ────────────────────────────────────────

struct Labeled {
    label: String,
    role: &'static str,
    entry: VerifiedEntry,
}

fn role_name(role: &str) -> &'static str {
    ROLES
        .iter()
        .map(|(name, _)| *name)
        .find(|name| *name == role)
        .unwrap_or_else(|| panic!("role {role:?} has no seed: add it to ROLES"))
}

/// Kira's room with Mina and Joon in it, Ravi who left, Sam who was removed and Pearl whose
/// invite expired; the terms changed once, and three of them posted. Entries are written through
/// the real store, one second apart from [`BASE_MS`].
fn build_scene(data: &Path) -> Vec<Labeled> {
    let kira = role_signer("kira");
    let mut tick = 0_u64;
    let mut next = || {
        tick += 1;
        BASE_MS + tick * 1_000
    };
    let genesis = create_room(data, "scene", &kira, BASE_MS);
    let terms = GenesisBody::from_value(&genesis.entry().body, 1)
        .expect("genesis body reads")
        .terms();
    let mut store = open(data, &genesis);
    let mut out = vec![Labeled {
        label: "genesis".to_owned(),
        role: "kira",
        entry: genesis.clone(),
    }];
    let append = |store: &mut RoomStore,
                  who: &'static str,
                  label: String,
                  at_ms: u64,
                  kind: Kind,
                  body: Value| {
        let entry = store
            .append_local(
                &role_signer(who),
                Draft {
                    actor: Actor::Operator,
                    at_ms,
                    kind,
                    body,
                },
            )
            .unwrap_or_else(|error| panic!("{label}: {error}"));
        Labeled {
            label,
            role: who,
            entry,
        }
    };
    let invite_body = |role: &str| {
        let member = role_signer(role);
        InviteBody {
            invitee: member.identity().peer_id.clone(),
            invitee_key: URL_SAFE_NO_PAD.encode(&member.identity().public_key),
            invitee_relay: None,
            terms_digest: terms.digest(),
            issued_ms: BASE_MS,
        }
        .to_value()
        .expect("invite body")
    };

    for role in ["mina", "joon", "ravi", "sam"] {
        let invite = append(
            &mut store,
            "kira",
            format!("invite.{role}"),
            next(),
            Kind::Invite,
            invite_body(role),
        );
        let acceptance = sign_acceptance(
            &role_signer(role),
            1,
            UnsignedAcceptance {
                invite: invite.entry.hash(),
                terms_digest: terms.digest(),
                descriptor: descriptor(role),
            },
        )
        .expect("acceptance signs");
        out.push(invite);
        let join = append(
            &mut store,
            "kira",
            format!("join.{role}"),
            next(),
            Kind::Join,
            JoinBody { acceptance }.to_value().expect("join body"),
        );
        out.push(join);
    }

    let pearl = append(
        &mut store,
        "kira",
        "invite.pearl".to_owned(),
        next(),
        Kind::Invite,
        invite_body("pearl"),
    );
    let pearl_hash = pearl.entry.hash();
    out.push(pearl);
    out.push(append(
        &mut store,
        "kira",
        "refused.pearl".to_owned(),
        next(),
        Kind::Refused,
        RefusedBody {
            target: pearl_hash,
            reason: RefusalReason::Expired,
        }
        .to_value()
        .expect("refused body"),
    ));
    out.push(append(
        &mut store,
        "kira",
        "terms".to_owned(),
        next(),
        Kind::Terms,
        TermsBody {
            topic: "ship the docs, take two".to_owned(),
            budget: Budget {
                tokens: Some(120_000),
                cost_micros: None,
            },
        }
        .to_value()
        .expect("terms body"),
    ));
    for (role, words) in [
        ("mina", "the outline is in"),
        ("sam", "one more pass before I go"),
        ("joon", "reading it now"),
        ("ravi", "last note from me"),
    ] {
        out.push(append(
            &mut store,
            role_name(role),
            format!("chat.{role}"),
            next(),
            Kind::Chat,
            ChatBody {
                text: words.to_owned(),
            }
            .to_value()
            .expect("chat body"),
        ));
    }
    out.push(append(
        &mut store,
        "ravi",
        "leave.ravi".to_owned(),
        next(),
        Kind::Leave,
        json!({}),
    ));
    out.push(append(
        &mut store,
        "kira",
        "remove.sam".to_owned(),
        next(),
        Kind::Remove,
        RemoveBody {
            target: role_peer("sam"),
        }
        .to_value()
        .expect("remove body"),
    ));
    out
}

fn labelled<'a>(scene: &'a [Labeled], label: &str) -> &'a VerifiedEntry {
    &scene
        .iter()
        .find(|entry| entry.label == label)
        .unwrap_or_else(|| panic!("the scene has no {label}"))
        .entry
}

fn kind_name(entry: &VerifiedEntry) -> String {
    format!("{:?}", entry.entry().kind).to_lowercase()
}

fn set_from(entries: &[VerifiedEntry]) -> VerifiedSet {
    let mut set = VerifiedSet::new(&entries[0]).expect("a genesis opens a set");
    for entry in &entries[1..] {
        set.insert(entry.clone()).expect("the same room");
    }
    set
}

fn status_name(status: Option<EntryStatus>) -> String {
    match status {
        None => "absent".to_owned(),
        Some(EntryStatus::Valid) => "valid".to_owned(),
        Some(EntryStatus::Void(void)) => format!("void:{:?}", void.reason),
    }
}

/// What the projection of the entries says, by role and label; the shape later versions extend
/// by adding keys, never by changing these.
fn summarize(projection: &Projection, labels: &[(String, EntryHash)]) -> Value {
    let members: Vec<Value> = projection
        .members()
        .iter()
        .map(|member| {
            json!({
                "role": role_of(&member.peer),
                "state": match member.state {
                    MemberState::Current => "current",
                    MemberState::Left { .. } => "left",
                    MemberState::Removed { .. } => "removed",
                },
                "creator": member.joined.is_none(),
                "invited_by": member.invited_by.as_ref().map(role_of),
                "operator_label": member.descriptor.operator_label,
            })
        })
        .collect();
    let invites: Vec<Value> = projection
        .invites()
        .iter()
        .map(|invite| {
            json!({
                "inviter": role_of(&invite.inviter),
                "invitee": role_of(&invite.invitee),
                "state": match invite.state {
                    InviteState::Open => "open",
                    InviteState::Joined { .. } => "joined",
                    InviteState::Void(_) => "void",
                    InviteState::Expired { .. } => "expired",
                },
            })
        })
        .collect();
    let posts: Vec<Value> = projection
        .posts()
        .iter()
        .map(|post| {
            json!({
                "author": role_of(&post.author),
                "text": post.text,
                "status": status_name(Some(post.status)),
            })
        })
        .collect();
    let statuses: Vec<Value> = labels
        .iter()
        .map(|(label, hash)| json!({ "entry": label, "status": status_name(projection.status(hash)) }))
        .collect();
    let (terms, _) = projection.terms();
    json!({
        "version": projection.version(),
        "creator": role_of(projection.creator()),
        "terms": {
            "name": terms.name,
            "topic": terms.topic,
            "tokens": terms.budget.tokens,
            "cost_micros": terms.budget.cost_micros,
        },
        "members": members,
        "invites": invites,
        "posts": posts,
        "statuses": statuses,
    })
}

fn manifest(version: u16) -> Value {
    let roles: BTreeMap<&str, Value> = ROLES
        .iter()
        .map(|(name, seed)| {
            let who = signer(*seed);
            (
                *name,
                json!({
                    "peer_id": who.identity().peer_id.as_str(),
                    "public_key": URL_SAFE_NO_PAD.encode(&who.identity().public_key),
                }),
            )
        })
        .collect();
    json!({
        "version": version,
        "what": "room protocol wire and object capture (Story 28.1, Task 0b, RR-281-9)",
        "keys": "disposable test seeds live in tests/p2p/room_wire.rs; this file holds public keys only",
        "clock": {
            "entry_base_ms": BASE_MS,
            "entry_step_ms": 1_000,
            "frame_now_ms": NOW_MS,
        },
        "normalised": [],
        "roles": roles,
        "files": [
            "genesis.json", "entries.json", "projection.json", "frames.json", "refusals.json"
        ],
    })
}

fn genesis_vector(scene: &[Labeled]) -> Value {
    let genesis = &scene[0].entry;
    let signed = text_of(genesis.bytes());
    let mut unsigned: Value = serde_json::from_str(&signed).expect("genesis is JSON");
    let signature = unsigned["sig"].take();
    unsigned["sig"] = Value::Null;
    let unsigned_text = serde_json::to_string(&unsigned).expect("encodes");
    let preimage = preimage(unsigned_text.as_bytes());
    let first = labelled(scene, "invite.mina");
    json!({
        "version": genesis.entry().v,
        "domain": text_of(ENTRY_DOMAIN),
        "domain_separator_hex": "01",
        "unsigned_canonical": unsigned_text,
        "preimage_hex": hex::encode(&preimage),
        "signed_bytes": signed,
        "signature": signature,
        "public_key": URL_SAFE_NO_PAD.encode(genesis.public_key()),
        "author": role_of(&genesis.entry().author),
        "entry_hash": genesis.hash().to_hex(),
        "room_id": genesis.room_id().to_hex(),
        "first_reference": {
            "entry": "invite.mina",
            "prev_hex": first.entry().prev.map(|prev| prev.to_hex()),
            "room_hex": first.entry().room.map(|room| room.to_hex()),
        },
    })
}

/// The bytes a signature covers: `domain ‖ 0x01 ‖ u64be(len) ‖ unsigned` (AD-2811), written
/// out here so the vector is checked by a verifier that shares no code with the signer.
const ENTRY_DOMAIN: &[u8] = b"rustain.room.entry.";

fn preimage(unsigned: &[u8]) -> Vec<u8> {
    let mut out = ENTRY_DOMAIN.to_vec();
    out.push(0x01);
    out.extend_from_slice(&(unsigned.len() as u64).to_be_bytes());
    out.extend_from_slice(unsigned);
    out
}

fn entries_fixture(scene: &[Labeled]) -> Value {
    let entries: Vec<Value> = scene
        .iter()
        .map(|item| {
            let entry = item.entry.entry();
            json!({
                "label": item.label,
                "kind": kind_name(&item.entry),
                "author": item.role,
                "seq": entry.seq,
                "hash": item.entry.hash().to_hex(),
                "bytes": text_of(item.entry.bytes()),
            })
        })
        .collect();
    json!({
        "version": scene[0].entry.entry().v,
        "room_id": scene[0].entry.room_id().to_hex(),
        "entries": entries,
    })
}

fn labels_of(scene: &[Labeled]) -> Vec<(String, EntryHash)> {
    scene
        .iter()
        .map(|item| (item.label.clone(), item.entry.hash()))
        .collect()
}

fn projection_fixture(scene: &[Labeled]) -> Value {
    let entries: Vec<VerifiedEntry> = scene.iter().map(|item| item.entry.clone()).collect();
    let projection = fold(
        &set_from(&entries),
        Profile::for_genesis(1).expect("version 1"),
    );
    summarize(&projection, &labels_of(scene))
}

// ── the frames ────────────────────────────────────────────────────────────────────────────────

struct Spec {
    name: &'static str,
    op: &'static str,
    sender: &'static str,
    receiver: &'static str,
    request: RoomRequest,
}

fn bytes_of(entry: &VerifiedEntry) -> ObjectBytes {
    ObjectBytes::entry(entry.bytes().to_vec()).expect("an entry within its bound")
}

fn acceptance_of(join: &VerifiedEntry) -> ObjectBytes {
    let body = JoinBody::from_value(&join.entry().body, 1).expect("a join body");
    let value = serde_json::to_value::<SignedAcceptance>(body.acceptance).expect("encodes");
    ObjectBytes::statement(serde_json::to_vec(&value).expect("encodes")).expect("a statement")
}

/// One frame of each kind of version 1, and a second of the kinds that have two shapes.
fn specs(scene: &[Labeled]) -> Vec<Spec> {
    let room = scene[0].entry.room_id();
    let genesis = &scene[0].entry;
    let terms = GenesisBody::from_value(&genesis.entry().body, 1)
        .expect("genesis body reads")
        .terms();
    let to = |role: &str, op: RoomOp| RoomRequest {
        version: 1,
        room,
        to: role_peer(role),
        op,
    };
    let invite_joon = labelled(scene, "invite.joon");
    let join_joon = labelled(scene, "join.joon");
    let mina_feed = FeedKey::member(role_peer("mina"), &labelled(scene, "join.mina").hash());
    let heads = sign_heads(
        &role_signer("mina"),
        room,
        vec![HeadRef {
            author: role_peer("mina"),
            membership: *labelled(scene, "join.mina").hash().as_hash(),
            seq: 0,
            entry: labelled(scene, "chat.mina").hash(),
        }],
        BASE_MS + 90_000,
    )
    .expect("heads sign");
    vec![
        Spec {
            name: "room.invite",
            op: "invite",
            sender: "kira",
            receiver: "joon",
            request: to(
                "joon",
                RoomOp::Invite(Box::new(Invite {
                    genesis: bytes_of(genesis),
                    closure: Vec::new(),
                    invite: bytes_of(invite_joon),
                    terms: LinkTerms {
                        name: terms.name.clone(),
                        topic: terms.topic.clone(),
                        budget: terms.budget,
                    },
                    roster: vec![RosterLine {
                        peer: role_peer("kira"),
                        operator_label: "kira".to_owned(),
                        agent_name: "kira-agent".to_owned(),
                    }],
                })),
            ),
        },
        Spec {
            name: "room.invite_void",
            op: "invite_void",
            sender: "kira",
            receiver: "pearl",
            request: to(
                "pearl",
                RoomOp::InviteVoid {
                    invite: labelled(scene, "invite.pearl").hash(),
                    reason: VoidReason::TermsChanged,
                    changed: ChangedTerms {
                        topic: true,
                        ..ChangedTerms::default()
                    },
                },
            ),
        },
        Spec {
            name: "room.answer.accept",
            op: "answer",
            sender: "joon",
            receiver: "kira",
            request: to(
                "kira",
                RoomOp::Answer {
                    invite: invite_joon.hash(),
                    answer: Answer::Accept(acceptance_of(join_joon)),
                },
            ),
        },
        Spec {
            name: "room.answer.decline",
            op: "answer",
            sender: "pearl",
            receiver: "kira",
            request: to(
                "kira",
                RoomOp::Answer {
                    invite: labelled(scene, "invite.pearl").hash(),
                    answer: Answer::Decline(DeclineReason::Declined),
                },
            ),
        },
        Spec {
            name: "room.join_result.joined",
            op: "join_result",
            sender: "kira",
            receiver: "joon",
            request: to(
                "joon",
                RoomOp::JoinResult {
                    invite: invite_joon.hash(),
                    outcome: JoinOutcome::Joined {
                        join: bytes_of(join_joon),
                        closure: vec![bytes_of(invite_joon)],
                    },
                },
            ),
        },
        Spec {
            name: "room.join_result.refused",
            op: "join_result",
            sender: "kira",
            receiver: "pearl",
            request: to(
                "pearl",
                RoomOp::JoinResult {
                    invite: labelled(scene, "invite.pearl").hash(),
                    outcome: JoinOutcome::Refused(JoinRefusal::Expired),
                },
            ),
        },
        Spec {
            name: "room.heads",
            op: "heads",
            sender: "mina",
            receiver: "kira",
            request: to(
                "kira",
                RoomOp::Heads {
                    statement: ObjectBytes::statement(heads.as_bytes().to_vec())
                        .expect("a statement"),
                },
            ),
        },
        Spec {
            name: "room.pull",
            op: "pull",
            sender: "joon",
            receiver: "mina",
            request: to(
                "mina",
                RoomOp::Pull(Pull {
                    feeds: vec![FeedWant {
                        feed: mina_feed,
                        from_seq: 0,
                        locator: vec![labelled(scene, "chat.mina").hash()],
                    }],
                    hashes: vec![labelled(scene, "join.mina").hash()],
                    max_objects: 32,
                    max_bytes: 65_536,
                }),
            ),
        },
        Spec {
            name: "room.entries",
            op: "entries",
            sender: "mina",
            receiver: "joon",
            request: to(
                "joon",
                RoomOp::Entries {
                    entries: vec![
                        bytes_of(genesis),
                        bytes_of(labelled(scene, "invite.mina")),
                        bytes_of(labelled(scene, "join.mina")),
                    ],
                    more: true,
                },
            ),
        },
        Spec {
            name: "room.push",
            op: "push",
            sender: "mina",
            receiver: "kira",
            request: to(
                "kira",
                RoomOp::Push {
                    entries: vec![bytes_of(labelled(scene, "chat.mina"))],
                },
            ),
        },
    ]
}

fn position_json(position: &FeedPosition) -> Value {
    json!({
        "next_sequence": position.next_sequence,
        "prev_hash_hex": hex::encode(&position.prev_hash),
    })
}

fn position_of(value: &Value) -> FeedPosition {
    FeedPosition {
        next_sequence: value["next_sequence"].as_u64().expect("a sequence"),
        prev_hash: hex::decode(value["prev_hash_hex"].as_str().expect("hex")).expect("hex"),
    }
}

fn nonce_of(index: usize) -> [u8; 12] {
    [u8::try_from(index + 1).expect("few frames"); 12]
}

fn outcome_text(outcome: FrameOutcome) -> String {
    match outcome {
        FrameOutcome::Accepted => "accepted".to_owned(),
        FrameOutcome::Refused(class) => format!("refused:{class:?}"),
        FrameOutcome::Unanswered => "unanswered".to_owned(),
    }
}

/// One captured frame: what the sender wrote, and what came back.
#[allow(clippy::too_many_arguments)]
fn frame_record(
    name: &str,
    op: &str,
    sender: &str,
    receiver: &str,
    to_role: &str,
    position: &FeedPosition,
    nonce: [u8; 12],
    envelope: &AgentEnvelope<Value>,
    received_text: Option<String>,
    verdict: &FrameVerdict,
) -> Value {
    let sent = serde_json::to_vec(envelope).expect("the envelope encodes");
    json!({
        "name": name,
        "op": op,
        "direction": format!("{sender} -> {receiver}"),
        "sender": sender,
        "receiver": receiver,
        "to": to_role,
        "position": position_json(position),
        "now_ms": NOW_MS,
        "nonce_hex": hex::encode(nonce),
        "envelope": serde_json::to_value(envelope).expect("the envelope encodes"),
        "sent_sha256": sha256_hex(&sent),
        "body_text": envelope.body.as_str().expect("a room frame body is text"),
        "received_text": received_text,
        "reply": {
            "outcome": outcome_text(verdict.outcome()),
            "answer": verdict.answer(),
        },
    })
}

struct AllowAll;

impl RoomAuthority for AllowAll {
    fn enabled(&self) -> bool {
        true
    }

    fn may_open(&self, _endpoint: &PeerId) -> bool {
        true
    }

    fn authorize(
        &self,
        hop: &rustain::adapters::shared_room::wire::VerifiedHop,
        request: &RoomRequest,
    ) -> Result<RoomPermit, LinkRefusal> {
        Ok(RoomPermit {
            room: request.room,
            peer: hop.signer().clone(),
            scope: PermitScope::Member,
        })
    }
}

/// Keeps the text each decoded frame encodes to: the receiver's side of the bytes.
#[derive(Default)]
struct TextOps {
    texts: parking_lot::Mutex<Vec<String>>,
}

#[async_trait]
impl RoomOps for TextOps {
    async fn handle(&self, _permit: RoomPermit, request: RoomRequest) -> RoomReply {
        self.texts
            .lock()
            .push(request.to_text().expect("a decoded frame encodes again"));
        RoomReply::Accepted
    }
}

struct Receiver {
    transport: Arc<IrohPeerTransport>,
    ops: Arc<TextOps>,
    shutdown: CancellationToken,
    _keep: (
        mpsc::UnboundedReceiver<String>,
        mpsc::UnboundedReceiver<rustain::domain::events::AppEvent>,
        tempfile::TempDir,
    ),
}

async fn receiver(role: &str) -> Receiver {
    let transport = Arc::new(
        IrohPeerTransport::bind(
            signing_key(role_seed(role)).to_bytes(),
            HashMap::new(),
            &RelayMode::Disabled,
        )
        .await
        .expect("bind receiver"),
    );
    let tmp = tempfile::tempdir().expect("tempdir");
    let (handler, delivered, domain) = front_door();
    let ingress = Arc::new(
        IrohPeerIngress::with_now(
            Arc::clone(&transport),
            handler,
            tmp.path().to_path_buf(),
            || NOW_MS,
        )
        .expect("compose ingress"),
    );
    let ops = Arc::new(TextOps::default());
    assert!(ingress.bind_rooms(
        role_peer(role),
        Arc::new(AllowAll),
        Arc::clone(&ops) as Arc<dyn RoomOps>,
    ));
    let shutdown = CancellationToken::new();
    tokio::spawn(Arc::clone(&ingress).run(shutdown.clone()));
    Receiver {
        transport,
        ops,
        shutdown,
        _keep: (delivered, domain, tmp),
    }
}

async fn capture_frames(scene: &[Labeled]) -> Value {
    capture_specs(specs(scene)).await
}

/// Send each of `specs` over real iroh QUIC to a real host and record the frame, the text the
/// receiver decoded and the answer.
async fn capture_specs(specs: Vec<Spec>) -> Value {
    let mut receivers: BTreeMap<&str, Receiver> = BTreeMap::new();
    for spec in &specs {
        if !receivers.contains_key(spec.receiver) {
            receivers.insert(spec.receiver, receiver(spec.receiver).await);
        }
    }
    let addresses: HashMap<PeerId, _> = receivers
        .iter()
        .map(|(role, host)| {
            (
                role_peer(role),
                host.transport.local_address().expect("receiver address"),
            )
        })
        .collect();
    let mut senders: BTreeMap<&str, Arc<IrohPeerTransport>> = BTreeMap::new();
    for spec in &specs {
        if !senders.contains_key(spec.sender) {
            let transport = IrohPeerTransport::bind(
                signing_key(role_seed(spec.sender)).to_bytes(),
                addresses.clone(),
                &RelayMode::Disabled,
            )
            .await
            .expect("bind sender");
            senders.insert(spec.sender, Arc::new(transport));
        }
    }
    let mut positions: HashMap<(&str, &str), FeedPosition> = HashMap::new();
    let mut records = Vec::new();
    for (index, spec) in specs.iter().enumerate() {
        let position = positions
            .get(&(spec.sender, spec.receiver))
            .cloned()
            .unwrap_or_else(FeedPosition::start);
        let nonce = nonce_of(index);
        let envelope = encode_link_with_nonce(
            &role_signer(spec.sender),
            &spec.request,
            &position,
            NOW_MS,
            nonce,
        )
        .expect("the frame encodes");
        let transport = &senders[spec.sender];
        let target = role_peer(spec.receiver);
        transport.dial(&target).await.expect("dial the receiver");
        let verdict = in_time(transport.send_to(&target, envelope.clone()))
            .await
            .expect("the connection carries the frame");
        let received = receivers[spec.receiver].ops.texts.lock().pop();
        if verdict.outcome() == FrameOutcome::Accepted {
            positions.insert((spec.sender, spec.receiver), after(&envelope));
        }
        records.push(frame_record(
            spec.name,
            spec.op,
            spec.sender,
            spec.receiver,
            spec.receiver,
            &position,
            nonce,
            &envelope,
            received,
            &verdict,
        ));
    }
    for host in receivers.values() {
        host.shutdown.cancel();
        host.transport.shutdown().await.expect("shutdown receiver");
    }
    for transport in senders.values() {
        transport.shutdown().await.expect("shutdown sender");
    }
    Value::Array(records)
}

/// One pull from `client` to `to`, whoever that is, and what the real host made of it.
async fn refusal_case(
    client: &mut Client,
    room: RoomId,
    name: &str,
    role: &str,
    to: &PeerId,
    index: usize,
    records: &mut Vec<Value>,
) {
    let position = client.next.clone();
    let nonce = nonce_of(index);
    let request = RoomRequest {
        version: 1,
        room,
        to: to.clone(),
        op: pull_op(),
    };
    let envelope = encode_link_with_nonce(&client.signer, &request, &position, NOW_MS, nonce)
        .expect("the frame encodes");
    let verdict = client.send(envelope.clone()).await;
    records.push(frame_record(
        name,
        "pull",
        role,
        "kira",
        &role_of(to),
        &position,
        nonce,
        &envelope,
        None,
        &verdict,
    ));
}

/// A real room host over a small room; the cases that must stay closed, with what each hears.
async fn capture_refusals() -> Value {
    let server = server(&[role_seed("pat")], true).await;
    let genesis = create_room(&server.data, "refusals", &server.signer, 10);
    let room = genesis.room_id();
    for role in ["mina", "sam"] {
        admit(
            &server.data,
            &genesis,
            &server.signer,
            &role_signer(role),
            role,
        );
    }
    let host = server.id.clone();
    let elsewhere = role_peer("joon");
    let mut mina = Client::connect(role_seed("mina"), &server).await;
    let mut sam = Client::connect(role_seed("sam"), &server).await;
    let mut pat = Client::connect(role_seed("pat"), &server).await;
    let mut zed = Client::connect(role_seed("zed"), &server).await;
    let mut records = Vec::new();

    refusal_case(
        &mut mina,
        room,
        "current_member",
        "mina",
        &host,
        1,
        &mut records,
    )
    .await;
    refusal_case(
        &mut sam,
        room,
        "member_before_removal",
        "sam",
        &host,
        2,
        &mut records,
    )
    .await;
    remove(&server.data, &genesis, &server.signer, &role_peer("sam"));
    refusal_case(&mut sam, room, "removed", "sam", &host, 3, &mut records).await;
    refusal_case(
        &mut pat,
        room,
        "paired_stranger",
        "pat",
        &host,
        4,
        &mut records,
    )
    .await;
    refusal_case(&mut zed, room, "unadmitted", "zed", &host, 5, &mut records).await;
    refusal_case(
        &mut mina,
        room,
        "wrong_destination",
        "mina",
        &elsewhere,
        6,
        &mut records,
    )
    .await;
    server.config.store(Arc::new(AppConfig::default()));
    refusal_case(
        &mut pat,
        room,
        "rooms_off_paired",
        "pat",
        &host,
        7,
        &mut records,
    )
    .await;
    refusal_case(
        &mut zed,
        room,
        "rooms_off_unadmitted",
        "zed",
        &host,
        8,
        &mut records,
    )
    .await;
    server.stop().await;
    Value::Array(records)
}

#[tokio::test]
#[ignore = "a deliberate capture: scripts/capture-room-wire.sh sets RUSTAIN_CAPTURE_ROOM_WIRE"]
async fn capture_room_wire() {
    let out = PathBuf::from(
        std::env::var(CAPTURE_ENV)
            .unwrap_or_else(|_| panic!("set {CAPTURE_ENV} to the output directory")),
    );
    std::fs::create_dir_all(&out).expect("output directory");
    let tmp = tempfile::tempdir().expect("tempdir");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).expect("data directory");
    let scene = build_scene(&data);
    write_json(&out, "manifest.json", &manifest(1));
    write_json(&out, "genesis.json", &genesis_vector(&scene));
    write_json(&out, "entries.json", &entries_fixture(&scene));
    write_json(&out, "projection.json", &projection_fixture(&scene));
    write_json(&out, "frames.json", &in_time(capture_frames(&scene)).await);
    write_json(&out, "refusals.json", &in_time(capture_refusals()).await);
}

// ── the check ─────────────────────────────────────────────────────────────────────────────────

fn check_manifest(dir: &Path) -> u16 {
    let manifest = read_json(dir, "manifest.json");
    let roles = manifest["roles"].as_object().expect("roles");
    assert!(!roles.is_empty());
    for (name, role) in roles {
        let who = role_signer(name);
        assert_eq!(
            role["peer_id"].as_str(),
            Some(who.identity().peer_id.as_str()),
            "role {name}: the seed table and the fixture disagree"
        );
        assert_eq!(
            role["public_key"].as_str(),
            Some(URL_SAFE_NO_PAD.encode(&who.identity().public_key).as_str()),
            "role {name}"
        );
    }
    assert_eq!(
        manifest["normalised"],
        json!([]),
        "nothing is normalised in a fixture"
    );
    u16::try_from(manifest["version"].as_u64().expect("version")).expect("a version")
}

fn check_genesis(dir: &Path, version: u16) {
    let vector = read_json(dir, "genesis.json");
    let signed = vector["signed_bytes"].as_str().expect("signed bytes");
    // A verifier that shares no code with the signer: parse, null the signature, re-serialize
    // with sorted keys, build the preimage from the domain text, check the signature.
    let mut unsigned: Value = serde_json::from_str(signed).expect("JSON");
    let signature = unsigned["sig"].take();
    unsigned["sig"] = Value::Null;
    let unsigned_text = serde_json::to_string(&unsigned).expect("encodes");
    assert_eq!(
        vector["unsigned_canonical"].as_str(),
        Some(unsigned_text.as_str())
    );
    let covered = preimage(unsigned_text.as_bytes());
    assert_eq!(
        vector["preimage_hex"].as_str(),
        Some(hex::encode(&covered).as_str())
    );
    let key: [u8; 32] = URL_SAFE_NO_PAD
        .decode(vector["public_key"].as_str().expect("key"))
        .expect("base64")
        .try_into()
        .expect("32 bytes");
    let sig: [u8; 64] = URL_SAFE_NO_PAD
        .decode(signature.as_str().expect("signature"))
        .expect("base64")
        .try_into()
        .expect("64 bytes");
    ed25519_dalek::VerifyingKey::from_bytes(&key)
        .expect("a key")
        .verify_strict(&covered, &ed25519_dalek::Signature::from_bytes(&sig))
        .expect("the pinned signature covers the pinned preimage");
    assert_eq!(
        vector["room_id"].as_str(),
        Some(sha256_hex(signed.as_bytes()).as_str()),
        "the room ID is the SHA-256 of the signed bytes"
    );
    // And the production reader agrees.
    let genesis = verify_entry(signed.as_bytes()).expect("the genesis verifies today");
    assert_eq!(
        genesis.room_id().to_hex(),
        vector["room_id"].as_str().expect("id")
    );
    assert_eq!(genesis.entry().v, version);
    assert!(genesis.entry().room.is_none() && genesis.entry().membership.is_none());
    let reference = &vector["first_reference"];
    assert_eq!(
        reference["prev_hex"], vector["entry_hash"],
        "the first reference is the genesis"
    );
    assert_eq!(reference["room_hex"], vector["room_id"]);
}

fn check_entries(dir: &Path, version: u16) -> Vec<VerifiedEntry> {
    let fixture = read_json(dir, "entries.json");
    let listed = fixture["entries"].as_array().expect("entries");
    let mut verified = Vec::new();
    let mut kinds = std::collections::BTreeSet::new();
    for item in listed {
        let label = item["label"].as_str().expect("label");
        let bytes = item["bytes"].as_str().expect("bytes");
        let entry = verify_entry(bytes.as_bytes())
            .unwrap_or_else(|error| panic!("{label} no longer verifies: {error}"));
        assert_eq!(
            entry.hash().to_hex(),
            item["hash"].as_str().expect("hash"),
            "{label}"
        );
        assert_eq!(
            sha256_hex(bytes.as_bytes()),
            item["hash"].as_str().expect("hash")
        );
        assert_eq!(
            kind_name(&entry),
            item["kind"].as_str().expect("kind"),
            "{label}"
        );
        assert_eq!(
            role_of(&entry.entry().author),
            item["author"].as_str().expect("author")
        );
        assert_eq!(
            entry.entry().seq,
            item["seq"].as_u64().expect("seq"),
            "{label}"
        );
        assert_eq!(entry.entry().v, version, "{label}");
        assert_eq!(
            entry.room_id().to_hex(),
            fixture["room_id"].as_str().expect("room"),
            "{label}"
        );
        kinds.insert(kind_name(&entry));
        verified.push(entry);
    }
    // Every kind of the profile is in the capture: a kind added to a version without a fixture
    // is an evidence gap, not a silent pass.
    assert_eq!(
        kinds.into_iter().collect::<Vec<_>>(),
        [
            "chat", "genesis", "invite", "join", "leave", "refused", "remove", "terms"
        ],
        "every entry kind of version {version} has a fixture"
    );
    verified
}

fn check_projection(dir: &Path, version: u16, entries: &[VerifiedEntry]) {
    let fixture = read_json(dir, "entries.json");
    let labels: Vec<(String, EntryHash)> = fixture["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .zip(entries)
        .map(|(item, entry)| {
            (
                item["label"].as_str().expect("label").to_owned(),
                entry.hash(),
            )
        })
        .collect();
    let expected = read_json(dir, "projection.json");
    let profile = Profile::for_genesis(version).expect("a profile");
    let in_order = summarize(&fold(&set_from(entries), profile), &labels);
    assert_eq!(
        in_order, expected,
        "the entries fold to the pinned projection"
    );
    // The fold does not depend on the order entries arrive in: the genesis opens the set, the
    // rest come reversed, rotated, and interleaved from both ends.
    let rest = &entries[1..];
    let mut orders: Vec<Vec<VerifiedEntry>> = Vec::new();
    orders.push(rest.iter().rev().cloned().collect());
    for shift in [1, 3, 7] {
        let mut rotated = rest.to_vec();
        rotated.rotate_left(shift % rest.len());
        orders.push(rotated);
    }
    let mut zigzag = Vec::new();
    let (mut low, mut high) = (0, rest.len());
    while low < high {
        zigzag.push(rest[low].clone());
        low += 1;
        if low < high {
            high -= 1;
            zigzag.push(rest[high].clone());
        }
    }
    orders.push(zigzag);
    for order in orders {
        let mut all = vec![entries[0].clone()];
        all.extend(order);
        let again = summarize(&fold(&set_from(&all), profile), &labels);
        assert_eq!(again, expected, "an arrival order changed the projection");
    }
}

fn check_frames(dir: &Path, file: &str) -> usize {
    let frames = read_json(dir, file);
    let frames = frames.as_array().expect("a list of frames");
    for frame in frames {
        let name = frame["name"].as_str().expect("name");
        let sender = frame["sender"].as_str().expect("sender");
        let receiver = frame["receiver"].as_str().expect("receiver");
        let to = frame["to"].as_str().expect("to");
        let envelope: AgentEnvelope<Value> =
            serde_json::from_value(frame["envelope"].clone()).expect("an envelope");
        let sent = serde_json::to_vec(&envelope).expect("encodes");
        assert_eq!(
            sha256_hex(&sent),
            frame["sent_sha256"].as_str().expect("digest"),
            "{name}"
        );
        let now = frame["now_ms"].as_i64().expect("now");
        verify_envelope(&envelope, now, None)
            .unwrap_or_else(|error| panic!("{name}: the signature no longer verifies: {error}"));
        let body = frame["body_text"].as_str().expect("body");
        assert_eq!(envelope.body.as_str(), Some(body), "{name}");
        assert_eq!(
            frame["direction"].as_str(),
            Some(format!("{sender} -> {receiver}").as_str())
        );
        assert_eq!(
            role_of(&envelope.signer.peer_id),
            sender,
            "{name}: signed by the sender"
        );

        // Decoded for the host the frame names, it encodes to the text the sender wrote.
        assert_eq!(envelope.header.kind, MessageKind::Room, "{name}");
        let request = decode_link_text(body, &role_peer(to))
            .unwrap_or_else(|error| panic!("{name} no longer decodes: {error}"));
        assert_eq!(
            request.to_text().expect("encodes"),
            body,
            "{name}: re-encoded text"
        );
        if let Some(received) = frame["received_text"].as_str() {
            assert_eq!(received, body, "{name}: the receiver saw the sender's text");
        }
        // Sent to any other host it is refused as not for it.
        if to != receiver {
            assert_eq!(
                decode_link_text(body, &role_peer(receiver)),
                Err(LinkError::WrongDestination),
                "{name}"
            );
        }
        // Signed again from the same inputs it is the same frame, byte for byte.
        let nonce: [u8; 12] = hex::decode(frame["nonce_hex"].as_str().expect("nonce"))
            .expect("hex")
            .try_into()
            .expect("12 bytes");
        let again = encode_link_with_nonce(
            &role_signer(sender),
            &request,
            &position_of(&frame["position"]),
            now,
            nonce,
        )
        .expect("encodes");
        assert_eq!(
            serde_json::to_vec(&again).expect("encodes"),
            sent,
            "{name}: today's encoder writes different bytes"
        );
    }
    frames.len()
}

#[test]
fn room_wire_fixtures_hold() {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(fixtures_root())
        .expect("tests/fixtures/room_wire exists: capture it with scripts/capture-room-wire.sh")
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with('v'))
        })
        .collect();
    dirs.sort();
    assert!(!dirs.is_empty(), "version 1 is captured");
    for dir in dirs {
        let version = check_manifest(&dir);
        assert_eq!(
            dir.file_name().and_then(|name| name.to_str()),
            Some(format!("v{version}").as_str())
        );
        check_genesis(&dir, version);
        let entries = check_entries(&dir, version);
        check_projection(&dir, version, &entries);
        let frames = check_frames(&dir, "frames.json");
        assert!(frames >= 10, "every frame kind is captured");
        let kinds: std::collections::BTreeSet<String> = read_json(&dir, "frames.json")
            .as_array()
            .expect("frames")
            .iter()
            .map(|frame| frame["op"].as_str().expect("op").to_owned())
            .collect();
        assert_eq!(
            kinds.into_iter().collect::<Vec<_>>(),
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
            "every frame kind of version {version} has a fixture"
        );
        let refusals = check_frames(&dir, "refusals.json");
        assert!(refusals >= 8, "every refusal case is captured");
    }
}

// The room after its creator (Story 28.8) is captured in a directory of its own.
#[path = "room_wire_outlives.rs"]
mod outlives_capture;

// The work of the room (Story 28.3) is captured in a directory of its own.
#[path = "room_wire_items.rs"]
mod items_capture;

// Bundles, conflicts and decisions (Story 28.4) are captured in a directory of their own.
#[path = "room_wire_decide.rs"]
mod decide_capture;

// The approvals that stay home (Story 28.5) are captured in a directory of their own.
#[path = "room_wire_approval.rs"]
mod approval_capture;

// Spend and stop (Story 28.6).
#[path = "room_wire_spend.rs"]
mod spend_capture;
