//! Story 28.4: bundles, conflicts and decisions (profile version 6) captured once and pinned.
//!
//! `tests/fixtures/room_wire/6/` is the counterpart of `items-v5/` for the profile that adds the
//! bundle, its acceptance, the send-back and the decision. From fixed seeds and a fixed clock it
//! holds:
//!
//! - `manifest.json`, `genesis.json`, `entries.json`: as in `v1/`, for a room with a conflict
//!   between two markers, a contribution that names both in `resolves`, two members' positions
//!   on one item, a bundle sent back and posted again, a decision about the conflict, a
//!   decision about the disagreement and the accept of the second revision;
//! - `projection.json`: what those entries fold to, with the conflicts, the bundles, the
//!   disagreements, the decisions and the count of send-backs;
//! - `orders.json`: the two races of the decisions (the creator's decision against a
//!   co-operator's, an accept against a send-back), each folded in both arrival orders to one
//!   projection.
//!
//! No frame file: the new kinds ride the entries frames of the profiles before it. The capture is a
//! deliberate act (`scripts/capture-room-wire-decide.sh`); the ordinary test
//! `decide_wire_fixtures_hold` reads the directory and proves that today's code decodes,
//! re-encodes and folds what is there to the same bytes and the same projections.

use std::collections::BTreeSet;

use rustain::adapters::shared_room::{
    BundleAcceptBody, BundleBody, BundleRef, BundleState, ChatBodyV5, ConflictState,
    ContributionBody, CoopBody, DecisionBody, ItemBody, Outcome, Product, SendBackBody, TakeBody,
    Target,
};

use super::outlives_capture::{Race, create_at, descriptor_at, fold_at, put_as, replica, summary3};
use super::*;

const VERSION: u16 = 6;
const DIR: &str = "6";
const REPO: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";

struct Scene6 {
    store: RoomStore,
    terms: rustain::adapters::shared_room::Terms,
    tick: u64,
    out: Vec<Labeled>,
}

impl Scene6 {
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

    fn operator(&mut self, who: &'static str, label: &str, kind: Kind, body: Value) {
        self.write(who, label, Actor::Operator, kind, body);
    }

    fn agent(&mut self, who: &'static str, label: &str, kind: Kind, body: Value) {
        self.write(who, label, Actor::Agent, kind, body);
    }

    fn admit(&mut self, role: &'static str) {
        let member = role_signer(role);
        self.operator(
            "kira",
            &format!("invite.{role}"),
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
        self.operator(
            "kira",
            &format!("join.{role}"),
            Kind::Join,
            JoinBody { acceptance }.to_value().expect("join body"),
        );
    }

    fn item(&mut self, label: &str, title: &str) {
        self.operator(
            "kira",
            label,
            Kind::Item,
            ItemBody {
                domain: "docs".to_owned(),
                title: title.to_owned(),
            }
            .to_value()
            .expect("item body"),
        );
    }

    fn take(&mut self, who: &'static str, label: &str, item: &str) {
        let item = self.hash(item);
        self.agent(who, label, Kind::Take, take_body(&item));
    }

    /// `who`'s marker for `item`.
    #[allow(clippy::too_many_arguments)]
    fn marker(
        &mut self,
        who: &'static str,
        label: &str,
        item: &str,
        product: Product,
        touches: &[&str],
        resolves: &[&str],
        supersedes: Option<&str>,
    ) {
        let item = self.hash(item);
        let mut resolves: Vec<EntryHash> = resolves.iter().map(|name| self.hash(name)).collect();
        resolves.sort();
        let supersedes = supersedes.map(|name| self.hash(name));
        self.agent(
            who,
            label,
            Kind::Contribution,
            ContributionBody {
                item,
                content_hash: Hash32::of(label.as_bytes()),
                size: 64,
                summary: format!("the product of {label}"),
                product,
                touches: touches.iter().map(|path| (*path).to_owned()).collect(),
                repo: REPO.to_owned(),
                supersedes,
                resolves,
            }
            .to_value()
            .expect("contribution body"),
        );
    }

    fn bundle(
        &mut self,
        who: &'static str,
        label: &str,
        lineage: Option<&str>,
        revision: u32,
        refs: &[(&str, &str)],
    ) {
        let lineage = lineage.map(|name| self.hash(name));
        let mut refs: Vec<BundleRef> = refs
            .iter()
            .map(|(item, contribution)| BundleRef {
                item: self.hash(item),
                contribution: self.hash(contribution),
            })
            .collect();
        refs.sort_by_key(|line| line.item);
        self.agent(
            who,
            label,
            Kind::Bundle,
            BundleBody {
                lineage,
                revision,
                refs,
            }
            .to_value()
            .expect("bundle body"),
        );
    }
}

fn take_body(item: &EntryHash) -> Value {
    TakeBody { item: *item }.to_value().expect("take body")
}

fn coop_body(role: &str) -> Value {
    CoopBody {
        member: role_peer(role),
    }
    .to_value()
    .expect("coop body")
}

fn decision_body(target: Target, outcome: Outcome) -> Value {
    DecisionBody { target, outcome }
        .to_value()
        .expect("decision body")
}

fn conflict_of(a: EntryHash, b: EntryHash) -> Target {
    Target::Conflict {
        a: a.min(b),
        b: a.max(b),
    }
}

/// Kira's room of version 6; Mina, Joon and Sam join and Kira makes Joon a co-operator; three
/// items, taken by Mina (parser), Joon (lexer) and Sam (docs). Mina's and Joon's patches touch one
/// file: a conflict. Sam's contribution names both in `resolves`: a candidate. Kira names Mina
/// and Joon in the docs' discussion and each posts a position: a disagreement. Mina's agent posts
/// a bundle of the three; Kira sends the lexer back; Joon's agent supersedes its patch (the pair
/// with it is withdrawn and a new one stands); the second revision is posted. Kira keeps both of
/// the new pair, picks Mina's position and accepts the second revision.
fn build_scene(data: &Path) -> Vec<Labeled> {
    let kira = role_signer("kira");
    let genesis = create_at(data, "scene", &kira, VERSION);
    let terms = GenesisBody::from_value(&genesis.entry().body, VERSION)
        .expect("genesis body reads")
        .terms();
    let store = open(data, &genesis);
    let mut scene = Scene6 {
        store,
        terms,
        tick: 0,
        out: vec![Labeled {
            label: "genesis".to_owned(),
            role: "kira",
            entry: genesis,
        }],
    };
    for role in ["mina", "joon", "sam"] {
        scene.admit(role);
    }
    scene.operator("kira", "appoint.joon", Kind::CoopAppoint, coop_body("joon"));
    scene.item("item.parser", "Fix the parser");
    scene.item("item.lexer", "Fix the lexer");
    scene.item("item.docs", "Write the docs");
    scene.take("mina", "take.mina", "item.parser");
    scene.take("joon", "take.joon", "item.lexer");
    scene.take("sam", "take.sam", "item.docs");
    scene.marker(
        "mina",
        "patch.parser",
        "item.parser",
        Product::Patch,
        &["src/lib.rs"],
        &[],
        None,
    );
    scene.marker(
        "joon",
        "patch.lexer",
        "item.lexer",
        Product::Patch,
        &["src/lib.rs"],
        &[],
        None,
    );
    let docs = scene.hash("item.docs");
    let mut names = [role_peer("mina"), role_peer("joon")];
    names.sort();
    scene.operator(
        "kira",
        "chat.docs",
        Kind::Chat,
        ChatBodyV5 {
            text: "mina, joon: how should the docs name the option?".to_owned(),
            names: names.to_vec(),
            reply_to: Some(docs),
            item: Some(docs),
        }
        .to_value()
        .expect("chat body"),
    );
    scene.marker(
        "mina",
        "position.mina",
        "item.docs",
        Product::Position,
        &[],
        &[],
        None,
    );
    scene.marker(
        "joon",
        "position.joon",
        "item.docs",
        Product::Position,
        &[],
        &[],
        None,
    );
    scene.marker(
        "sam",
        "patch.docs",
        "item.docs",
        Product::Patch,
        &[],
        &["patch.parser", "patch.lexer"],
        None,
    );
    scene.bundle(
        "mina",
        "bundle.1",
        None,
        1,
        &[
            ("item.parser", "patch.parser"),
            ("item.lexer", "patch.lexer"),
            ("item.docs", "patch.docs"),
        ],
    );
    let (bundle, lexer) = (scene.hash("bundle.1"), scene.hash("item.lexer"));
    scene.operator(
        "kira",
        "sendback.1",
        Kind::SendBack,
        SendBackBody {
            bundle,
            items: vec![lexer],
            reason: "the lexer patch misses the empty input".to_owned(),
        }
        .to_value()
        .expect("send back body"),
    );
    scene.marker(
        "joon",
        "patch.lexer.again",
        "item.lexer",
        Product::Patch,
        &["src/lib.rs"],
        &[],
        Some("patch.lexer"),
    );
    scene.bundle(
        "mina",
        "bundle.2",
        Some("bundle.1"),
        2,
        &[
            ("item.parser", "patch.parser"),
            ("item.lexer", "patch.lexer.again"),
            ("item.docs", "patch.docs"),
        ],
    );
    let (parser_patch, lexer_again) = (scene.hash("patch.parser"), scene.hash("patch.lexer.again"));
    scene.operator(
        "kira",
        "decide.conflict",
        Kind::Decision,
        decision_body(conflict_of(parser_patch, lexer_again), Outcome::KeepBoth),
    );
    let (position, docs) = (scene.hash("position.mina"), scene.hash("item.docs"));
    scene.operator(
        "kira",
        "decide.disagreement",
        Kind::Decision,
        decision_body(
            Target::Disagreement { item: docs },
            Outcome::Pick { position },
        ),
    );
    let second = scene.hash("bundle.2");
    scene.operator(
        "kira",
        "accept.2",
        Kind::BundleAccept,
        BundleAcceptBody { bundle: second }
            .to_value()
            .expect("accept body"),
    );
    scene.out
}

// ── the two races of the decisions, each folded in both arrival orders ───────────────────────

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

    // The creator and a co-operator decide the conflict while apart.
    let prefix = upto("bundle.2");
    let (parser_patch, lexer_again) = (
        labelled(scene, "patch.parser").hash(),
        labelled(scene, "patch.lexer.again").hash(),
    );
    let mut kira_copy = replica(&base.join("race1-kira"), "race1-kira", &entries(&prefix));
    let mut joon_copy = replica(&base.join("race1-joon"), "race1-joon", &entries(&prefix));
    let by_kira = put_as(
        &mut kira_copy,
        "kira",
        "decide.conflict.kira",
        BASE_MS + 100_000,
        Actor::Operator,
        Kind::Decision,
        decision_body(conflict_of(parser_patch, lexer_again), Outcome::KeepBoth),
    );
    let by_joon = put_as(
        &mut joon_copy,
        "joon",
        "decide.conflict.joon",
        BASE_MS + 100_000,
        Actor::Operator,
        Kind::Decision,
        decision_body(conflict_of(parser_patch, lexer_again), Outcome::KeepBoth),
    );
    out.push(Race {
        name: "creator_against_coop",
        prefix,
        first: by_kira,
        second: by_joon,
    });

    // The creator accepts the second revision while a co-operator sends an item of it back.
    let prefix = upto("bundle.2");
    let (bundle, parser) = (
        labelled(scene, "bundle.2").hash(),
        labelled(scene, "item.parser").hash(),
    );
    let mut kira_copy = replica(&base.join("race2-kira"), "race2-kira", &entries(&prefix));
    let mut joon_copy = replica(&base.join("race2-joon"), "race2-joon", &entries(&prefix));
    let accept = put_as(
        &mut kira_copy,
        "kira",
        "accept.2.race",
        BASE_MS + 100_000,
        Actor::Operator,
        Kind::BundleAccept,
        BundleAcceptBody { bundle }.to_value().expect("accept body"),
    );
    let sent = put_as(
        &mut joon_copy,
        "joon",
        "sendback.2.race",
        BASE_MS + 100_000,
        Actor::Operator,
        Kind::SendBack,
        SendBackBody {
            bundle,
            items: vec![parser],
            reason: "the parser patch needs a test".to_owned(),
        }
        .to_value()
        .expect("send back body"),
    );
    out.push(Race {
        name: "accept_against_send_back",
        prefix,
        first: accept,
        second: sent,
    });
    out
}

// ── what the entries fold to ──────────────────────────────────────────────────────────────────

fn name_of(labels: &[(String, EntryHash)], hash: &EntryHash) -> String {
    labels
        .iter()
        .find(|(_, held)| held == hash)
        .map_or_else(|| "?".to_owned(), |(label, _)| label.clone())
}

fn summary6(projection: &Projection, labels: &[(String, EntryHash)]) -> Value {
    let name = |hash: &EntryHash| name_of(labels, hash);
    let mut value = summary3(projection, labels);
    value["contributions"] = json!(
        projection
            .contributions()
            .iter()
            .map(|given| json!({
                "entry": name(&given.entry),
                "author": role_of(&given.author),
                "item": name(&given.item),
                "touches": given.touches,
                "resolves": given.resolves.iter().map(&name).collect::<Vec<_>>(),
                "supersedes": given.supersedes.as_ref().map(&name),
                "live": given.live,
            }))
            .collect::<Vec<_>>()
    );
    value["conflicts"] = json!(
        projection
            .conflicts()
            .iter()
            .map(|conflict| {
                let state = match &conflict.state {
                    ConflictState::Undecided => json!("undecided"),
                    ConflictState::Candidate { resolution } => {
                        json!({ "candidate": name(resolution) })
                    }
                    ConflictState::Resolved { decision, .. } => {
                        json!({ "resolved": name(decision) })
                    }
                    ConflictState::Withdrawn { by } => json!({ "withdrawn": name(by) }),
                };
                json!({ "a": name(&conflict.a), "b": name(&conflict.b), "state": state })
            })
            .collect::<Vec<_>>()
    );
    value["bundles"] = json!(
        projection
            .bundles()
            .iter()
            .map(|bundle| {
                let state = match &bundle.state {
                    BundleState::Current => json!("current"),
                    BundleState::Replaced { by } => json!({ "replaced": name(by) }),
                    BundleState::Accepted { by } => json!({ "accepted": name(by) }),
                    BundleState::SentBack { by, items } => json!({
                        "sent_back": { "by": name(by), "items": items.iter().map(&name).collect::<Vec<_>>() }
                    }),
                };
                json!({
                    "entry": name(&bundle.entry),
                    "lineage": name(&bundle.lineage),
                    "revision": bundle.revision,
                    "author": role_of(&bundle.author),
                    "refs": bundle.refs.iter().map(|line| json!([name(&line.item), name(&line.contribution)])).collect::<Vec<_>>(),
                    "state": state,
                })
            })
            .collect::<Vec<_>>()
    );
    value["disagreements"] = json!(
        projection
            .disagreements()
            .iter()
            .map(|found| json!({
                "item": name(&found.item),
                "positions": found.positions.iter().map(&name).collect::<Vec<_>>(),
            }))
            .collect::<Vec<_>>()
    );
    value["decisions"] = json!(
        projection
            .decisions()
            .iter()
            .map(|decision| json!({
                "entry": name(&decision.entry),
                "decider": role_of(&decision.decider),
                "rank": format!("{:?}", decision.rank),
                "superseded_by": decision.superseded_by.as_ref().map(&name),
            }))
            .collect::<Vec<_>>()
    );
    value["send_backs"] = json!(projection.send_backs());
    value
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
                summary6(&fold_at(VERSION, &all), &labels)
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

fn manifest_of() -> Value {
    let mut value = manifest(VERSION);
    value["what"] = json!("room protocol capture of bundles, conflicts and decisions (Story 28.4)");
    value["files"] = json!([
        "genesis.json",
        "entries.json",
        "projection.json",
        "orders.json"
    ]);
    value
}

#[test]
#[ignore = "a deliberate capture: scripts/capture-room-wire-decide.sh sets RUSTAIN_CAPTURE_ROOM_WIRE"]
fn capture_decide_wire() {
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
    let entries: Vec<VerifiedEntry> = scene.iter().map(|item| item.entry.clone()).collect();
    write_json(&out, "manifest.json", &manifest_of());
    write_json(&out, "genesis.json", &genesis_vector(&scene));
    write_json(&out, "entries.json", &entries_fixture(&scene));
    write_json(
        &out,
        "projection.json",
        &summary6(&fold_at(VERSION, &entries), &labels_of(&scene)),
    );
    write_json(&out, "orders.json", &orders_fixture(&races));
}

// ── the check ─────────────────────────────────────────────────────────────────────────────────

fn check_entries6(dir: &Path) -> Vec<VerifiedEntry> {
    let fixture = read_json(dir, "entries.json");
    let mut kinds = BTreeSet::new();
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
            item["author"].as_str().expect("author"),
            "{label}"
        );
        assert_eq!(entry.entry().v, VERSION, "{label}");
        kinds.insert(kind_name(&entry));
        verified.push(entry);
    }
    for kind in ["bundle", "bundleaccept", "decision", "sendback"] {
        assert!(kinds.contains(kind), "the capture holds a {kind}");
    }
    verified
}

fn labels_from(dir: &Path, entries: &[VerifiedEntry]) -> Vec<(String, EntryHash)> {
    read_json(dir, "entries.json")["entries"]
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
        .collect()
}

fn check_projection6(dir: &Path, entries: &[VerifiedEntry]) {
    let labels = labels_from(dir, entries);
    let expected = read_json(dir, "projection.json");
    assert_eq!(
        summary6(&fold_at(VERSION, entries), &labels),
        expected,
        "the entries fold to the pinned projection"
    );
    assert_eq!(expected["send_backs"], json!(1));
    assert_eq!(expected["bundles"].as_array().expect("bundles").len(), 2);
    assert_eq!(
        expected["decisions"].as_array().expect("decisions").len(),
        2
    );
    assert_eq!(
        expected["disagreements"]
            .as_array()
            .expect("disagreements")
            .len(),
        1
    );
    // The fold does not depend on arrival order: reversed, rotated and interleaved.
    let rest = &entries[1..];
    let mut orders: Vec<Vec<VerifiedEntry>> = vec![rest.iter().rev().cloned().collect()];
    for shift in [1, 5, 11] {
        let mut rotated = rest.to_vec();
        rotated.rotate_left(shift % rest.len());
        orders.push(rotated);
    }
    for order in orders {
        let mut all = vec![entries[0].clone()];
        all.extend(order);
        assert_eq!(
            summary6(&fold_at(VERSION, &all), &labels),
            expected,
            "an arrival order changed the projection"
        );
    }
}

fn check_orders6(dir: &Path) {
    let fixture = read_json(dir, "orders.json");
    let races = fixture["races"].as_array().expect("races");
    let names: Vec<&str> = races
        .iter()
        .map(|race| race["name"].as_str().expect("name"))
        .collect();
    assert_eq!(names, ["creator_against_coop", "accept_against_send_back"]);
    let entries = read_json(dir, "entries.json");
    for race in races {
        let name = race["name"].as_str().expect("name");
        let mut verified = Vec::new();
        let mut labels = Vec::new();
        for label in race["prefix"].as_array().expect("prefix") {
            let label = label.as_str().expect("a label");
            let item = entries["entries"]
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
                summary6(&fold_at(VERSION, &all), &labels),
                race["projection"],
                "{name}: arrival order {order:?} folds to the pinned projection"
            );
        }
    }
}

#[test]
fn decide_wire_fixtures_hold() {
    let dir = fixtures_root().join(DIR);
    let version = check_manifest(&dir);
    assert_eq!(version, VERSION);
    check_genesis(&dir, version);
    let entries = check_entries6(&dir);
    check_projection6(&dir, &entries);
    check_orders6(&dir);
}
