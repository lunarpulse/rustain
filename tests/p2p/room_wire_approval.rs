//! Story 28.5: the approvals that stay home (profile version 7) captured once and pinned.
//!
//! `tests/fixtures/room_wire/approvals-v7/` is the counterpart of `6/` for the profile that adds
//! the fallback. From fixed seeds and a fixed clock it holds:
//!
//! - `manifest.json`, `genesis.json`, `entries.json`: as in `v1/`, for a room in which Mina's
//!   operator turns the fallback on, her agent holds an item and waits (an ordinary wait and an
//!   elevated one), the elevated wait is cleared, and her host records that it accepted the
//!   creator's answer to the ordinary one and clears it;
//! - `projection.json`: what those entries fold to, with the permissions and the waits;
//! - `frames.json`: the new frames (`approval_detail` ask and its three replies, `fallback`
//!   answers and results), each sent over real iroh QUIC to a real host that decoded it, with
//!   what that host read and answered.
//!
//! The call in these fixtures is a harmless synthetic sentinel, and no entry or frame of the
//! record carries one: the exact call travels only in `approval_detail` replies, and no
//! fixture of the record holds it.
//!
//! **Not captured here:** the self-hosted relay path. The family of captures sends over direct
//! loopback QUIC with the relay disabled; the relay leg of this fixture is an open item of the
//! story, not a claim of this file.
//!
//! The capture is a deliberate act (`scripts/capture-room-wire-approvals.sh`); the ordinary test
//! `approval_wire_fixtures_hold` reads the directory and proves that today's code decodes,
//! re-encodes and folds what is there to the same bytes and the same projection.

use std::collections::BTreeSet;

use rustain::adapters::share::PrivateText;
use rustain::adapters::shared_room::wire::{
    ApprovalDetail, DetailReply, Fallback, FallbackRefusal, WireChoice,
};
use rustain::adapters::shared_room::{
    ApprovalClearBody, ApprovalWaitBody, FallbackAppliedBody, FallbackOutcome,
    FallbackPermissionBody, ItemBody, TakeBody, WaitClass,
};

use super::outlives_capture::{create_at, descriptor_at, fold_at, put_as};
use super::*;

const VERSION: u16 = 7;
const DIR: &str = "approvals-v7";
/// A harmless synthetic call and its offer: what a waiting host would show.
const SENTINEL_CALL: &str =
    "Write\n{\n  \"content\": \"SENTINEL-CALL\",\n  \"file_path\": \"/w/a\"\n}";
const OFFER: &str = "0123456789abcdef";

struct Scene7 {
    store: RoomStore,
    terms: rustain::adapters::shared_room::Terms,
    tick: u64,
    out: Vec<Labeled>,
}

impl Scene7 {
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

    fn admit(&mut self, role: &'static str) {
        let member = role_signer(role);
        self.write(
            "kira",
            &format!("invite.{role}"),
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
            VERSION,
            UnsignedAcceptance {
                invite: self.hash(&format!("invite.{role}")),
                terms_digest: self.terms.digest(),
                descriptor: descriptor_at(role, VERSION),
            },
        )
        .expect("acceptance signs");
        self.write(
            "kira",
            &format!("join.{role}"),
            Actor::Operator,
            Kind::Join,
            JoinBody { acceptance }.to_value().expect("join body"),
        );
    }

    fn wait(&mut self, label: &str, id: &str, class: WaitClass) {
        self.write(
            "mina",
            label,
            Actor::Agent,
            Kind::ApprovalWait,
            ApprovalWaitBody {
                id: id.to_owned(),
                class,
            }
            .to_value()
            .expect("wait body"),
        );
    }

    fn clear(&mut self, label: &str, wait: &str) {
        let wait = self.hash(wait);
        self.write(
            "mina",
            label,
            Actor::Agent,
            Kind::ApprovalClear,
            ApprovalClearBody { wait }.to_value().expect("clear body"),
        );
    }
}

/// Kira's room of version 7; Mina and Joon join; Mina's operator turns the fallback on; her
/// agent takes an item and waits twice; the elevated wait is cleared; her host records that it
/// accepted Kira's allow-once for the ordinary wait, and clears it.
fn build_scene(data: &Path) -> Vec<Labeled> {
    let kira = role_signer("kira");
    let genesis = create_at(data, "scene", &kira, VERSION);
    let terms = GenesisBody::from_value(&genesis.entry().body, VERSION)
        .expect("genesis body reads")
        .terms();
    let store = open(data, &genesis);
    let mut scene = Scene7 {
        store,
        terms,
        tick: 0,
        out: vec![Labeled {
            label: "genesis".to_owned(),
            role: "kira",
            entry: genesis,
        }],
    };
    for role in ["mina", "joon"] {
        scene.admit(role);
    }
    scene.write(
        "kira",
        "item.parser",
        Actor::Operator,
        Kind::Item,
        ItemBody {
            domain: "docs".to_owned(),
            title: "Fix the parser".to_owned(),
        }
        .to_value()
        .expect("item body"),
    );
    let item = scene.hash("item.parser");
    scene.write(
        "mina",
        "take.mina",
        Actor::Agent,
        Kind::Take,
        TakeBody { item }.to_value().expect("take body"),
    );
    scene.write(
        "mina",
        "permission.mina",
        Actor::Operator,
        Kind::FallbackPermission,
        FallbackPermissionBody { on: true }
            .to_value()
            .expect("permission body"),
    );
    scene.wait("wait.ordinary", "call_01", WaitClass::Ordinary);
    scene.wait("wait.elevated", "call_02", WaitClass::Elevated);
    scene.clear("clear.elevated", "wait.elevated");
    let wait = scene.hash("wait.ordinary");
    scene.write(
        "mina",
        "applied.ordinary",
        Actor::Agent,
        Kind::FallbackApplied,
        FallbackAppliedBody {
            wait,
            creator: role_peer("kira"),
            outcome: FallbackOutcome::AllowOnce,
            authority: None,
        }
        .to_value()
        .expect("applied body"),
    );
    scene.clear("clear.ordinary", "wait.ordinary");
    scene.out
}

// ── what the entries fold to ──────────────────────────────────────────────────────────────────

fn summary7(projection: &Projection, labels: &[(String, EntryHash)]) -> Value {
    let name = |hash: &EntryHash| {
        labels
            .iter()
            .find(|(_, held)| held == hash)
            .map_or_else(|| "?".to_owned(), |(label, _)| label.clone())
    };
    let mut value = summarize(projection, labels);
    value["fallback"] = json!(
        projection
            .fallback_settings()
            .iter()
            .map(|setting| json!({
                "entry": name(&setting.entry),
                "member": role_of(&setting.peer),
                "on": setting.on,
            }))
            .collect::<Vec<_>>()
    );
    value["allowed"] = json!(
        ["kira", "mina", "joon"]
            .iter()
            .map(|role| (
                (*role).to_owned(),
                projection.fallback_allowed(&role_peer(role))
            ))
            .collect::<BTreeMap<String, bool>>()
    );
    value["waits"] = json!(
        projection
            .approval_waits()
            .iter()
            .map(|wait| json!({
                "entry": name(&wait.entry),
                "owner": role_of(&wait.owner),
                "id": wait.id,
                "class": format!("{:?}", wait.class).to_lowercase(),
                "cleared": wait.cleared,
                "applied": wait.applied.as_ref().map(|(creator, outcome)| json!({
                    "creator": role_of(creator),
                    "outcome": format!("{outcome:?}").to_lowercase(),
                })),
            }))
            .collect::<Vec<_>>()
    );
    value
}

fn manifest_of() -> Value {
    let mut value = manifest(VERSION);
    value["what"] = json!("room protocol capture of the approvals that stay home (Story 28.5)");
    value["files"] = json!([
        "genesis.json",
        "entries.json",
        "projection.json",
        "frames.json"
    ]);
    value["relay"] = json!("not captured: direct loopback QUIC with the relay disabled");
    value
}

// ── the frames ────────────────────────────────────────────────────────────────────────────────

fn specs7(scene: &[Labeled]) -> Vec<Spec> {
    let room = scene[0].entry.room_id();
    let wait = labelled(scene, "wait.ordinary").hash();
    let frame = |name: &'static str,
                 op: &'static str,
                 sender: &'static str,
                 receiver: &'static str,
                 body: RoomOp| Spec {
        name,
        op,
        sender,
        receiver,
        request: RoomRequest {
            version: VERSION,
            room,
            to: role_peer(receiver),
            op: body,
        },
    };
    let reply = |reply: DetailReply| RoomOp::ApprovalDetail(ApprovalDetail::Reply { wait, reply });
    let answer = |choice: WireChoice| RoomOp::Fallback(Fallback::Answer { wait, choice });
    let result = |outcome: Result<FallbackOutcome, FallbackRefusal>| {
        RoomOp::Fallback(Fallback::Result { wait, outcome })
    };
    vec![
        frame(
            "detail_ask",
            "approval_detail",
            "kira",
            "mina",
            RoomOp::ApprovalDetail(ApprovalDetail::Ask { wait }),
        ),
        frame(
            "detail_reply_exact",
            "approval_detail",
            "mina",
            "kira",
            reply(DetailReply::Exact {
                offer: OFFER.to_owned(),
                text: PrivateText::new(SENTINEL_CALL),
            }),
        ),
        frame(
            "detail_reply_unavailable",
            "approval_detail",
            "mina",
            "kira",
            reply(DetailReply::Unavailable),
        ),
        frame(
            "detail_reply_refused",
            "approval_detail",
            "mina",
            "kira",
            reply(DetailReply::Refused(FallbackRefusal::TooSoon)),
        ),
        frame(
            "fallback_allow_once",
            "fallback",
            "kira",
            "mina",
            answer(WireChoice::AllowOnce {
                offer: OFFER.to_owned(),
            }),
        ),
        frame(
            "fallback_deny",
            "fallback",
            "kira",
            "mina",
            answer(WireChoice::Deny),
        ),
        frame(
            "fallback_result_accepted",
            "fallback",
            "mina",
            "kira",
            result(Ok(FallbackOutcome::AllowOnce)),
        ),
        frame(
            "fallback_result_refused_stale",
            "fallback",
            "mina",
            "kira",
            result(Err(FallbackRefusal::Stale)),
        ),
        frame(
            "fallback_result_refused_not_creator",
            "fallback",
            "mina",
            "joon",
            result(Err(FallbackRefusal::NotCreator)),
        ),
    ]
}

#[test]
#[ignore = "a deliberate capture: scripts/capture-room-wire-approvals.sh sets RUSTAIN_CAPTURE_ROOM_WIRE"]
fn capture_approval_wire() {
    let out = PathBuf::from(
        std::env::var(CAPTURE_ENV)
            .unwrap_or_else(|_| panic!("set {CAPTURE_ENV} to the output directory")),
    );
    std::fs::create_dir_all(&out).expect("output directory");
    let tmp = tempfile::tempdir().expect("tempdir");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).expect("data directory");
    let scene = build_scene(&data);
    let entries: Vec<VerifiedEntry> = scene.iter().map(|item| item.entry.clone()).collect();
    write_json(&out, "manifest.json", &manifest_of());
    write_json(&out, "genesis.json", &genesis_vector(&scene));
    write_json(&out, "entries.json", &entries_fixture(&scene));
    write_json(
        &out,
        "projection.json",
        &summary7(&fold_at(VERSION, &entries), &labels_of(&scene)),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let frames = runtime.block_on(capture_specs(specs7(&scene)));
    write_json(&out, "frames.json", &frames);
}

// ── the check ─────────────────────────────────────────────────────────────────────────────────

#[test]
fn approval_wire_fixtures_hold() {
    let dir = fixtures_root().join(DIR);
    let version = check_manifest(&dir);
    assert_eq!(version, VERSION);
    check_genesis(&dir, version);

    let fixture = read_json(&dir, "entries.json");
    let mut kinds = BTreeSet::new();
    let mut entries = Vec::new();
    let mut labels = Vec::new();
    for item in fixture["entries"].as_array().expect("entries") {
        let label = item["label"].as_str().expect("label");
        let entry = verify_entry(item["bytes"].as_str().expect("bytes").as_bytes())
            .unwrap_or_else(|error| panic!("{label} no longer verifies: {error}"));
        assert_eq!(entry.hash().to_hex(), item["hash"].as_str().expect("hash"));
        assert_eq!(kind_name(&entry), item["kind"].as_str().expect("kind"));
        assert_eq!(entry.entry().v, VERSION, "{label}");
        kinds.insert(kind_name(&entry));
        labels.push((label.to_owned(), entry.hash()));
        entries.push(entry);
    }
    for kind in [
        "fallbackpermission",
        "approvalwait",
        "approvalclear",
        "fallbackapplied",
    ] {
        assert!(kinds.contains(kind), "the capture holds a {kind}");
    }

    let expected = read_json(&dir, "projection.json");
    assert_eq!(
        summary7(&fold_at(VERSION, &entries), &labels),
        expected,
        "the entries fold to the pinned projection"
    );
    assert_eq!(expected["allowed"]["mina"], json!(true));
    assert_eq!(expected["allowed"]["joon"], json!(false));
    assert_eq!(expected["waits"].as_array().expect("waits").len(), 2);
    // Arrival order changes nothing.
    let rest = &entries[1..];
    let mut orders: Vec<Vec<VerifiedEntry>> = vec![rest.iter().rev().cloned().collect()];
    for shift in [1, 4, 7] {
        let mut rotated = rest.to_vec();
        rotated.rotate_left(shift % rest.len());
        orders.push(rotated);
    }
    for order in orders {
        let mut all = vec![entries[0].clone()];
        all.extend(order);
        assert_eq!(
            summary7(&fold_at(VERSION, &all), &labels),
            expected,
            "an arrival order changed the projection"
        );
    }

    let frames = check_frames(&dir, "frames.json");
    assert!(frames >= 9, "every frame of the fallback is captured");
}
