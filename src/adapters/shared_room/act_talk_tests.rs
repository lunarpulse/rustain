//! The host's side of talk (Story 28.2, U3): what the writer posts and names, the mediator,
//! what the agent may say through its tool, the evidence of a wake, what the operator shares,
//! and what the view carries.

use std::sync::Arc;

use arc_swap::ArcSwap;
use serde_json::Value;

use super::object::{
    Actor, ChatBodyV2, GenesisBody, Hash32, MemberDescriptor, UnsignedAcceptance, UnsignedEntry,
    VerifiedEntry, WakeClass, sign_acceptance, sign_entry, verify_entry,
};
use super::profile::Kind;
use super::tests::{invite_body, join_body, signer, tokens};
use super::view::{PostKind, ViewAudience};
use super::{AgentSay, EntryHash, RoomAction, RoomHost, RoomId, RoomRefusal, RoomStore};
use crate::adapters::rap::AgentSigner;
use crate::domain::clock::MockClock;
use crate::domain::models::conversation_delivery::WriterLease;
use crate::domain::models::{AppConfig, PeerId};

fn descriptor(label: &str) -> MemberDescriptor {
    MemberDescriptor {
        agent_name: format!("{label}-agent"),
        domain: "docs".to_owned(),
        operator_label: label.to_owned(),
        home_relay: None,
        own_limit: tokens(5_000),
        supported_versions: vec![1, 2],
    }
}

/// One feed of the room, written by hand at the talk profile.
struct Feed {
    signer: AgentSigner,
    room: RoomId,
    membership: Hash32,
    last: Option<VerifiedEntry>,
}

impl Feed {
    fn push(
        &mut self,
        deps: &[&VerifiedEntry],
        actor: Actor,
        kind: Kind,
        body: Value,
    ) -> VerifiedEntry {
        let seq = self.last.as_ref().map_or(0, |last| last.entry().seq + 1);
        let mut hashes: Vec<EntryHash> = deps.iter().map(|dep| dep.hash()).collect();
        hashes.sort();
        let signed = sign_entry(
            &self.signer,
            UnsignedEntry {
                v: 2,
                room: Some(self.room),
                author: self.signer.identity().peer_id.clone(),
                membership: Some(self.membership),
                seq,
                prev: self.last.as_ref().map(VerifiedEntry::hash),
                deps: hashes,
                actor,
                at_ms: seq + 10,
                kind,
                body,
            },
        )
        .expect("entry signs");
        let entry = verify_entry(signed.as_bytes()).expect("entry verifies");
        self.last = Some(entry.clone());
        entry
    }

    /// A message of the talk profile, as an operator, naming at most one member.
    fn say(
        &mut self,
        deps: &[&VerifiedEntry],
        text: &str,
        name: Option<&PeerId>,
        reply_to: Option<EntryHash>,
    ) -> VerifiedEntry {
        let body = ChatBodyV2 {
            text: text.to_owned(),
            names: name.cloned().into_iter().collect(),
            reply_to,
        }
        .to_value()
        .expect("chat body encodes");
        self.push(deps, Actor::Operator, Kind::Chat, body)
    }
}

/// A room of the talk profile: Kira creates it, Mina joins, and this host is one of the two.
struct Talk {
    _data: tempfile::TempDir,
    host: RoomHost,
    room: RoomId,
    session: &'static str,
    kira: Feed,
    mina: Feed,
}

fn store_identity(data: &std::path::Path, seed: u8) {
    use ed25519_dalek::pkcs8::EncodePrivateKey as _;
    use std::os::unix::fs::PermissionsExt as _;
    let der = ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
        .to_pkcs8_der()
        .expect("the key encodes");
    let path = data.join("peer-identity.pkcs8.der");
    std::fs::write(&path, der.as_bytes()).expect("the key is stored");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("the key is private");
}

/// `host_seed` 1 makes this host Kira's (the creator), 2 makes it Mina's.
fn talk(host_seed: u8) -> Talk {
    let data = tempfile::tempdir().expect("temp dir");
    store_identity(data.path(), host_seed);
    let mut config = AppConfig::default();
    config.rooms.enabled = true;
    let host = RoomHost::new(
        data.path().to_path_buf(),
        Arc::new(ArcSwap::from_pointee(config)),
        Arc::new(MockClock::at_wall_ms(1_000)),
        Arc::new(|_| true),
    );
    let kira = signer(1);
    let mina = signer(2);
    let root = {
        let body = GenesisBody {
            name: "Docs room".to_owned(),
            topic: "ship the docs".to_owned(),
            budget: tokens(100_000),
            creator: descriptor("Kira"),
        }
        .to_value()
        .expect("genesis body encodes");
        let signed = sign_entry(
            &kira,
            UnsignedEntry {
                v: 2,
                room: None,
                author: kira.identity().peer_id.clone(),
                membership: None,
                seq: 0,
                prev: None,
                deps: Vec::new(),
                actor: Actor::Operator,
                at_ms: 10,
                kind: Kind::Genesis,
                body,
            },
        )
        .expect("genesis signs");
        verify_entry(signed.as_bytes()).expect("genesis verifies")
    };
    let room = root.room_id();
    let terms = GenesisBody::from_value(&root.entry().body, 2)
        .expect("genesis body reads")
        .terms();
    let mut kira_feed = Feed {
        signer: kira,
        room,
        membership: *room.as_hash(),
        last: Some(root.clone()),
    };
    let session = if host_seed == 1 {
        "session-kira"
    } else {
        "session-mina"
    };
    RoomStore::create(data.path(), session, &root).expect("the room is created");
    let invite = kira_feed.push(
        &[],
        Actor::Operator,
        Kind::Invite,
        invite_body(&mina, &terms),
    );
    let accepted = sign_acceptance(
        &mina,
        2,
        UnsignedAcceptance {
            invite: invite.hash(),
            terms_digest: terms.digest(),
            descriptor: descriptor("Mina"),
        },
    )
    .expect("acceptance signs");
    let join = kira_feed.push(&[], Actor::Operator, Kind::Join, join_body(&accepted));
    host.ingest(&room, invite).expect("the invite is stored");
    host.ingest(&room, join.clone())
        .expect("the join is stored");
    let mina_feed = Feed {
        signer: mina,
        room,
        membership: *join.hash().as_hash(),
        last: None,
    };
    Talk {
        _data: data,
        host,
        room,
        session,
        kira: kira_feed,
        mina: mina_feed,
    }
}

impl Talk {
    fn kira_peer(&self) -> PeerId {
        self.kira.signer.identity().peer_id.clone()
    }

    fn mina_peer(&self) -> PeerId {
        self.mina.signer.identity().peer_id.clone()
    }

    fn lease() -> WriterLease {
        WriterLease::authenticated(1)
    }

    /// Kira's operator message naming Mina, stored on this host.
    fn kira_names_mina(&mut self, text: &str) -> EntryHash {
        let mina = self.mina_peer();
        let entry = self.kira.say(&[], text, Some(&mina), None);
        let hash = entry.hash();
        self.host.ingest(&self.room, entry).expect("stored");
        hash
    }

    fn stored(&self) -> usize {
        self.host
            .read_room(&self.room, |store| store.set().iter().count())
            .expect("the room reads")
    }

    fn view(&self) -> super::RoomView {
        self.host
            .view_for(self.session, ViewAudience::Writer)
            .expect("the view reads")
    }

    fn post(
        &self,
        text: &str,
        names: Vec<PeerId>,
        reply_to: Option<EntryHash>,
    ) -> Result<super::RoomView, RoomRefusal> {
        self.host.apply(
            &Self::lease(),
            self.session,
            RoomAction::Post {
                text: text.to_owned(),
                names,
                reply_to,
            },
        )
    }

    fn chat(text: &str, reply_to: Option<EntryHash>) -> AgentSay {
        AgentSay::Chat {
            text: text.to_owned(),
            names: Vec::new(),
            reply_to,
        }
    }
}

/// An agent speaks only to answer a message that named it, or as the mediator: otherwise
/// nothing is written, and the refusal says why.
#[test]
fn an_agent_that_was_not_named_is_refused_and_writes_nothing() {
    let mut room = talk(2);
    let before = room.stored();

    assert_eq!(
        room.host.agent_say(room.session, Talk::chat("hello", None)),
        Err(RoomRefusal::NotAddressed)
    );
    // An answer to a message that names nobody.
    let plain = room.kira.say(&[], "no one named", None, None);
    let plain_hash = plain.hash();
    room.host.ingest(&room.room, plain).expect("stored");
    let before = before + 1;
    assert_eq!(
        room.host
            .agent_say(room.session, Talk::chat("hello", Some(plain_hash))),
        Err(RoomRefusal::NotAddressed)
    );
    // An answer to nothing the room holds.
    let nothing = EntryHash::from_hash(Hash32::of(b"nothing"));
    assert_eq!(
        room.host
            .agent_say(room.session, Talk::chat("hello", Some(nothing))),
        Err(RoomRefusal::UnknownEntry)
    );
    // Only the mediator names.
    let naming = room.kira_names_mina("dev asks test");
    let kira = room.kira_peer();
    let named = AgentSay::Chat {
        text: "hello".to_owned(),
        names: vec![kira],
        reply_to: Some(naming),
    };
    assert_eq!(
        room.host.agent_say(room.session, named),
        Err(RoomRefusal::NotMediator)
    );
    assert_eq!(
        room.stored(),
        before + 1,
        "only Kira's own entries were stored"
    );
}

/// A named agent answers under its member identity, as an agent; at most four times.
#[test]
fn a_named_agent_answers_as_an_agent_at_most_four_times() {
    let mut room = talk(2);
    let naming = room.kira_names_mina("dev asks test");

    for round in 0..4 {
        let answer = room
            .host
            .agent_say(
                room.session,
                Talk::chat(&format!("answer {round}"), Some(naming)),
            )
            .expect("the named agent answers");
        let (author, actor) = room
            .host
            .read_room(&room.room, |store| {
                let held = store
                    .set()
                    .iter()
                    .find(|held| held.hash() == answer)
                    .expect("the answer is stored");
                (held.entry().author.clone(), held.entry().actor)
            })
            .expect("reads");
        assert_eq!((author, actor), (room.mina_peer(), Actor::Agent));
    }
    assert_eq!(
        room.host
            .agent_say(room.session, Talk::chat("one more", Some(naming))),
        Err(RoomRefusal::NotAddressed)
    );
    let view = room.view();
    let answers: Vec<_> = view
        .posts
        .iter()
        .filter(|post| post.actor == Actor::Agent)
        .collect();
    assert_eq!(answers.len(), 4);
    assert!(answers.iter().all(|post| post.reply_to == Some(naming)));
}

/// The mediator names, summarises and proposes; nobody else does. The creator's agent is the
/// mediator until the creator selects another member.
#[test]
fn the_mediator_names_summarises_and_proposes_and_the_creator_changes_it() {
    let room = talk(1);
    let mina = room.mina_peer();

    let opening = AgentSay::Chat {
        text: "test, what do you think?".to_owned(),
        names: vec![mina.clone()],
        reply_to: None,
    };
    let question = room
        .host
        .agent_say(room.session, opening)
        .expect("the mediator names without being named");
    let summary = room
        .host
        .agent_say(
            room.session,
            AgentSay::Summary {
                text: "we agree on the retries".to_owned(),
                covers: vec![question],
            },
        )
        .expect("the mediator summarises");
    let proposal = room
        .host
        .agent_say(
            room.session,
            AgentSay::Proposal {
                discussion: question,
                note: Some("nothing left to say".to_owned()),
            },
        )
        .expect("the mediator proposes");

    let view = room.view();
    let kinds: Vec<_> = view
        .posts
        .iter()
        .map(|post| (post.entry, post.kind))
        .collect();
    assert_eq!(
        kinds,
        [
            (question, PostKind::Chat),
            (summary, PostKind::Summary),
            (proposal, PostKind::Proposal)
        ]
    );
    let named = &view.posts[0];
    assert_eq!(named.names, vec![mina.clone()]);
    assert_eq!(
        view.posts[2].reply_to,
        Some(question),
        "the proposal names its discussion"
    );
    assert_eq!(view.posts[1].actor, Actor::Agent);
    let mediators: Vec<_> = view
        .members
        .iter()
        .filter(|member| member.mediator)
        .map(|member| member.peer.clone())
        .collect();
    assert_eq!(
        mediators,
        vec![room.kira_peer()],
        "the creator's agent by default"
    );

    // A summary of what is not in the room, a proposal about nothing.
    let nothing = EntryHash::from_hash(Hash32::of(b"nothing"));
    assert_eq!(
        room.host.agent_say(
            room.session,
            AgentSay::Summary {
                text: "x".to_owned(),
                covers: vec![nothing],
            }
        ),
        Err(RoomRefusal::UnknownEntry)
    );
    assert_eq!(
        room.host.agent_say(
            room.session,
            AgentSay::Proposal {
                discussion: nothing,
                note: None,
            }
        ),
        Err(RoomRefusal::UnknownDiscussion)
    );
    // A summary over 240 bytes is not written.
    assert_eq!(
        room.host.agent_say(
            room.session,
            AgentSay::Summary {
                text: "s".repeat(241),
                covers: Vec::new(),
            }
        ),
        Err(RoomRefusal::TextTooLong)
    );

    // Only the creator selects another mediator, and only a current member.
    let outsider = signer(9).identity().peer_id.clone();
    assert_eq!(
        room.host.apply(
            &Talk::lease(),
            room.session,
            RoomAction::Mediator {
                member: outsider,
                item: None,
            }
        ),
        Err(RoomRefusal::NameNotMember)
    );
    let view = room
        .host
        .apply(
            &Talk::lease(),
            room.session,
            RoomAction::Mediator {
                member: mina.clone(),
                item: None,
            },
        )
        .expect("the creator selects the mediator");
    let mediators: Vec<_> = view
        .members
        .iter()
        .filter(|member| member.mediator)
        .map(|member| member.peer.clone())
        .collect();
    assert_eq!(mediators, vec![mina]);
    // Kira's agent is no mediator now: it speaks only when named.
    assert_eq!(
        room.host
            .agent_say(room.session, Talk::chat("unsummoned", None)),
        Err(RoomRefusal::NotAddressed)
    );
    assert_eq!(
        room.host.agent_say(
            room.session,
            AgentSay::Summary {
                text: "x".to_owned(),
                covers: Vec::new(),
            }
        ),
        Err(RoomRefusal::NotMediator)
    );
}

/// A member's agent is no mediator and neither summarises nor proposes; a member does not
/// select the mediator.
#[test]
fn a_member_that_is_not_the_mediator_cannot_summarise_or_propose_or_select() {
    let mut room = talk(2);
    let naming = room.kira_names_mina("dev asks test");

    assert_eq!(
        room.host.agent_say(
            room.session,
            AgentSay::Summary {
                text: "x".to_owned(),
                covers: Vec::new(),
            }
        ),
        Err(RoomRefusal::NotMediator)
    );
    assert_eq!(
        room.host.agent_say(
            room.session,
            AgentSay::Proposal {
                discussion: naming,
                note: None,
            }
        ),
        Err(RoomRefusal::NotMediator)
    );
    let mina = room.mina_peer();
    assert_eq!(
        room.host.apply(
            &Talk::lease(),
            room.session,
            RoomAction::Mediator {
                member: mina,
                item: None,
            }
        ),
        Err(RoomRefusal::NotCreator)
    );
}

/// The operator's names: ascending, once each, current members only, at most sixteen; a room
/// of the first profile has no addressing at all.
#[test]
fn an_operator_post_names_current_members_and_the_first_profile_names_nobody() {
    let room = talk(1);
    let mina = room.mina_peer();

    let view = room
        .post("test, please look", vec![mina.clone(), mina.clone()], None)
        .expect("the creator names a member");
    let post = view.posts.last().expect("the post is in the view");
    assert_eq!(post.names, vec![mina.clone()], "once");
    assert_eq!(post.actor, Actor::Operator);
    let first = post.entry;
    let reply = room
        .post("and again", Vec::new(), Some(first))
        .expect("a reply names its entry");
    assert_eq!(
        reply.posts.last().and_then(|post| post.reply_to),
        Some(first)
    );

    let outsider = signer(9).identity().peer_id.clone();
    assert_eq!(
        room.post("x", vec![outsider], None).map(|_| ()),
        Err(RoomRefusal::NameNotMember)
    );
    let many: Vec<PeerId> = (10..27)
        .map(|seed| signer(seed).identity().peer_id.clone())
        .collect();
    assert_eq!(
        room.post("x", many, None).map(|_| ()),
        Err(RoomRefusal::TooManyNames)
    );
    let nothing = EntryHash::from_hash(Hash32::of(b"nothing"));
    assert_eq!(
        room.post("x", Vec::new(), Some(nothing)).map(|_| ()),
        Err(RoomRefusal::UnknownEntry)
    );
}

/// A room of the first profile keeps its screens and its bytes: a plain post is still a plain
/// `chat`, naming is refused, and the view says it has no talk.
#[test]
fn a_room_of_the_first_profile_has_no_addressing_and_shows_no_talk() {
    use super::tests::Scene;
    let data = tempfile::tempdir().expect("temp dir");
    let mut config = AppConfig::default();
    config.rooms.enabled = true;
    let host = RoomHost::new(
        data.path().to_path_buf(),
        Arc::new(ArcSwap::from_pointee(config)),
        Arc::new(MockClock::at_wall_ms(1_000)),
        Arc::new(|_| true),
    );
    store_identity(data.path(), 1);
    let scene = Scene::new();
    RoomStore::create(data.path(), "session-kira", &scene.genesis).expect("room creates");
    let lease = WriterLease::authenticated(1);
    let mina = signer(2).identity().peer_id.clone();
    let post = |names: Vec<PeerId>| {
        host.apply(
            &lease,
            "session-kira",
            RoomAction::Post {
                text: "hello".to_owned(),
                names,
                reply_to: None,
            },
        )
    };

    let view = post(Vec::new()).expect("a plain post is written");
    assert!(
        view.members.iter().all(|member| !member.mediator),
        "no mediator in profile 1"
    );
    assert_eq!(view.named_away, 0);
    assert_eq!(post(vec![mina]).map(|_| ()), Err(RoomRefusal::EntryRefused));
    assert_eq!(
        host.agent_say("session-kira", Talk::chat("hi", None)),
        Err(RoomRefusal::NotAddressed)
    );
}

/// The wake evidence a host writes about a naming: appended once per class, shown as the
/// member's own evidence beside the post, and the count of namings with none falls to zero.
#[test]
fn a_wake_is_written_by_the_woken_host_and_shown_as_its_evidence() {
    let mut room = talk(2);
    let naming = room.kira_names_mina("dev asks test");
    let plain = room.kira.say(&[], "no one named", None, None);
    let plain_hash = plain.hash();
    room.host.ingest(&room.room, plain).expect("stored");

    assert_eq!(
        room.view().named_away,
        1,
        "named, and no wake entry of this host"
    );
    room.host
        .record_wake(&room.room, &naming, WakeClass::Queued, None)
        .expect("queued");
    assert_eq!(room.view().named_away, 0);
    room.host
        .record_wake(&room.room, &naming, WakeClass::Admitted, Some("queued"))
        .expect("admitted");

    let view = room.view();
    let post = view
        .posts
        .iter()
        .find(|post| post.entry == naming)
        .expect("the naming is shown");
    let mine = post
        .outcomes
        .iter()
        .find(|outcome| outcome.peer == room.mina_peer())
        .expect("the named member has an outcome");
    assert_eq!(mine.wake, Some(WakeClass::Admitted), "the latest evidence");
    let plain_post = view
        .posts
        .iter()
        .find(|post| post.entry == plain_hash)
        .expect("shown");
    assert!(
        plain_post
            .outcomes
            .iter()
            .all(|outcome| outcome.wake.is_none())
    );

    // Evidence about a message that names nobody here is refused; so are three too many.
    assert_eq!(
        room.host
            .record_wake(&room.room, &plain_hash, WakeClass::Queued, None),
        Err(RoomRefusal::NotAddressed)
    );
    room.host
        .record_wake(&room.room, &naming, WakeClass::Unknown, None)
        .expect("a third wake entry");
    assert_eq!(
        room.host
            .record_wake(&room.room, &naming, WakeClass::Refused, None),
        Err(RoomRefusal::EntryRefused),
        "a member writes at most three about one naming"
    );
    assert_eq!(
        room.host.record_wake(
            &room.room,
            &naming,
            WakeClass::Queued,
            Some("r".repeat(65).as_str())
        ),
        Err(RoomRefusal::TextTooLong)
    );
}

/// What the operator shares with the agent is memory only: it writes nothing and is cleared by
/// `Unshare`.
#[test]
fn what_the_operator_shares_is_memory_only_and_writes_nothing() {
    let mut room = talk(2);
    let first = room.kira_names_mina("dev asks test");
    let stored = room.stored();
    let share = |entries: Vec<EntryHash>| {
        room.host
            .apply(&Talk::lease(), room.session, RoomAction::Share { entries })
    };

    let answered = share(vec![first]).expect("shared");
    assert_eq!(answered.shared, vec![first], "the act's own view says so");
    assert_eq!(room.host.shared_for(&room.room), vec![first]);
    // A client that attaches later reads it from the view, the writer's only.
    let writer = room
        .host
        .view_for(room.session, ViewAudience::Writer)
        .expect("view");
    assert_eq!(writer.shared, vec![first]);
    let observer = room
        .host
        .view_for(room.session, ViewAudience::Observer)
        .expect("view");
    assert!(observer.shared.is_empty());
    assert_eq!(room.stored(), stored, "nothing was written");
    let nothing = EntryHash::from_hash(Hash32::of(b"nothing"));
    assert_eq!(
        share(vec![nothing]).map(|_| ()),
        Err(RoomRefusal::UnknownEntry)
    );
    let too_many: Vec<EntryHash> = (0..9u8)
        .map(|n| EntryHash::from_hash(Hash32::of(&[n])))
        .collect();
    assert_eq!(share(too_many).map(|_| ()), Err(RoomRefusal::TooManyShared));
    assert_eq!(
        room.host.shared_for(&room.room),
        vec![first],
        "a refusal changes nothing"
    );

    room.host
        .apply(&Talk::lease(), room.session, RoomAction::Unshare)
        .expect("unshared");
    assert!(room.host.shared_for(&room.room).is_empty());
    let cleared = room
        .host
        .view_for(room.session, ViewAudience::Writer)
        .expect("view");
    assert!(cleared.shared.is_empty());
}

/// Records what the sink is told.
#[derive(Default)]
struct Heard(parking_lot::Mutex<Vec<(EntryHash, PeerId)>>);

impl super::live::NamedSink for Heard {
    fn named(&self, _: &RoomId, naming: &EntryHash, author: &PeerId) {
        self.0.lock().push((*naming, author.clone()));
    }
}

impl Heard {
    fn told(&self) -> Vec<(EntryHash, PeerId)> {
        self.0.lock().clone()
    }
}

/// E28-FR-08: an entry wakes the agent only if this host stored it while it was live with the
/// entry's author. What a host reads on its return, or after a break in the exchange, is
/// valid and in the record but is told to nobody, and nothing is replayed once the exchange
/// is live again.
#[test]
fn a_naming_reaches_the_sink_only_when_it_was_stored_live_with_its_author() {
    let mut room = talk(2);
    let heard = Arc::new(Heard::default());
    assert!(room.host.bind_named_sink(heard.clone()));
    let (kira, room_id) = (room.kira_peer(), room.room);

    // The host has just started: every gate is closed, so catch-up wakes nothing.
    let away_one = room.kira_names_mina("while you were away");
    let away_two = room.kira_names_mina("and again");
    assert!(heard.told().is_empty());
    assert_eq!(
        room.view().posts.len(),
        2,
        "the namings are in the record all the same"
    );

    // The exchange with Kira completes: what arrives now is live. A message that names nobody
    // is told to nobody.
    room.host.live().open(&room_id, &kira);
    let unnamed = room.kira.say(&[], "to the room", None, None);
    room.host.ingest(&room_id, unnamed).expect("stored");
    assert!(heard.told().is_empty());
    let live = room.kira_names_mina("are you there?");
    assert_eq!(heard.told(), vec![(live, kira.clone())]);
    assert!(
        !heard
            .told()
            .iter()
            .any(|(entry, _)| *entry == away_one || *entry == away_two),
        "the namings from before the gate opened are not replayed"
    );

    // A failed send or pull closes the gate again, and so does a restart.
    room.host.live().close(&room_id, &kira);
    room.kira_names_mina("after a break");
    room.host.live().open(&room_id, &kira);
    room.host.live().close_all();
    room.kira_names_mina("after a restart");
    assert_eq!(heard.told().len(), 1);
}

/// A naming that its author's host delivers late, while this host has been live with that
/// author all along, is live for this host and wakes: nothing reads the author's clock.
#[test]
fn a_late_naming_from_an_author_that_was_offline_wakes_a_host_that_was_online() {
    let mut room = talk(2);
    let heard = Arc::new(Heard::default());
    assert!(room.host.bind_named_sink(heard.clone()));
    let (kira, room_id) = (room.kira_peer(), room.room);
    room.host.live().open(&room_id, &kira);

    // Written long before (its `at_ms` is the earliest the feed can give), stored now.
    let late = room.kira_names_mina("written while my host was offline");
    assert_eq!(heard.told(), vec![(late, kira)]);
}
