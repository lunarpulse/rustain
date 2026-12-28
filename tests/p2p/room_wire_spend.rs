//! Story 28.6: spend and stop (profile version 8) captured once and pinned.
//!
//! `tests/fixtures/room_wire/spend-v8/` is the counterpart of `approvals-v7/` for the profile
//! that adds the seven entries of the budget: `spend`, `limit`, `limit_reached`, `force_close`,
//! `reopen`, `hold` and `hold_release`. From fixed seeds and a fixed clock it holds:
//!
//! - `manifest.json`, `genesis.json`, `entries.json`: a room with both dimensions in its budget
//!   (tokens and money), Kira's two cumulative reports (the second replaces the first), Mina's
//!   report with the money unknown, Mina's own limit and the `limit_reached` it attests, thirty
//!   item chats of Joon's that close the discussion for length, the opener's reopen, and Mina's
//!   wake hold on Kira with its release. Joon has made no report, which is the missing-report
//!   context of the totals;
//! - `projection.json`: what those entries fold to, with the reports, limits, closes, holds and
//!   the totals as lower bounds with their unknown flags;
//! - `frames.json`: each of the seven kinds pushed as a `push` frame in the direction its author
//!   would send it, sent over real iroh QUIC to a real host that decoded it, with what that host
//!   read and answered.
//!
//! The entries are written through the real store by the production writer paths' own bodies
//! (the account's cumulative total, the host's attestations); the spend is a harmless synthetic
//! figure. **Not captured here:** the self-hosted relay path. The family sends over direct
//! loopback QUIC with the relay disabled; the relay leg is not a claim of this file.
//!
//! The capture is a deliberate act (`scripts/capture-room-wire-spend.sh`); the ordinary test
//! `spend_wire_fixtures_hold` reads the directory and proves that today's code decodes,
//! re-encodes and folds what is there to the same bytes and the same projection, in every
//! arrival order, and that the first version-8 bytes were not synthesized by a later build.

use std::collections::BTreeSet;

use rustain::adapters::shared_room::{
    ChatBodyV5, Dimension, DiscussionState, ForceCloseBody, HoldBody, HoldReleaseBody, ItemBody,
    LimitBody, LimitReachedBody, ReopenBody, SpendBody, StopReason,
};

use super::outlives_capture::{descriptor_at, fold_at, put_as};
use super::*;

const VERSION: u16 = 8;
const DIR: &str = "spend-v8";
/// Joon's chats in the discussion: the length that closes it.
const CHATS: usize = 30;

struct Scene8 {
    store: RoomStore,
    terms: rustain::adapters::shared_room::Terms,
    tick: u64,
    out: Vec<Labeled>,
}

impl Scene8 {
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

    fn spend(&mut self, who: &'static str, label: &str, tokens: u64, cost_micros: Option<u64>) {
        self.write(
            who,
            label,
            Actor::Agent,
            Kind::Spend,
            SpendBody {
                tokens,
                cost_micros,
            }
            .to_value()
            .expect("spend body"),
        );
    }

    fn chat(
        &mut self,
        who: &'static str,
        label: &str,
        text: &str,
        names: Vec<PeerId>,
        item: Option<EntryHash>,
    ) {
        self.write(
            who,
            label,
            Actor::Operator,
            Kind::Chat,
            ChatBodyV5 {
                text: text.to_owned(),
                names,
                reply_to: None,
                item,
            }
            .to_value()
            .expect("chat body"),
        );
    }
}

/// Both dimensions in the room's budget.
fn create_spend_room(data: &Path, creator: &AgentSigner) -> VerifiedEntry {
    let body = GenesisBody {
        name: "Docs room".to_owned(),
        topic: "ship the docs".to_owned(),
        budget: Budget {
            tokens: Some(100_000),
            cost_micros: Some(5_000_000),
        },
        creator: descriptor_at("kira", VERSION),
    }
    .to_value()
    .expect("genesis body");
    let signed = sign_entry(
        creator,
        UnsignedEntry {
            v: VERSION,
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
    RoomStore::create(data, "scene", &genesis).expect("room is created");
    genesis
}

fn build_scene(data: &Path) -> Vec<Labeled> {
    let kira = role_signer("kira");
    let genesis = create_spend_room(data, &kira);
    let terms = GenesisBody::from_value(&genesis.entry().body, VERSION)
        .expect("genesis body reads")
        .terms();
    let room = genesis.room_id();
    let store = open(data, &genesis);
    let mut scene = Scene8 {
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

    // Both dimensions, cumulative: the second report of Kira replaces the first.
    scene.spend("kira", "spend.kira.first", 400, Some(400_000));
    scene.spend("kira", "spend.kira.second", 740, Some(740_000));
    // Mina's money is unknown: the report says tokens only.
    scene.spend("mina", "spend.mina", 700, None);
    scene.write(
        "mina",
        "limit.mina",
        Actor::Operator,
        Kind::Limit,
        LimitBody {
            limit: Budget {
                tokens: Some(500),
                cost_micros: None,
            },
        }
        .to_value()
        .expect("limit body"),
    );
    scene.write(
        "mina",
        "limit_reached.mina",
        Actor::Agent,
        Kind::LimitReached,
        LimitReachedBody {
            dimension: Dimension::Tokens,
        }
        .to_value()
        .expect("limit reached body"),
    );

    // A discussion that takes thirty chats, none naming anybody, and closes for length.
    for at in 0..CHATS {
        scene.chat(
            "joon",
            &format!("chat.joon.{at:02}"),
            &format!("a word {at}"),
            Vec::new(),
            Some(item),
        );
    }
    scene.write(
        "kira",
        "force_close.length",
        Actor::Agent,
        Kind::ForceClose,
        ForceCloseBody {
            item,
            epoch: 0,
            reason: StopReason::Length,
        }
        .to_value()
        .expect("force close body"),
    );
    let close = scene.hash("force_close.length");
    scene.write(
        "kira",
        "reopen.opener",
        Actor::Operator,
        Kind::Reopen,
        ReopenBody { item, close }.to_value().expect("reopen body"),
    );

    // Kira names Mina's agent; Mina's host holds the waker, and later releases the hold.
    scene.chat(
        "kira",
        "chat.kira.names.mina",
        "mina, a look at the parser",
        vec![role_peer("mina")],
        None,
    );
    let naming = scene.hash("chat.kira.names.mina");
    scene.write(
        "mina",
        "hold.mina",
        Actor::Agent,
        Kind::Hold,
        HoldBody {
            waker: role_peer("kira"),
            membership: rustain::adapters::shared_room::FeedKey::creator(role_peer("kira"), &room)
                .membership,
            naming,
        }
        .to_value()
        .expect("hold body"),
    );
    let hold = scene.hash("hold.mina");
    scene.write(
        "mina",
        "hold_release.mina",
        Actor::Agent,
        Kind::HoldRelease,
        HoldReleaseBody { hold }.to_value().expect("release body"),
    );
    scene.out
}

// ── what the entries fold to ──────────────────────────────────────────────────────────────────

fn summary8(projection: &Projection, labels: &[(String, EntryHash)]) -> Value {
    let name = |hash: &EntryHash| {
        labels
            .iter()
            .find(|(_, held)| held == hash)
            .map_or_else(|| "?".to_owned(), |(label, _)| label.clone())
    };
    let spend = projection.room_spend();
    let totals = spend.totals();
    let mut value = summarize(projection, labels);
    value["reports"] = json!(
        spend
            .reports()
            .iter()
            .map(|report| json!({
                "entry": name(&report.entry),
                "member": role_of(&report.peer),
                "tokens": report.tokens,
                "cost_micros": report.cost_micros,
            }))
            .collect::<Vec<_>>()
    );
    value["limits"] = json!(
        spend
            .limits()
            .iter()
            .map(|limit| json!({
                "entry": limit.entry.as_ref().map(&name),
                "member": role_of(&limit.peer),
                "tokens": limit.limit.tokens,
                "cost_micros": limit.limit.cost_micros,
            }))
            .collect::<Vec<_>>()
    );
    value["reached"] = json!(
        spend
            .reaches()
            .iter()
            .map(|reach| json!({
                "entry": name(&reach.entry),
                "member": role_of(&reach.peer),
                "dimension": format!("{:?}", reach.dimension).to_lowercase(),
                "limit": reach.limit,
            }))
            .collect::<Vec<_>>()
    );
    value["closes"] = json!(
        spend
            .closes()
            .iter()
            .map(|close| json!({
                "entry": name(&close.entry),
                "item": name(&close.item),
                "epoch": close.epoch,
                "reason": format!("{:?}", close.reason).to_lowercase(),
            }))
            .collect::<Vec<_>>()
    );
    value["holds"] = json!(
        projection
            .holds()
            .iter()
            .map(|hold| json!({
                "entry": name(&hold.entry),
                "target": role_of(&hold.target),
                "waker": role_of(&hold.waker),
                "naming": name(&hold.naming),
                "released_by": hold.released_by.as_ref().map(&name),
            }))
            .collect::<Vec<_>>()
    );
    value["totals"] = json!({
        "tokens": totals.tokens.to_string(),
        "tokens_unknown": totals.tokens_unknown,
        "cost_micros": totals.cost_micros.to_string(),
        "cost_unknown": totals.cost_unknown,
    });
    value["items"] = json!(
        projection
            .items()
            .iter()
            .map(|item| json!({
                "entry": name(&item.entry),
                "epoch": item.epoch,
                "chats": item.chats,
                "discussion": match item.discussion {
                    DiscussionState::Open => json!("open"),
                    DiscussionState::Closed { by, reason } => json!({
                        "closed": {"by": name(&by), "reason": format!("{reason:?}").to_lowercase()}
                    }),
                },
            }))
            .collect::<Vec<_>>()
    );
    value["firings"] = json!(
        projection
            .rule_firings()
            .iter()
            .map(|firing| format!("{firing:?}"))
            .map(|text| text
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned())
            .collect::<Vec<_>>()
    );
    value
}

fn manifest_of() -> Value {
    let mut value = manifest(VERSION);
    value["what"] = json!("room protocol capture of spend and stop (Story 28.6)");
    value["files"] = json!([
        "genesis.json",
        "entries.json",
        "projection.json",
        "frames.json"
    ]);
    value["relay"] = json!("not captured: direct loopback QUIC with the relay disabled");
    value["scenario"] = json!(
        "both dimensions in the budget; two cumulative reports of one feed; a report with the money unknown; a feed with no report; an own limit and its attestation; thirty item chats, the length close and the opener's reopen; a wake hold and its release"
    );
    value
}

// ── the frames ────────────────────────────────────────────────────────────────────────────────

/// One push of each new kind, from its author's host to another member's host.
fn specs8(scene: &[Labeled]) -> Vec<Spec> {
    let room = scene[0].entry.room_id();
    let push =
        |name: &'static str, sender: &'static str, receiver: &'static str, label: &str| Spec {
            name,
            op: "push",
            sender,
            receiver,
            request: RoomRequest {
                version: VERSION,
                room,
                to: role_peer(receiver),
                op: RoomOp::Push {
                    entries: vec![bytes_of(labelled(scene, label))],
                },
            },
        };
    vec![
        push("room.push.spend", "kira", "mina", "spend.kira.second"),
        push(
            "room.push.spend.unknown_money",
            "mina",
            "kira",
            "spend.mina",
        ),
        push("room.push.limit", "mina", "kira", "limit.mina"),
        push(
            "room.push.limit_reached",
            "mina",
            "joon",
            "limit_reached.mina",
        ),
        push(
            "room.push.force_close",
            "kira",
            "mina",
            "force_close.length",
        ),
        push("room.push.reopen", "kira", "joon", "reopen.opener"),
        push("room.push.hold", "mina", "kira", "hold.mina"),
        push(
            "room.push.hold_release",
            "mina",
            "joon",
            "hold_release.mina",
        ),
    ]
}

#[test]
#[ignore = "a deliberate capture: scripts/capture-room-wire-spend.sh sets RUSTAIN_CAPTURE_ROOM_WIRE"]
fn capture_spend_wire() {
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
        &summary8(&fold_at(VERSION, &entries), &labels_of(&scene)),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let frames = runtime.block_on(capture_specs(specs8(&scene)));
    write_json(&out, "frames.json", &frames);
}

// ── the check ─────────────────────────────────────────────────────────────────────────────────

#[test]
fn spend_wire_fixtures_hold() {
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
        "spend",
        "limit",
        "limitreached",
        "forceclose",
        "reopen",
        "hold",
        "holdrelease",
    ] {
        assert!(kinds.contains(kind), "the capture holds a {kind}");
    }

    let expected = read_json(&dir, "projection.json");
    assert_eq!(
        summary8(&fold_at(VERSION, &entries), &labels),
        expected,
        "the entries fold to the pinned projection"
    );
    // Both dimensions, with the missing report as context: at least these figures, plus unknown.
    assert_eq!(expected["totals"]["tokens"], json!("1440"));
    assert_eq!(expected["totals"]["tokens_unknown"], json!(true));
    assert_eq!(expected["totals"]["cost_micros"], json!("740000"));
    assert_eq!(expected["totals"]["cost_unknown"], json!(true));
    // Arrival order changes nothing.
    let rest = &entries[1..];
    let mut orders: Vec<Vec<VerifiedEntry>> = vec![rest.iter().rev().cloned().collect()];
    for shift in [1, 5, 11, 17, 23] {
        let mut rotated = rest.to_vec();
        rotated.rotate_left(shift % rest.len());
        orders.push(rotated);
    }
    for order in orders {
        let mut all = vec![entries[0].clone()];
        all.extend(order);
        assert_eq!(
            summary8(&fold_at(VERSION, &all), &labels),
            expected,
            "an arrival order changed the projection"
        );
    }

    let frames = check_frames(&dir, "frames.json");
    assert!(frames >= 8, "every new kind is captured in a frame");
}
