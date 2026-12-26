//! Story 28.8, A9: the room after its creator (profile version 3) and the talking room that
//! outlives its creator (version 4), captured once and pinned.
//!
//! `tests/fixtures/room_wire/outlives-v3/` and `merged-v4/` are the counterparts of `v1/` in
//! directories of their own: the guard of `v<N>/` expects the six files of a captured version 1
//! and its eight frame kinds. Each holds, from fixed seeds and a fixed clock:
//!
//! - `manifest.json`, `genesis.json`, `entries.json`: as in `v1/`, for a room with an
//!   appointment, a delegated invite and join, a delegated removal, a withdrawal, a second
//!   appointment, a succession and an archive (version 4 adds a named mediator, a message that
//!   names a member, the wake evidence of that member's host, the summary of the mediator the
//!   creator named, and the new creator naming herself);
//! - `projection.json`: what those entries fold to, with the role of each member and the phase
//!   (and, with talk, the mediator and the summaries);
//! - `orders.json`: the two pairs that race (a withdrawal against the removal its co-operator
//!   made, an archive against a post), each folded in both arrival orders to one projection;
//! - `frames.json`: the frames these profiles add or use differently, sent over real iroh QUIC
//!   with what the receiver decoded.
//!
//! The capture is a deliberate act (`scripts/capture-room-wire-outlives.sh`); the ordinary tests
//! `outlives_wire_fixtures_hold` and `merged_wire_fixtures_hold` read the directories and prove
//! today's code decodes, re-encodes and folds what is there to the same bytes and the same
//! projections.

use rustain::adapters::shared_room::{
    ArchiveBody, ChatBodyV2, CoopBody, MediatorBody, Phase, Role, SuccessionBody, SummaryBody,
    WakeBody, WakeClass,
};

use super::*;

/// One captured profile: its directory and its room protocol version.
#[derive(Clone, Copy)]
struct Edition {
    dir: &'static str,
    version: u16,
}

/// The room that outlives its creator.
const OUTLIVES: Edition = Edition {
    dir: "outlives-v3",
    version: 3,
};
/// The talking room that outlives its creator: both stories' kinds in one room.
const MERGED: Edition = Edition {
    dir: "merged-v4",
    version: 4,
};

pub(super) fn descriptor_at(role: &str, version: u16) -> MemberDescriptor {
    MemberDescriptor {
        supported_versions: vec![1, version],
        ..descriptor(role)
    }
}

pub(super) fn create_at(
    data: &Path,
    session: &str,
    creator: &AgentSigner,
    version: u16,
) -> VerifiedEntry {
    let body = GenesisBody {
        name: "Docs room".to_owned(),
        topic: "ship the docs".to_owned(),
        budget: Budget {
            tokens: Some(100_000),
            cost_micros: None,
        },
        creator: descriptor_at("kira", version),
    }
    .to_value()
    .expect("genesis body");
    let signed = sign_entry(
        creator,
        UnsignedEntry {
            v: version,
            room: None,
            author: creator.identity().peer_id.clone(),
            membership: None,
            seq: 0,
            prev: None,
            deps: Vec::new(),
            actor: Actor::Operator,
            at_ms: BASE_MS,
            kind: Kind::Genesis,
            body,
        },
    )
    .expect("genesis signs");
    let genesis = verify_entry(signed.as_bytes()).expect("genesis verifies");
    RoomStore::create(data, session, &genesis).expect("room is created");
    genesis
}

pub(super) fn put_as(
    store: &mut RoomStore,
    who: &'static str,
    label: &str,
    at_ms: u64,
    actor: Actor,
    kind: Kind,
    body: Value,
) -> Labeled {
    let entry = store
        .append_local(
            &role_signer(who),
            Draft {
                actor,
                at_ms,
                kind,
                body,
            },
        )
        .unwrap_or_else(|error| panic!("{label}: {error}"));
    Labeled {
        label: label.to_owned(),
        role: who,
        entry,
    }
}

pub(super) fn put(
    store: &mut RoomStore,
    who: &'static str,
    label: &str,
    at_ms: u64,
    kind: Kind,
    body: Value,
) -> Labeled {
    put_as(store, who, label, at_ms, Actor::Operator, kind, body)
}

fn coop_body(role: &str) -> Value {
    CoopBody {
        member: role_peer(role),
    }
    .to_value()
    .expect("co-operator body")
}

/// An operator's chat in a room of `version`: with addressing it carries the members it names.
fn chat_body_with(version: u16, words: &str, mut names: Vec<PeerId>) -> Value {
    names.sort();
    if version >= 4 {
        ChatBodyV2 {
            text: words.to_owned(),
            names,
            reply_to: None,
        }
        .to_value()
    } else {
        ChatBody {
            text: words.to_owned(),
        }
        .to_value()
    }
    .expect("chat body")
}

fn chat_body_at(version: u16, words: &str) -> Value {
    chat_body_with(version, words, Vec::new())
}

/// The scene being written: the real store, one entry a second, what was written so far.
struct Scene {
    store: RoomStore,
    terms: rustain::adapters::shared_room::Terms,
    version: u16,
    tick: u64,
    out: Vec<Labeled>,
}

impl Scene {
    fn at(&mut self) -> u64 {
        self.tick += 1;
        BASE_MS + self.tick * 1_000
    }

    fn write(&mut self, who: &'static str, label: &str, actor: Actor, kind: Kind, body: Value) {
        let at_ms = self.at();
        let entry = put_as(&mut self.store, who, label, at_ms, actor, kind, body);
        self.out.push(entry);
    }

    fn hash(&self, label: &str) -> EntryHash {
        labelled(&self.out, label).hash()
    }

    /// `inviter` invites `role` and appends the join the invitee's acceptance asks for.
    fn admit(&mut self, inviter: &'static str, role: &'static str, label: &str) {
        let member = role_signer(role);
        self.write(
            inviter,
            &format!("invite.{label}"),
            Actor::Operator,
            Kind::Invite,
            InviteBody {
                invitee: member.identity().peer_id.clone(),
                invitee_key: URL_SAFE_NO_PAD.encode(&member.identity().public_key),
                invitee_relay: None,
                terms_digest: self.terms.digest(),
                issued_ms: BASE_MS,
            }
            .to_value()
            .expect("invite body"),
        );
        let acceptance = sign_acceptance(
            &member,
            self.version,
            UnsignedAcceptance {
                invite: self.hash(&format!("invite.{label}")),
                terms_digest: self.terms.digest(),
                descriptor: descriptor_at(role, self.version),
            },
        )
        .expect("acceptance signs");
        self.write(
            inviter,
            &format!("join.{label}"),
            Actor::Operator,
            Kind::Join,
            JoinBody { acceptance }.to_value().expect("join body"),
        );
    }

    /// Whether the room's profile has addressing.
    fn talks(&self) -> bool {
        self.version >= 4
    }

    fn chat(&mut self, who: &'static str, label: &str, words: &str, names: &[&str]) {
        let names: Vec<PeerId> = names.iter().map(|name| role_peer(name)).collect();
        let body = chat_body_with(self.version, words, names);
        self.write(who, label, Actor::Operator, Kind::Chat, body);
    }
}

/// Kira's room; Mina, Joon and Sam join; Kira appoints Mina; Mina invites Pearl and admits her
/// and removes Sam; Kira withdraws Mina and appoints her again; Kira leaves for Mina; Mina
/// archives the room. In a room that talks, Kira also names Joon the mediator, Joon names Mina
/// in a message, Mina's agent writes the evidence of its wake, and after the succession the
/// mediator Kira named summarises and the new creator names herself. Entries are written
/// through the real store, one second apart.
fn build_scene(data: &Path, version: u16) -> Vec<Labeled> {
    let kira = role_signer("kira");
    let genesis = create_at(data, "scene", &kira, version);
    let terms = GenesisBody::from_value(&genesis.entry().body, version)
        .expect("genesis body reads")
        .terms();
    let store = open(data, &genesis);
    let mut scene = Scene {
        store,
        terms,
        version,
        tick: 0,
        out: vec![Labeled {
            label: "genesis".to_owned(),
            role: "kira",
            entry: genesis,
        }],
    };
    for role in ["mina", "joon", "sam"] {
        scene.admit("kira", role, role);
    }
    scene.write(
        "kira",
        "appoint.mina",
        Actor::Operator,
        Kind::CoopAppoint,
        coop_body("mina"),
    );
    scene.admit("mina", "pearl", "pearl");
    scene.chat("joon", "chat.joon", "reading it now", &[]);
    scene.write(
        "mina",
        "remove.sam",
        Actor::Operator,
        Kind::Remove,
        RemoveBody {
            target: role_peer("sam"),
        }
        .to_value()
        .expect("remove body"),
    );
    scene.write(
        "kira",
        "withdraw.mina",
        Actor::Operator,
        Kind::CoopWithdraw,
        coop_body("mina"),
    );
    scene.write(
        "kira",
        "appoint.mina.again",
        Actor::Operator,
        Kind::CoopAppoint,
        coop_body("mina"),
    );
    if scene.talks() {
        scene.write(
            "kira",
            "mediator.joon",
            Actor::Operator,
            Kind::Mediator,
            MediatorBody {
                member: role_peer("joon"),
            }
            .to_value()
            .expect("mediator body"),
        );
        scene.chat("joon", "chat.names.mina", "@mina is it green?", &["mina"]);
        let naming = scene.hash("chat.names.mina");
        scene.write(
            "mina",
            "wake.mina",
            Actor::Agent,
            Kind::Wake,
            WakeBody {
                naming,
                class: WakeClass::Admitted,
                reason: None,
            }
            .to_value()
            .expect("wake body"),
        );
    }
    scene.write(
        "kira",
        "succession.mina",
        Actor::Operator,
        Kind::Succession,
        SuccessionBody {
            successor: role_peer("mina"),
        }
        .to_value()
        .expect("succession body"),
    );
    if scene.talks() {
        scene.write(
            "joon",
            "summary.joon",
            Actor::Agent,
            Kind::Summary,
            SummaryBody {
                text: "green, ship it".to_owned(),
                covers: Vec::new(),
            }
            .to_value()
            .expect("summary body"),
        );
        scene.write(
            "mina",
            "mediator.mina",
            Actor::Operator,
            Kind::Mediator,
            MediatorBody {
                member: role_peer("mina"),
            }
            .to_value()
            .expect("mediator body"),
        );
    }
    scene.write(
        "mina",
        "archive",
        Actor::Operator,
        Kind::Archive,
        ArchiveBody::default().to_value().expect("archive body"),
    );
    scene.out
}

// ── the two races, each folded in both arrival orders ─────────────────────────────────────────

/// A second copy of the room that holds `entries` (the genesis first) and nothing else.
pub(super) fn replica(data: &Path, session: &str, entries: &[VerifiedEntry]) -> RoomStore {
    std::fs::create_dir_all(data).expect("a directory for the replica");
    RoomStore::create(data, session, &entries[0]).expect("a replica is created");
    let mut store = open(data, &entries[0]);
    for entry in &entries[1..] {
        store
            .ingest(entry.clone())
            .unwrap_or_else(|error| panic!("the replica takes the prefix: {error}"));
    }
    store
}

pub(super) struct Race {
    pub(super) name: &'static str,
    pub(super) prefix: Vec<Labeled>,
    pub(super) first: Labeled,
    pub(super) second: Labeled,
}

fn races(scene: &[Labeled], base: &Path) -> Vec<Race> {
    let at = |label: &str| {
        scene
            .iter()
            .position(|item| item.label == label)
            .unwrap_or_else(|| panic!("the scene has no {label}"))
    };
    let upto = |label: &str| -> Vec<Labeled> {
        scene[..=at(label)]
            .iter()
            .map(|item| Labeled {
                label: item.label.clone(),
                role: item.role,
                entry: item.entry.clone(),
            })
            .collect()
    };
    let entries = |items: &[Labeled]| -> Vec<VerifiedEntry> {
        items.iter().map(|i| i.entry.clone()).collect()
    };
    let mut out = Vec::new();

    // Kira withdraws Mina while Mina, who has not heard, removes Joon.
    let prefix = upto("appoint.mina");
    let mut kira_copy = replica(&base.join("race1-kira"), "race1-kira", &entries(&prefix));
    let mut mina_copy = replica(&base.join("race1-mina"), "race1-mina", &entries(&prefix));
    let withdraw = put(
        &mut kira_copy,
        "kira",
        "withdraw.mina",
        BASE_MS + 100_000,
        Kind::CoopWithdraw,
        coop_body("mina"),
    );
    let removal = put(
        &mut mina_copy,
        "mina",
        "remove.joon",
        BASE_MS + 100_000,
        Kind::Remove,
        RemoveBody {
            target: role_peer("joon"),
        }
        .to_value()
        .expect("remove body"),
    );
    out.push(Race {
        name: "withdrawal_against_removal",
        prefix,
        first: withdraw,
        second: removal,
    });

    // Kira archives the room while Joon, who has not heard, posts.
    let prefix = upto("join.sam");
    let mut kira_copy = replica(&base.join("race2-kira"), "race2-kira", &entries(&prefix));
    let mut joon_copy = replica(&base.join("race2-joon"), "race2-joon", &entries(&prefix));
    let archive = put(
        &mut kira_copy,
        "kira",
        "archive",
        BASE_MS + 100_000,
        Kind::Archive,
        ArchiveBody::default().to_value().expect("archive body"),
    );
    let chat = put(
        &mut joon_copy,
        "joon",
        "chat.joon.unaware",
        BASE_MS + 100_000,
        Kind::Chat,
        chat_body_at(scene[0].entry.entry().v, "I have not heard"),
    );
    out.push(Race {
        name: "archive_against_post",
        prefix,
        first: archive,
        second: chat,
    });
    out
}

fn role_word(role: Option<Role>) -> &'static str {
    match role {
        Some(Role::Creator) => "creator",
        Some(Role::CoOperator) => "co_operator",
        Some(Role::Member) => "member",
        None => "none",
    }
}

fn phase_word(phase: Phase) -> &'static str {
    match phase {
        Phase::Active => "active",
        Phase::Archived { .. } => "archived",
        Phase::Ended => "ended",
    }
}

/// The version 1 summary, and what the room after its creator adds: who holds which role, the
/// phase, and the removals the fold gave back.
pub(super) fn summary3(projection: &Projection, labels: &[(String, EntryHash)]) -> Value {
    let mut value = summarize(projection, labels);
    let roles: BTreeMap<String, &'static str> = projection
        .members()
        .iter()
        .map(|member| {
            (
                role_of(&member.peer),
                role_word(projection.role_of(&member.peer)),
            )
        })
        .collect();
    value["roles"] = json!(roles);
    value["phase"] = json!(phase_word(projection.phase()));
    if Profile::for_genesis(projection.version()).is_ok_and(|profile| profile.has(Kind::Mediator)) {
        value["mediator"] = json!(role_of(projection.mediator()));
        value["summaries"] = json!(
            projection
                .summaries()
                .iter()
                .map(|summary| json!({
                    "author": role_of(&summary.author),
                    "text": summary.text,
                }))
                .collect::<Vec<_>>()
        );
    }
    value["restorations"] = json!(
        projection
            .restorations()
            .iter()
            .map(|restored| json!({
                "member": role_of(&restored.member),
                "removed_by": role_of(&restored.removed_by),
            }))
            .collect::<Vec<_>>()
    );
    value
}

pub(super) fn fold_at(version: u16, entries: &[VerifiedEntry]) -> Projection {
    fold(
        &set_from(entries),
        Profile::for_genesis(version).expect("an implemented version"),
    )
}

fn orders_fixture(version: u16, races: &[Race]) -> Value {
    let list: Vec<Value> = races
        .iter()
        .map(|race| {
            let mut labels = labels_of(&race.prefix);
            labels.push((race.first.label.clone(), race.first.entry.hash()));
            labels.push((race.second.label.clone(), race.second.entry.hash()));
            let prefix: Vec<VerifiedEntry> =
                race.prefix.iter().map(|item| item.entry.clone()).collect();
            let arrive = |order: [&Labeled; 2]| {
                let mut all = prefix.clone();
                all.extend(order.iter().map(|item| item.entry.clone()));
                summary3(&fold_at(version, &all), &labels)
            };
            let one = arrive([&race.first, &race.second]);
            let other = arrive([&race.second, &race.first]);
            assert_eq!(
                one, other,
                "{}: the arrival order changed the fold",
                race.name
            );
            let describe = |item: &Labeled| {
                json!({
                    "label": item.label,
                    "kind": kind_name(&item.entry),
                    "author": item.role,
                    "hash": item.entry.hash().to_hex(),
                    "bytes": text_of(item.entry.bytes()),
                })
            };
            json!({
                "name": race.name,
                "prefix": race.prefix.iter().map(|item| item.label.clone()).collect::<Vec<_>>(),
                "concurrent": [describe(&race.first), describe(&race.second)],
                "orders": [
                    [race.first.label.clone(), race.second.label.clone()],
                    [race.second.label.clone(), race.first.label.clone()],
                ],
                "projection": one,
            })
        })
        .collect();
    json!({ "races": list })
}

// ── the frames ────────────────────────────────────────────────────────────────────────────────

fn specs(version: u16, scene: &[Labeled]) -> Vec<Spec> {
    let room = scene[0].entry.room_id();
    let genesis = &scene[0].entry;
    let terms = GenesisBody::from_value(&genesis.entry().body, version)
        .expect("genesis body reads")
        .terms();
    let to = |role: &str, op: RoomOp| RoomRequest {
        version,
        room,
        to: role_peer(role),
        op,
    };
    let push = |label: &str| RoomOp::Push {
        entries: vec![bytes_of(labelled(scene, label))],
    };
    let mut list = vec![
        Spec {
            name: "room.push.appoint",
            op: "push",
            sender: "kira",
            receiver: "mina",
            request: to("mina", push("appoint.mina")),
        },
        Spec {
            name: "room.invite.delegated",
            op: "invite",
            sender: "mina",
            receiver: "pearl",
            request: to(
                "pearl",
                RoomOp::Invite(Box::new(Invite {
                    genesis: bytes_of(genesis),
                    closure: vec![bytes_of(labelled(scene, "appoint.mina"))],
                    invite: bytes_of(labelled(scene, "invite.pearl")),
                    terms: LinkTerms {
                        name: terms.name.clone(),
                        topic: terms.topic.clone(),
                        budget: terms.budget,
                    },
                    roster: vec![RosterLine {
                        peer: role_peer("mina"),
                        operator_label: "mina".to_owned(),
                        agent_name: "mina-agent".to_owned(),
                    }],
                })),
            ),
        },
        Spec {
            name: "room.push.remove.delegated",
            op: "push",
            sender: "mina",
            receiver: "sam",
            request: to("sam", push("remove.sam")),
        },
        Spec {
            name: "room.push.withdraw",
            op: "push",
            sender: "kira",
            receiver: "mina",
            request: to("mina", push("withdraw.mina")),
        },
        Spec {
            name: "room.push.succession",
            op: "push",
            sender: "kira",
            receiver: "joon",
            request: to("joon", push("succession.mina")),
        },
        Spec {
            name: "room.push.archive",
            op: "push",
            sender: "mina",
            receiver: "joon",
            request: to("joon", push("archive")),
        },
        Spec {
            name: "room.invite_void.archived",
            op: "invite_void",
            sender: "mina",
            receiver: "pearl",
            request: to(
                "pearl",
                RoomOp::InviteVoid {
                    invite: labelled(scene, "invite.pearl").hash(),
                    reason: VoidReason::Archived,
                    changed: ChangedTerms::default(),
                },
            ),
        },
        Spec {
            name: "room.invite_void.ended",
            op: "invite_void",
            sender: "mina",
            receiver: "pearl",
            request: to(
                "pearl",
                RoomOp::InviteVoid {
                    invite: labelled(scene, "invite.pearl").hash(),
                    reason: VoidReason::Ended,
                    changed: ChangedTerms::default(),
                },
            ),
        },
    ];
    if version >= 4 {
        list.extend([
            Spec {
                name: "room.push.mediator",
                op: "push",
                sender: "kira",
                receiver: "mina",
                request: to("mina", push("mediator.joon")),
            },
            Spec {
                name: "room.push.summary",
                op: "push",
                sender: "joon",
                receiver: "mina",
                request: to("mina", push("summary.joon")),
            },
            Spec {
                name: "room.push.wake",
                op: "push",
                sender: "mina",
                receiver: "joon",
                request: to("joon", push("wake.mina")),
            },
        ]);
    }
    list
}

/// Every spec sent over real iroh QUIC to a receiver bound for the room, in order.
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

fn manifest_of(ed: Edition) -> Value {
    let mut value = manifest(ed.version);
    value["what"] = json!(match ed.version {
        3 => "room protocol capture of the room after its creator (Story 28.8, A9)",
        _ => "room protocol capture of the talking room that outlives its creator",
    });
    value["files"] = json!([
        "genesis.json",
        "entries.json",
        "projection.json",
        "orders.json",
        "frames.json"
    ]);
    value
}

fn projection_of_scene(version: u16, scene: &[Labeled]) -> Value {
    let entries: Vec<VerifiedEntry> = scene.iter().map(|item| item.entry.clone()).collect();
    summary3(&fold_at(version, &entries), &labels_of(scene))
}

async fn capture(ed: Edition) {
    let out = PathBuf::from(
        std::env::var(CAPTURE_ENV)
            .unwrap_or_else(|_| panic!("set {CAPTURE_ENV} to the output directory")),
    );
    std::fs::create_dir_all(&out).expect("output directory");
    let tmp = tempfile::tempdir().expect("tempdir");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).expect("data directory");
    let scene = build_scene(&data, ed.version);
    let races = races(&scene, tmp.path());
    write_json(&out, "manifest.json", &manifest_of(ed));
    write_json(&out, "genesis.json", &genesis_vector(&scene));
    write_json(&out, "entries.json", &entries_fixture(&scene));
    write_json(
        &out,
        "projection.json",
        &projection_of_scene(ed.version, &scene),
    );
    write_json(&out, "orders.json", &orders_fixture(ed.version, &races));
    write_json(
        &out,
        "frames.json",
        &in_time(capture_specs(specs(ed.version, &scene))).await,
    );
}

#[tokio::test]
#[ignore = "a deliberate capture: scripts/capture-room-wire-outlives.sh sets RUSTAIN_CAPTURE_ROOM_WIRE"]
async fn capture_outlives_wire() {
    capture(OUTLIVES).await;
}

#[tokio::test]
#[ignore = "a deliberate capture: scripts/capture-room-wire-outlives.sh sets RUSTAIN_CAPTURE_ROOM_WIRE"]
async fn capture_merged_wire() {
    capture(MERGED).await;
}

// ── the check ─────────────────────────────────────────────────────────────────────────────────

/// Every kind of the profile is in the scene, and every entry verifies to the pinned bytes.
fn check_entries3(dir: &Path, ed: Edition) -> Vec<VerifiedEntry> {
    let fixture = read_json(dir, "entries.json");
    let mut kinds = std::collections::BTreeSet::new();
    let mut verified = Vec::new();
    for item in fixture["entries"].as_array().expect("entries") {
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
            kind_name(&entry),
            item["kind"].as_str().expect("kind"),
            "{label}"
        );
        assert_eq!(
            role_of(&entry.entry().author),
            item["author"].as_str().expect("a")
        );
        assert_eq!(entry.entry().v, ed.version, "{label}");
        kinds.insert(kind_name(&entry));
        verified.push(entry);
    }
    let mut expected = vec![
        "archive",
        "chat",
        "coopappoint",
        "coopwithdraw",
        "genesis",
        "invite",
        "join",
        "remove",
        "succession",
    ];
    if ed.version >= 4 {
        expected.extend(["mediator", "summary", "wake"]);
        expected.sort_unstable();
    }
    assert_eq!(
        kinds.into_iter().collect::<Vec<_>>(),
        expected,
        "every entry kind of version {} has a fixture",
        ed.version
    );
    verified
}

fn check_orders(dir: &Path, version: u16) {
    let fixture = read_json(dir, "orders.json");
    let races = fixture["races"].as_array().expect("races");
    assert_eq!(races.len(), 2, "both races are captured");
    for race in races {
        let name = race["name"].as_str().expect("name");
        let mut verified = Vec::new();
        let mut labels = Vec::new();
        let first = read_json(dir, "entries.json");
        let prefix = race["prefix"].as_array().expect("prefix");
        for label in prefix {
            let label = label.as_str().expect("a label");
            let item = first["entries"]
                .as_array()
                .expect("entries")
                .iter()
                .find(|item| item["label"] == label)
                .unwrap_or_else(|| panic!("{name}: the scene has no {label}"));
            let entry =
                verify_entry(item["bytes"].as_str().expect("bytes").as_bytes()).expect("verifies");
            labels.push((label.to_owned(), entry.hash()));
            verified.push(entry);
        }
        let mut concurrent = Vec::new();
        for item in race["concurrent"].as_array().expect("concurrent") {
            let entry = verify_entry(item["bytes"].as_str().expect("bytes").as_bytes())
                .unwrap_or_else(|error| panic!("{name}: an entry no longer verifies: {error}"));
            assert_eq!(entry.hash().to_hex(), item["hash"].as_str().expect("hash"));
            labels.push((
                item["label"].as_str().expect("label").to_owned(),
                entry.hash(),
            ));
            concurrent.push(entry);
        }
        for order in [[0, 1], [1, 0]] {
            let mut all = verified.clone();
            all.extend(order.iter().map(|at| concurrent[*at].clone()));
            assert_eq!(
                summary3(&fold_at(version, &all), &labels),
                race["projection"],
                "{name}: arrival order {order:?} folds to the pinned projection"
            );
        }
    }
}

fn check_projection3(dir: &Path, version: u16, entries: &[VerifiedEntry]) {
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
    assert_eq!(
        summary3(&fold_at(version, entries), &labels),
        expected,
        "the entries fold to the pinned projection"
    );
    assert_eq!(expected["phase"], "archived");
    assert_eq!(expected["creator"], "mina", "the successor holds the room");
    let mut reversed = vec![entries[0].clone()];
    reversed.extend(entries[1..].iter().rev().cloned());
    assert_eq!(
        summary3(&fold_at(version, &reversed), &labels),
        expected,
        "the arrival order changed the projection"
    );
}

fn hold(ed: Edition, frames: &[&str]) {
    let dir = fixtures_root().join(ed.dir);
    let version = check_manifest(&dir);
    assert_eq!(version, ed.version);
    check_genesis(&dir, version);
    let entries = check_entries3(&dir, ed);
    check_projection3(&dir, version, &entries);
    check_orders(&dir, version);
    assert_eq!(
        check_frames(&dir, "frames.json"),
        frames.len(),
        "every frame is captured"
    );
    let names: Vec<String> = read_json(&dir, "frames.json")
        .as_array()
        .expect("frames")
        .iter()
        .map(|frame| frame["name"].as_str().expect("name").to_owned())
        .collect();
    assert_eq!(names, frames);
}

#[test]
fn outlives_wire_fixtures_hold() {
    hold(
        OUTLIVES,
        &[
            "room.push.appoint",
            "room.invite.delegated",
            "room.push.remove.delegated",
            "room.push.withdraw",
            "room.push.succession",
            "room.push.archive",
            "room.invite_void.archived",
            "room.invite_void.ended",
        ],
    );
}

#[test]
fn merged_wire_fixtures_hold() {
    hold(
        MERGED,
        &[
            "room.push.appoint",
            "room.invite.delegated",
            "room.push.remove.delegated",
            "room.push.withdraw",
            "room.push.succession",
            "room.push.archive",
            "room.invite_void.archived",
            "room.invite_void.ended",
            "room.push.mediator",
            "room.push.summary",
            "room.push.wake",
        ],
    );
}
