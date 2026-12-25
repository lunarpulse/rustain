//! Story 28.8, A9: the room after its creator (profile version 3), captured once and pinned.
//!
//! `tests/fixtures/room_wire/outlives-v3/` is the version 3 counterpart of `v1/`, in a directory
//! of its own: the guard of `v<N>/` expects the six files of a captured version 1 and its
//! eight frame kinds. It holds, from fixed seeds and a fixed clock:
//!
//! - `manifest.json`, `genesis.json`, `entries.json`: as in `v1/`, for a room of version 3 with
//!   an appointment, a delegated invite and join, a delegated removal, a withdrawal, a second
//!   appointment, a succession and an archive;
//! - `projection.json`: what those entries fold to, with the role of each member and the phase;
//! - `orders.json`: the two pairs that race (a withdrawal against the removal its co-operator
//!   made, an archive against a post), each folded in both arrival orders to one projection;
//! - `frames.json`: the frames this profile adds or uses differently (the hand-over of an
//!   appointment, a withdrawal, a delegated removal, a succession and an archive, a delegated
//!   invite, and the invite voids), sent over real iroh QUIC with what the receiver decoded.
//!
//! The capture is a deliberate act (`scripts/capture-room-wire-outlives.sh`); the ordinary test
//! `outlives_wire_fixtures_hold` reads the directory and proves today's code decodes,
//! re-encodes and folds what is there to the same bytes and the same projections.

use rustain::adapters::shared_room::{ArchiveBody, CoopBody, Phase, Role, SuccessionBody};

use super::*;

const DIR: &str = "outlives-v3";
const V3: u16 = 3;

fn dir_of(root: &Path) -> PathBuf {
    root.join(DIR)
}

fn descriptor3(role: &str) -> MemberDescriptor {
    MemberDescriptor {
        supported_versions: vec![1, V3],
        ..descriptor(role)
    }
}

fn create3(data: &Path, session: &str, creator: &AgentSigner) -> VerifiedEntry {
    let body = GenesisBody {
        name: "Docs room".to_owned(),
        topic: "ship the docs".to_owned(),
        budget: Budget {
            tokens: Some(100_000),
            cost_micros: None,
        },
        creator: descriptor3("kira"),
    }
    .to_value()
    .expect("genesis body");
    let signed = sign_entry(
        creator,
        UnsignedEntry {
            v: V3,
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

fn put(
    store: &mut RoomStore,
    who: &'static str,
    label: &str,
    at_ms: u64,
    kind: Kind,
    body: Value,
) -> Labeled {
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
        label: label.to_owned(),
        role: who,
        entry,
    }
}

fn coop_body(role: &str) -> Value {
    CoopBody {
        member: role_peer(role),
    }
    .to_value()
    .expect("co-operator body")
}

/// `inviter` invites `role` and appends the join the invitee's acceptance asks for.
fn admit(
    store: &mut RoomStore,
    terms: &rustain::adapters::shared_room::Terms,
    inviter: &'static str,
    role: &'static str,
    clock: &mut impl FnMut() -> u64,
    out: &mut Vec<Labeled>,
    label: &str,
) {
    let member = role_signer(role);
    let invite = put(
        store,
        inviter,
        &format!("invite.{label}"),
        clock(),
        Kind::Invite,
        InviteBody {
            invitee: member.identity().peer_id.clone(),
            invitee_key: URL_SAFE_NO_PAD.encode(&member.identity().public_key),
            invitee_relay: None,
            terms_digest: terms.digest(),
            issued_ms: BASE_MS,
        }
        .to_value()
        .expect("invite body"),
    );
    let acceptance = sign_acceptance(
        &member,
        V3,
        UnsignedAcceptance {
            invite: invite.entry.hash(),
            terms_digest: terms.digest(),
            descriptor: descriptor3(role),
        },
    )
    .expect("acceptance signs");
    out.push(invite);
    out.push(put(
        store,
        inviter,
        &format!("join.{label}"),
        clock(),
        Kind::Join,
        JoinBody { acceptance }.to_value().expect("join body"),
    ));
}

/// Kira's room; Mina, Joon and Sam join; Kira appoints Mina; Mina invites Pearl and admits her
/// and removes Sam; Kira withdraws Mina and appoints her again; Kira leaves for Mina; Mina
/// archives the room. Entries are written through the real store, one second apart.
fn build_scene(data: &Path) -> Vec<Labeled> {
    let kira = role_signer("kira");
    let mut tick = 0_u64;
    let mut next = || {
        tick += 1;
        BASE_MS + tick * 1_000
    };
    let genesis = create3(data, "scene", &kira);
    let terms = GenesisBody::from_value(&genesis.entry().body, V3)
        .expect("genesis body reads")
        .terms();
    let mut store = open(data, &genesis);
    let mut out = vec![Labeled {
        label: "genesis".to_owned(),
        role: "kira",
        entry: genesis,
    }];
    for role in ["mina", "joon", "sam"] {
        admit(&mut store, &terms, "kira", role, &mut next, &mut out, role);
    }
    out.push(put(
        &mut store,
        "kira",
        "appoint.mina",
        next(),
        Kind::CoopAppoint,
        coop_body("mina"),
    ));
    admit(
        &mut store, &terms, "mina", "pearl", &mut next, &mut out, "pearl",
    );
    out.push(put(
        &mut store,
        "joon",
        "chat.joon",
        next(),
        Kind::Chat,
        ChatBody {
            text: "reading it now".to_owned(),
        }
        .to_value()
        .expect("chat body"),
    ));
    out.push(put(
        &mut store,
        "mina",
        "remove.sam",
        next(),
        Kind::Remove,
        RemoveBody {
            target: role_peer("sam"),
        }
        .to_value()
        .expect("remove body"),
    ));
    out.push(put(
        &mut store,
        "kira",
        "withdraw.mina",
        next(),
        Kind::CoopWithdraw,
        coop_body("mina"),
    ));
    out.push(put(
        &mut store,
        "kira",
        "appoint.mina.again",
        next(),
        Kind::CoopAppoint,
        coop_body("mina"),
    ));
    out.push(put(
        &mut store,
        "kira",
        "succession.mina",
        next(),
        Kind::Succession,
        SuccessionBody {
            successor: role_peer("mina"),
        }
        .to_value()
        .expect("succession body"),
    ));
    out.push(put(
        &mut store,
        "mina",
        "archive",
        next(),
        Kind::Archive,
        ArchiveBody::default().to_value().expect("archive body"),
    ));
    out
}

// ── the two races, each folded in both arrival orders ─────────────────────────────────────────

/// A second copy of the room that holds `entries` (the genesis first) and nothing else.
fn replica(data: &Path, session: &str, entries: &[VerifiedEntry]) -> RoomStore {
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

struct Race {
    name: &'static str,
    prefix: Vec<Labeled>,
    first: Labeled,
    second: Labeled,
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
        ChatBody {
            text: "I have not heard".to_owned(),
        }
        .to_value()
        .expect("chat body"),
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
fn summary3(projection: &Projection, labels: &[(String, EntryHash)]) -> Value {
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

fn fold3(entries: &[VerifiedEntry]) -> Projection {
    fold(
        &set_from(entries),
        Profile::for_genesis(V3).expect("version 3"),
    )
}

fn orders_fixture(races: &[Race]) -> Value {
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
                summary3(&fold3(&all), &labels)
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

fn specs(scene: &[Labeled]) -> Vec<Spec> {
    let room = scene[0].entry.room_id();
    let genesis = &scene[0].entry;
    let terms = GenesisBody::from_value(&genesis.entry().body, V3)
        .expect("genesis body reads")
        .terms();
    let to = |role: &str, op: RoomOp| RoomRequest {
        version: V3,
        room,
        to: role_peer(role),
        op,
    };
    let push = |label: &str| RoomOp::Push {
        entries: vec![bytes_of(labelled(scene, label))],
    };
    vec![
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
    ]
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

fn manifest3() -> Value {
    let mut value = manifest(V3);
    value["what"] = json!("room protocol capture of the room after its creator (Story 28.8, A9)");
    value["files"] = json!([
        "genesis.json",
        "entries.json",
        "projection.json",
        "orders.json",
        "frames.json"
    ]);
    value
}

fn projection3(scene: &[Labeled]) -> Value {
    let entries: Vec<VerifiedEntry> = scene.iter().map(|item| item.entry.clone()).collect();
    summary3(&fold3(&entries), &labels_of(scene))
}

#[tokio::test]
#[ignore = "a deliberate capture: scripts/capture-room-wire-outlives.sh sets RUSTAIN_CAPTURE_ROOM_WIRE"]
async fn capture_outlives_wire() {
    let out = PathBuf::from(
        std::env::var(CAPTURE_ENV)
            .unwrap_or_else(|_| panic!("set {CAPTURE_ENV} to the output directory")),
    );
    std::fs::create_dir_all(&out).expect("output directory");
    let tmp = tempfile::tempdir().expect("tempdir");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).expect("data directory");
    let scene = build_scene(&data);
    let races = races(&scene, tmp.path());
    write_json(&out, "manifest.json", &manifest3());
    write_json(&out, "genesis.json", &genesis_vector(&scene));
    write_json(&out, "entries.json", &entries_fixture(&scene));
    write_json(&out, "projection.json", &projection3(&scene));
    write_json(&out, "orders.json", &orders_fixture(&races));
    write_json(
        &out,
        "frames.json",
        &in_time(capture_specs(specs(&scene))).await,
    );
}

// ── the check ─────────────────────────────────────────────────────────────────────────────────

/// Every kind of the profile is in the scene, and every entry verifies to the pinned bytes.
fn check_entries3(dir: &Path) -> Vec<VerifiedEntry> {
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
        assert_eq!(entry.entry().v, V3, "{label}");
        kinds.insert(kind_name(&entry));
        verified.push(entry);
    }
    assert_eq!(
        kinds.into_iter().collect::<Vec<_>>(),
        [
            "archive",
            "chat",
            "coopappoint",
            "coopwithdraw",
            "genesis",
            "invite",
            "join",
            "remove",
            "succession"
        ],
        "every entry kind this story adds to version 3 has a fixture"
    );
    verified
}

fn check_orders(dir: &Path) {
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
                summary3(&fold3(&all), &labels),
                race["projection"],
                "{name}: arrival order {order:?} folds to the pinned projection"
            );
        }
    }
}

fn check_projection3(dir: &Path, entries: &[VerifiedEntry]) {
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
        summary3(&fold3(entries), &labels),
        expected,
        "the entries fold to the pinned projection"
    );
    assert_eq!(expected["phase"], "archived");
    assert_eq!(expected["creator"], "mina", "the successor holds the room");
    let mut reversed = vec![entries[0].clone()];
    reversed.extend(entries[1..].iter().rev().cloned());
    assert_eq!(
        summary3(&fold3(&reversed), &labels),
        expected,
        "the arrival order changed the projection"
    );
}

#[test]
fn outlives_wire_fixtures_hold() {
    let dir = dir_of(&fixtures_root());
    let version = check_manifest(&dir);
    assert_eq!(version, V3);
    check_genesis(&dir, version);
    let entries = check_entries3(&dir);
    check_projection3(&dir, &entries);
    check_orders(&dir);
    assert!(
        check_frames(&dir, "frames.json") >= 8,
        "every frame is captured"
    );
    let names: Vec<String> = read_json(&dir, "frames.json")
        .as_array()
        .expect("frames")
        .iter()
        .map(|frame| frame["name"].as_str().expect("name").to_owned())
        .collect();
    assert_eq!(
        names,
        [
            "room.push.appoint",
            "room.invite.delegated",
            "room.push.remove.delegated",
            "room.push.withdraw",
            "room.push.succession",
            "room.push.archive",
            "room.invite_void.archived",
            "room.invite_void.ended"
        ]
    );
}
