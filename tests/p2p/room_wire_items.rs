//! Story 28.3 (I10): the work of the room (profile version 5) captured once and pinned.
//!
//! `tests/fixtures/room_wire/items-v5/` is the counterpart of `outlives-v3/` for the profile that
//! adds items, takes, releases, contributions and the answer to a discussion's close proposal,
//! and the frames that fetch a contribution's body from its producer. From fixed seeds and a
//! fixed clock it holds:
//!
//! - `manifest.json`, `genesis.json`, `entries.json`: as in `v1/`, for a room with three items,
//!   two takes, a message about an item, a close proposal and its answer, three contributions
//!   (one superseding another), a release, an opener's close and a removal that gives an item
//!   back;
//! - `projection.json`: what those entries fold to, with the items (opener, holder, discussion)
//!   and the contributions;
//! - `orders.json`: the two races of the work (two agents taking one item; an opener's close of
//!   a discussion against its holder's contribution), each folded in both arrival orders to
//!   one projection;
//! - `frames.json`: item, take, release, contribution and discussion_close entries as pushed,
//!   a `fetch`, the two chunks of a `body` and, last, the two frames that never arrive: a fetch
//!   to a producer that went offline and the last chunk of a transfer whose receiver went
//!   away; those two are recorded with the outcome `unreachable` (a name this harness gives
//!   them, not a normalised field);
//! - `refusals.json`: what a real producer host (its artifact store holding a posted body)
//!   answers a fetch from a member, a stranger, a removed member and a stranger to the room.
//!
//! The capture is a deliberate act (`scripts/capture-room-wire-items.sh`); the ordinary test
//! `items_wire_fixtures_hold` reads the directory and proves that today's code decodes,
//! re-encodes and folds what is there to the same bytes and the same projections.

use std::collections::BTreeSet;

use rustain::adapters::artifact::FileSystemArtifactStore;
use rustain::adapters::shared_room::{
    AgentWork, ChatBodyV5, CloseProposalBody, CloseReason, ContributionBody, DiscussionCloseBody,
    DiscussionState, ItemBody, ItemState, NewItem, Product, ReleaseBody, TakeBody,
};
use rustain::domain::models::{
    AgentId, ArtifactId, ArtifactKind, CapabilityTokenId, EvidenceArtifactDraft, HostBinding,
};
use rustain::domain::ports::ArtifactStore;

use super::outlives_capture::{Race, create_at, descriptor_at, fold_at, put_as, replica, summary3};
use super::*;

const VERSION: u16 = 5;
const ITEMS_DIR: &str = "items-v5";

/// The two bodies the scene's contributions mark: plain bytes, fixed here.
const PARSER_BODY: &[u8] = b"--- a/src/parser.rs\n+++ b/src/parser.rs\n@@ -40,1 +40,1 @@\n-    for i in 0..=len {\n+    for i in 0..len {\n";
const LEXER_BODY: &[u8] =
    b"The lexer drops the last token when the input has no trailing newline.\n";
const LEXER_BODY_AGAIN: &[u8] =
    b"The lexer drops the last token when the input ends inside a string.\n";

// ── the scene: one room, every entry kind of version 5 ────────────────────────────────────────

struct Scene5 {
    store: RoomStore,
    terms: rustain::adapters::shared_room::Terms,
    tick: u64,
    out: Vec<Labeled>,
}

impl Scene5 {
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

    /// Kira invites `role` and appends the join the invitee's acceptance asks for.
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
}

fn take_body(item: &EntryHash) -> Value {
    TakeBody { item: *item }.to_value().expect("take body")
}

fn release_body(item: &EntryHash) -> Value {
    ReleaseBody { item: *item }
        .to_value()
        .expect("release body")
}

fn contribution_of(
    item: &EntryHash,
    body: &[u8],
    summary: &str,
    product: Product,
    touches: &[&str],
    supersedes: Option<EntryHash>,
) -> Value {
    ContributionBody {
        item: *item,
        content_hash: Hash32::of(body),
        size: u64::try_from(body.len()).expect("a short body"),
        summary: summary.to_owned(),
        product,
        touches: touches.iter().map(|path| (*path).to_owned()).collect(),
        repo: "a".repeat(40),
        supersedes,
        resolves: Vec::new(),
    }
    .to_value()
    .expect("contribution body")
}

/// Kira's room of version 5; Mina, Joon and Sam join; Kira posts three items; Mina's agent takes
/// the parser, Joon's the lexer, Sam's the old one; Joon says something about the parser; Kira
/// proposes to close the parser's discussion and keeps it open; Mina's agent contributes a patch
/// and her operator releases the item; Kira closes the lexer's discussion; Joon's agent
/// contributes a report and then a second that supersedes it; Kira removes Sam, which gives the
/// old item back. Entries are written through the real store, one second apart.
fn build_scene(data: &Path) -> Vec<Labeled> {
    let kira = role_signer("kira");
    let genesis = create_at(data, "scene", &kira, VERSION);
    let terms = GenesisBody::from_value(&genesis.entry().body, VERSION)
        .expect("genesis body reads")
        .terms();
    let store = open(data, &genesis);
    let mut scene = Scene5 {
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
    scene.item("item.parser", "Fix the parser");
    scene.item("item.lexer", "Fix the lexer");
    scene.item("item.old", "Retire the old tokenizer");
    scene.take("mina", "take.mina", "item.parser");
    scene.take("sam", "take.sam", "item.old");
    let parser = scene.hash("item.parser");
    scene.operator(
        "joon",
        "chat.parser",
        Kind::Chat,
        ChatBodyV5 {
            text: "the failing case is on line 40".to_owned(),
            names: vec![role_peer("mina")],
            reply_to: None,
            item: Some(parser),
        }
        .to_value()
        .expect("chat body"),
    );
    scene.operator(
        "kira",
        "proposal.parser",
        Kind::CloseProposal,
        CloseProposalBody {
            discussion: parser,
            note: Some("nothing is left to say".to_owned()),
        }
        .to_value()
        .expect("proposal body"),
    );
    let proposal = scene.hash("proposal.parser");
    scene.operator(
        "kira",
        "keep.parser",
        Kind::DiscussionClose,
        DiscussionCloseBody {
            item: parser,
            proposal: Some(proposal),
            kept: true,
        }
        .to_value()
        .expect("close body"),
    );
    scene.agent(
        "mina",
        "contribution.parser",
        Kind::Contribution,
        contribution_of(
            &parser,
            PARSER_BODY,
            "stop the loop one short",
            Product::Patch,
            &["src/parser.rs"],
            None,
        ),
    );
    scene.operator(
        "mina",
        "release.parser",
        Kind::Release,
        release_body(&parser),
    );
    scene.take("joon", "take.joon", "item.lexer");
    let lexer = scene.hash("item.lexer");
    scene.operator(
        "kira",
        "close.lexer",
        Kind::DiscussionClose,
        DiscussionCloseBody {
            item: lexer,
            proposal: None,
            kept: false,
        }
        .to_value()
        .expect("close body"),
    );
    scene.agent(
        "joon",
        "contribution.lexer",
        Kind::Contribution,
        contribution_of(
            &lexer,
            LEXER_BODY,
            "the lexer drops a token",
            Product::Report,
            &[],
            None,
        ),
    );
    let first = scene.hash("contribution.lexer");
    scene.agent(
        "joon",
        "contribution.lexer.again",
        Kind::Contribution,
        contribution_of(
            &lexer,
            LEXER_BODY_AGAIN,
            "the lexer drops a token, a better account",
            Product::Report,
            &[],
            Some(first),
        ),
    );
    scene.operator(
        "kira",
        "remove.sam",
        Kind::Remove,
        RemoveBody {
            target: role_peer("sam"),
        }
        .to_value()
        .expect("remove body"),
    );
    scene.out
}

// ── the two races of the work, each folded in both arrival orders ─────────────────────────────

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

    // Mina's and Joon's agents take the lexer while apart.
    let prefix = upto("take.sam");
    let lexer = labelled(scene, "item.lexer").hash();
    let mut mina_copy = replica(&base.join("race1-mina"), "race1-mina", &entries(&prefix));
    let mut joon_copy = replica(&base.join("race1-joon"), "race1-joon", &entries(&prefix));
    let by_mina = put_as(
        &mut mina_copy,
        "mina",
        "take.lexer.mina",
        BASE_MS + 100_000,
        Actor::Agent,
        Kind::Take,
        take_body(&lexer),
    );
    let by_joon = put_as(
        &mut joon_copy,
        "joon",
        "take.lexer.joon",
        BASE_MS + 100_000,
        Actor::Agent,
        Kind::Take,
        take_body(&lexer),
    );
    out.push(Race {
        name: "concurrent_takes",
        prefix,
        first: by_mina,
        second: by_joon,
    });

    // Kira closes the lexer's discussion while its holder's agent, who has not heard, posts.
    let prefix = upto("take.joon");
    let lexer = labelled(scene, "item.lexer").hash();
    let mut kira_copy = replica(&base.join("race2-kira"), "race2-kira", &entries(&prefix));
    let mut joon_copy = replica(&base.join("race2-joon"), "race2-joon", &entries(&prefix));
    let close = put_as(
        &mut kira_copy,
        "kira",
        "close.lexer.race",
        BASE_MS + 100_000,
        Actor::Operator,
        Kind::DiscussionClose,
        DiscussionCloseBody {
            item: lexer,
            proposal: None,
            kept: false,
        }
        .to_value()
        .expect("close body"),
    );
    let given = put_as(
        &mut joon_copy,
        "joon",
        "contribution.lexer.race",
        BASE_MS + 100_000,
        Actor::Agent,
        Kind::Contribution,
        contribution_of(
            &lexer,
            LEXER_BODY,
            "the lexer drops a token",
            Product::Report,
            &[],
            None,
        ),
    );
    out.push(Race {
        name: "close_against_contribution",
        prefix,
        first: close,
        second: given,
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

/// The version 1 to 4 summary, and what the work adds: the items with who holds them and what
/// became of their discussion, and the contributions.
fn summary5(projection: &Projection, labels: &[(String, EntryHash)]) -> Value {
    let mut value = summary3(projection, labels);
    value["items"] = json!(
        projection
            .items()
            .iter()
            .map(|item| {
                let state = match &item.state {
                    ItemState::Open => json!("open"),
                    ItemState::Taken { holder, take } => json!({
                        "taken": { "holder": role_of(holder), "take": name_of(labels, take) }
                    }),
                    ItemState::Contributed {
                        holder,
                        contribution,
                    } => json!({
                        "contributed": {
                            "holder": role_of(holder),
                            "contribution": name_of(labels, contribution),
                        }
                    }),
                };
                let discussion = match item.discussion {
                    DiscussionState::Open => json!("open"),
                    DiscussionState::Closed { by, reason } => json!({
                        "closed": {
                            "by": name_of(labels, &by),
                            "reason": match reason {
                                CloseReason::Opener => "opener",
                                CloseReason::Contribution => "contribution",
                                CloseReason::Length => "length",
                                CloseReason::Budget => "budget",
                            },
                        }
                    }),
                };
                json!({
                    "entry": name_of(labels, &item.entry),
                    "opener": role_of(&item.opener),
                    "domain": item.domain,
                    "title": item.title,
                    "state": state,
                    "discussion": discussion,
                })
            })
            .collect::<Vec<_>>()
    );
    value["contributions"] = json!(
        projection
            .contributions()
            .iter()
            .map(|given| json!({
                "entry": name_of(labels, &given.entry),
                "author": role_of(&given.author),
                "item": name_of(labels, &given.item),
                "content_hash": given.content_hash.to_hex(),
                "size": given.size,
                "summary": given.summary,
                "product": format!("{:?}", given.product).to_lowercase(),
                "touches": given.touches,
                "supersedes": given.supersedes.as_ref().map(|earlier| name_of(labels, earlier)),
                "live": given.live,
            }))
            .collect::<Vec<_>>()
    );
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
                summary5(&fold_at(VERSION, &all), &labels)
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

/// A frame and what must happen before it is sent: a host that goes away first.
struct Spec5 {
    spec: Spec,
    /// The receiver that is shut down just before this frame is sent.
    down_first: Option<&'static str>,
}

fn specs(scene: &[Labeled]) -> Vec<Spec5> {
    let room = scene[0].entry.room_id();
    let to = |role: &str, op: RoomOp| RoomRequest {
        version: VERSION,
        room,
        to: role_peer(role),
        op,
    };
    let push = |label: &str| RoomOp::Push {
        entries: vec![bytes_of(labelled(scene, label))],
    };
    let hash = Hash32::of(PARSER_BODY);
    let (first, last) = PARSER_BODY.split_at(PARSER_BODY.len() / 2);
    let plain = |name: &'static str, op: &'static str, sender, receiver, request| Spec5 {
        spec: Spec {
            name,
            op,
            sender,
            receiver,
            request,
        },
        down_first: None,
    };
    vec![
        plain(
            "room.push.item",
            "push",
            "kira",
            "mina",
            to("mina", push("item.parser")),
        ),
        plain(
            "room.push.take",
            "push",
            "mina",
            "kira",
            to("kira", push("take.mina")),
        ),
        plain(
            "room.push.take.concurrent",
            "push",
            "joon",
            "kira",
            to("kira", push("take.joon")),
        ),
        plain(
            "room.push.release",
            "push",
            "mina",
            "kira",
            to("kira", push("release.parser")),
        ),
        plain(
            "room.push.contribution",
            "push",
            "mina",
            "joon",
            to("joon", push("contribution.parser")),
        ),
        plain(
            "room.push.contribution.superseding",
            "push",
            "joon",
            "kira",
            to("kira", push("contribution.lexer.again")),
        ),
        plain(
            "room.push.discussion_close.kept",
            "push",
            "kira",
            "mina",
            to("mina", push("keep.parser")),
        ),
        plain(
            "room.push.discussion_close.closed",
            "push",
            "kira",
            "joon",
            to("joon", push("close.lexer")),
        ),
        plain(
            "room.fetch",
            "fetch",
            "joon",
            "mina",
            to("mina", RoomOp::Fetch { hash }),
        ),
        plain(
            "room.body.first",
            "body",
            "mina",
            "joon",
            to(
                "joon",
                RoomOp::Body {
                    hash,
                    seq: 0,
                    last: false,
                    bytes: first.to_vec(),
                },
            ),
        ),
        // The receiver of the transfer goes away between two chunks: the last never arrives.
        Spec5 {
            spec: Spec {
                name: "room.body.last.interrupted",
                op: "body",
                sender: "mina",
                receiver: "joon",
                request: to(
                    "joon",
                    RoomOp::Body {
                        hash,
                        seq: 1,
                        last: true,
                        bytes: last.to_vec(),
                    },
                ),
            },
            down_first: Some("joon"),
        },
        // The producer is offline when the fetch is sent.
        Spec5 {
            spec: Spec {
                name: "room.fetch.producer_offline",
                op: "fetch",
                sender: "joon",
                receiver: "mina",
                request: to("mina", RoomOp::Fetch { hash }),
            },
            down_first: Some("mina"),
        },
    ]
}

/// Every spec sent over real iroh QUIC to a receiver bound for the room, in order.
async fn capture_specs(specs: Vec<Spec5>) -> Value {
    let mut receivers: BTreeMap<&str, Receiver> = BTreeMap::new();
    for item in &specs {
        let role = item.spec.receiver;
        if !receivers.contains_key(role) {
            receivers.insert(role, receiver(role).await);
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
    for item in &specs {
        let role = item.spec.sender;
        if !senders.contains_key(role) {
            let transport = IrohPeerTransport::bind(
                signing_key(role_seed(role)).to_bytes(),
                addresses.clone(),
                &RelayMode::Disabled,
            )
            .await
            .expect("bind sender");
            senders.insert(role, Arc::new(transport));
        }
    }
    let mut down: BTreeSet<&str> = BTreeSet::new();
    let mut positions: HashMap<(&str, &str), FeedPosition> = HashMap::new();
    let mut records = Vec::new();
    for (index, item) in specs.iter().enumerate() {
        let spec = &item.spec;
        if let Some(role) = item.down_first {
            receivers[role].shutdown.cancel();
            receivers[role]
                .transport
                .shutdown()
                .await
                .expect("shutdown receiver");
            down.insert(role);
        }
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
        let unreachable = down.contains(spec.receiver);
        let verdict = if unreachable {
            // Whatever the transport says to a frame for a host that is gone, the frame
            // never arrived: a short bound, and the outcome is the harness's `unreachable`.
            let _ = tokio::time::timeout(Duration::from_secs(4), async {
                let _ = transport.dial(&target).await;
                transport.send_to(&target, envelope.clone()).await
            })
            .await;
            FrameVerdict::unanswered()
        } else {
            transport.dial(&target).await.expect("dial the receiver");
            in_time(transport.send_to(&target, envelope.clone()))
                .await
                .expect("the connection carries the frame")
        };
        let received = if unreachable {
            None
        } else {
            receivers[spec.receiver].ops.texts.lock().pop()
        };
        if verdict.outcome() == FrameOutcome::Accepted {
            positions.insert((spec.sender, spec.receiver), after(&envelope));
        }
        let mut record = frame_record(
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
        );
        if unreachable {
            record["reply"] = json!({ "outcome": "unreachable", "answer": null });
        }
        records.push(record);
    }
    for (role, host) in &receivers {
        host.shutdown.cancel();
        if !down.contains(role) {
            host.transport.shutdown().await.expect("shutdown receiver");
        }
    }
    for transport in senders.values() {
        transport.shutdown().await.expect("shutdown sender");
    }
    Value::Array(records)
}

// ── the refusals of a real producer ───────────────────────────────────────────────────────────

/// A report of `body` in the artifact store of `space`.
async fn stored(space: &Path, body: &[u8]) -> ArtifactId {
    FileSystemArtifactStore::new(space)
        .put(
            EvidenceArtifactDraft {
                kind: ArtifactKind::Evidence,
                producer: AgentId::new(),
                authority: CapabilityTokenId::nil(),
                provenance: Vec::new(),
                depends_on: Vec::new(),
                review: None,
                host: HostBinding::new("host", "workspace"),
            },
            body,
        )
        .await
        .expect("the artifact is stored")
        .id
}

/// One sender's connection to the producer, with the feed position of its frames.
struct Asker {
    transport: Arc<IrohPeerTransport>,
    signer: AgentSigner,
    next: FeedPosition,
    producer: PeerId,
}

impl Asker {
    async fn connect(role: &str, producer: &Host) -> Self {
        let transport = Arc::new(
            IrohPeerTransport::bind(
                signing_key(role_seed(role)).to_bytes(),
                HashMap::from([(
                    producer.id.clone(),
                    producer
                        .transport
                        .local_address()
                        .expect("producer address"),
                )]),
                &RelayMode::Disabled,
            )
            .await
            .expect("bind asker"),
        );
        transport.dial(&producer.id).await.expect("dial producer");
        Self {
            transport,
            signer: role_signer(role),
            next: FeedPosition::start(),
            producer: producer.id.clone(),
        }
    }

    async fn send(&mut self, envelope: AgentEnvelope<Value>) -> FrameVerdict {
        let verdict = in_time(self.transport.send_to(&self.producer, envelope.clone()))
            .await
            .expect("the connection carries the frame");
        if verdict.outcome() == FrameOutcome::Accepted {
            self.next = after(&envelope);
        }
        verdict
    }
}

#[allow(clippy::too_many_arguments)]
async fn ask(
    asker: &mut Asker,
    records: &mut Vec<Value>,
    name: &str,
    role: &str,
    room: RoomId,
    to: &PeerId,
    op: RoomOp,
    nonce_index: usize,
) {
    let position = asker.next.clone();
    let nonce = nonce_of(nonce_index);
    let op_name = match op {
        RoomOp::Fetch { .. } => "fetch",
        _ => "pull",
    };
    let request = RoomRequest {
        version: VERSION,
        room,
        to: to.clone(),
        op,
    };
    let envelope = encode_link_with_nonce(&asker.signer, &request, &position, NOW_MS, nonce)
        .expect("the frame encodes");
    let verdict = asker.send(envelope.clone()).await;
    records.push(frame_record(
        name,
        op_name,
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

/// Kira's host produces a body; the others ask for it.
async fn capture_refusals() -> Value {
    let disk = Disk::new(role_seed("kira"), &[role_seed("pat")]);
    let kira = role_signer("kira");
    let genesis = create_at(&disk.data(), "refusals5", &kira, VERSION);
    let room = genesis.room_id();
    let terms = GenesisBody::from_value(&genesis.entry().body, VERSION)
        .expect("genesis body reads")
        .terms();
    for role in ["mina", "joon", "sam"] {
        let member = role_signer(role);
        let mut store = open(&disk.data(), &genesis);
        let invite = put_as(
            &mut store,
            "kira",
            "invite",
            5,
            Actor::Operator,
            Kind::Invite,
            InviteBody {
                invitee: member.identity().peer_id.clone(),
                invitee_key: URL_SAFE_NO_PAD.encode(&member.identity().public_key),
                invitee_relay: None,
                terms_digest: terms.digest(),
                issued_ms: 5,
            }
            .to_value()
            .expect("invite body"),
        );
        let acceptance = sign_acceptance(
            &member,
            VERSION,
            UnsignedAcceptance {
                invite: invite.entry.hash(),
                terms_digest: terms.digest(),
                descriptor: descriptor_at(role, VERSION),
            },
        )
        .expect("acceptance signs");
        put_as(
            &mut store,
            "kira",
            "join",
            6,
            Actor::Operator,
            Kind::Join,
            JoinBody { acceptance }.to_value().expect("join body"),
        );
    }
    let host = boot(&disk).await;
    let space = tempfile::tempdir().expect("workspace");
    assert!(host.host.bind_workspace(space.path().to_path_buf()));
    assert!(
        host.host
            .bind_artifacts(Arc::new(FileSystemArtifactStore::new(space.path())))
    );

    // The producer's agent posts an item, takes it and posts a body.
    let work = |work: AgentWork| {
        let host = Arc::clone(&host.host);
        async move {
            tokio::task::spawn_blocking(move || host.agent_work("refusals5", work))
                .await
                .expect("a worker")
                .expect("the work is accepted")
        }
    };
    let posted = work(AgentWork::PostItem(NewItem {
        domain: "docs".to_owned(),
        title: "Fix the parser".to_owned(),
    }))
    .await;
    work(AgentWork::Take { item: posted.item }).await;
    let artifact = stored(space.path(), PARSER_BODY).await;
    work(AgentWork::Contribute {
        item: posted.item,
        artifact,
        summary: "stop the loop one short".to_owned(),
        product: Product::Report,
        resolves: None,
    })
    .await;
    let body_hash = host
        .host
        .read_room(&room, |store| {
            store
                .projected()
                .contributions()
                .first()
                .map(|given| given.content_hash)
        })
        .expect("the room is held")
        .expect("the producer posted a contribution");
    assert_eq!(body_hash, Hash32::of(PARSER_BODY));

    let producer = host.id.clone();
    let elsewhere = role_peer("joon");
    let mut records = Vec::new();
    let mut joon = Asker::connect("joon", &host).await;
    let mut mina = Asker::connect("mina", &host).await;
    let mut sam = Asker::connect("sam", &host).await;
    let mut pat = Asker::connect("pat", &host).await;
    let mut zed = Asker::connect("zed", &host).await;
    let fetch = |hash: Hash32| RoomOp::Fetch { hash };
    let nothing = Hash32::of(b"nothing was ever posted under this hash");
    let nowhere = RoomId::from_hash(Hash32::of(b"no such room"));

    ask(
        &mut joon,
        &mut records,
        "member",
        "joon",
        room,
        &producer,
        fetch(body_hash),
        1,
    )
    .await;
    ask(
        &mut mina,
        &mut records,
        "unknown_hash",
        "mina",
        room,
        &producer,
        fetch(nothing),
        2,
    )
    .await;
    ask(
        &mut sam,
        &mut records,
        "member_before_removal",
        "sam",
        room,
        &producer,
        RoomOp::Pull(Pull {
            feeds: Vec::new(),
            hashes: vec![genesis.hash()],
            max_objects: 8,
            max_bytes: 1024,
        }),
        3,
    )
    .await;
    remove(&disk.data(), &genesis, &kira, &role_peer("sam"));
    ask(
        &mut sam,
        &mut records,
        "removed",
        "sam",
        room,
        &producer,
        fetch(body_hash),
        4,
    )
    .await;
    ask(
        &mut pat,
        &mut records,
        "paired_stranger",
        "pat",
        room,
        &producer,
        fetch(body_hash),
        5,
    )
    .await;
    ask(
        &mut zed,
        &mut records,
        "unadmitted",
        "zed",
        room,
        &producer,
        fetch(body_hash),
        6,
    )
    .await;
    ask(
        &mut joon,
        &mut records,
        "unknown_room",
        "joon",
        nowhere,
        &producer,
        fetch(body_hash),
        7,
    )
    .await;
    ask(
        &mut mina,
        &mut records,
        "wrong_destination",
        "mina",
        room,
        &elsewhere,
        fetch(body_hash),
        8,
    )
    .await;

    for asker in [&joon, &mina, &sam, &pat, &zed] {
        asker.transport.shutdown().await.expect("shutdown asker");
    }
    host.stop().await;
    Value::Array(records)
}

// ── the capture ───────────────────────────────────────────────────────────────────────────────

fn manifest_of() -> Value {
    let mut value = manifest(VERSION);
    value["what"] = json!("room protocol capture of the work of the room (Story 28.3, I10)");
    value["files"] = json!([
        "genesis.json",
        "entries.json",
        "projection.json",
        "orders.json",
        "frames.json",
        "refusals.json"
    ]);
    value
}

#[tokio::test]
#[ignore = "a deliberate capture: scripts/capture-room-wire-items.sh sets RUSTAIN_CAPTURE_ROOM_WIRE"]
async fn capture_items_wire() {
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
        &summary5(&fold_at(VERSION, &entries), &labels_of(&scene)),
    );
    write_json(&out, "orders.json", &orders_fixture(&races));
    write_json(
        &out,
        "frames.json",
        &in_time(capture_specs(specs(&scene))).await,
    );
    write_json(
        &out,
        "refusals.json",
        &Box::pin(in_time(capture_refusals())).await,
    );
}

// ── the check ─────────────────────────────────────────────────────────────────────────────────

fn check_entries5(dir: &Path) -> Vec<VerifiedEntry> {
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
    assert_eq!(
        kinds.into_iter().collect::<Vec<_>>(),
        [
            "chat",
            "closeproposal",
            "contribution",
            "discussionclose",
            "genesis",
            "invite",
            "item",
            "join",
            "release",
            "remove",
            "take"
        ],
        "every entry kind of version 5 that the work uses has a fixture"
    );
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

fn check_projection5(dir: &Path, entries: &[VerifiedEntry]) {
    let labels = labels_from(dir, entries);
    let expected = read_json(dir, "projection.json");
    assert_eq!(
        summary5(&fold_at(VERSION, entries), &labels),
        expected,
        "the entries fold to the pinned projection"
    );
    assert_eq!(expected["items"].as_array().expect("items").len(), 3);
    assert_eq!(
        expected["contributions"]
            .as_array()
            .expect("contributions")
            .len(),
        3
    );
    // The fold does not depend on arrival order: reversed, rotated and interleaved.
    let rest = &entries[1..];
    let mut orders: Vec<Vec<VerifiedEntry>> = vec![rest.iter().rev().cloned().collect()];
    for shift in [1, 5, 11] {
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
        assert_eq!(
            summary5(&fold_at(VERSION, &all), &labels),
            expected,
            "an arrival order changed the projection"
        );
    }
}

fn check_orders5(dir: &Path) {
    let fixture = read_json(dir, "orders.json");
    let races = fixture["races"].as_array().expect("races");
    let names: Vec<&str> = races
        .iter()
        .map(|race| race["name"].as_str().expect("name"))
        .collect();
    assert_eq!(names, ["concurrent_takes", "close_against_contribution"]);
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
                summary5(&fold_at(VERSION, &all), &labels),
                race["projection"],
                "{name}: arrival order {order:?} folds to the pinned projection"
            );
        }
    }
}

/// The answers a real producer gave, by case: a recapture that changes one is a decision.
fn check_refusal_answers(dir: &Path) {
    let frames = read_json(dir, "refusals.json");
    let answers: Vec<(String, String, Option<String>)> = frames
        .as_array()
        .expect("frames")
        .iter()
        .map(|frame| {
            (
                frame["name"].as_str().expect("name").to_owned(),
                frame["reply"]["outcome"]
                    .as_str()
                    .expect("outcome")
                    .to_owned(),
                frame["reply"]["answer"].as_str().map(str::to_owned),
            )
        })
        .collect();
    let expect = |name: &str, outcome: &str, answer: Option<&str>| {
        (
            name.to_owned(),
            outcome.to_owned(),
            answer.map(str::to_owned),
        )
    };
    assert_eq!(
        answers,
        [
            expect("member", "accepted", Some("accepted")),
            expect("unknown_hash", "accepted", Some("refused:unknown_body")),
            expect("member_before_removal", "accepted", Some("accepted")),
            expect("removed", "accepted", Some("refused:not_member")),
            expect("paired_stranger", "accepted", Some("refused:not_member")),
            expect("unadmitted", "unanswered", None),
            expect("unknown_room", "accepted", Some("refused:not_member")),
            expect(
                "wrong_destination",
                "accepted",
                Some("refused:not_for_this_host")
            ),
        ]
    );
}

#[test]
fn items_wire_fixtures_hold() {
    let dir = fixtures_root().join(ITEMS_DIR);
    let version = check_manifest(&dir);
    assert_eq!(version, VERSION);
    check_genesis(&dir, version);
    let entries = check_entries5(&dir);
    check_projection5(&dir, &entries);
    check_orders5(&dir);
    check_frames(&dir, "frames.json");
    let names: Vec<String> = read_json(&dir, "frames.json")
        .as_array()
        .expect("frames")
        .iter()
        .map(|frame| frame["name"].as_str().expect("name").to_owned())
        .collect();
    assert_eq!(
        names,
        [
            "room.push.item",
            "room.push.take",
            "room.push.take.concurrent",
            "room.push.release",
            "room.push.contribution",
            "room.push.contribution.superseding",
            "room.push.discussion_close.kept",
            "room.push.discussion_close.closed",
            "room.fetch",
            "room.body.first",
            "room.body.last.interrupted",
            "room.fetch.producer_offline",
        ]
    );
    let frames = read_json(&dir, "frames.json");
    let unreachable: Vec<&str> = frames
        .as_array()
        .expect("frames")
        .iter()
        .filter(|frame| frame["reply"]["outcome"] == "unreachable")
        .map(|frame| frame["name"].as_str().expect("name"))
        .collect();
    assert_eq!(
        unreachable,
        ["room.body.last.interrupted", "room.fetch.producer_offline"]
    );
    check_frames(&dir, "refusals.json");
    check_refusal_answers(&dir);
}
