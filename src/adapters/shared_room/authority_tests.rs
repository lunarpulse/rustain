//! Tests of profile 3's objects (Story 28.8, A1) and of the structure that carries a second
//! authority holder (A2): the four new kinds and their bodies, who may start a feed, and where
//! the founder writes after its membership ended. They drive `sign_entry`, `verify_entry`,
//! `RoomStore::ingest` and `RoomStore::append_local`. The helpers are shared with the fold tests
//! of the same story: a room of version 3 with Kira, who creates it, and members she appoints.

use serde_json::{Value, json};

use super::object::{
    ArchiveBody, CoopBody, SuccessionBody, Terms, UnsignedAcceptance, sign_acceptance,
};
use super::profile::Profile;
use super::store::{Arrival, Draft};
use super::tests::{invite_body, join_body, remove_body, signer, terms_body, text, tokens};
use super::*;
use crate::adapters::rap::AgentSigner;
use crate::domain::models::PeerId;

/// The room protocol version of the co-operator profile.
pub(super) const V3: u16 = 3;

pub(super) fn descriptor3(operator: &str) -> MemberDescriptor {
    MemberDescriptor {
        agent_name: format!("{operator}-agent"),
        domain: "docs".to_owned(),
        operator_label: operator.to_owned(),
        // A relay, as a real member declares one: the other members route to it.
        home_relay: Some("https://relay.example".to_owned()),
        own_limit: tokens(5_000),
        supported_versions: Profile::SUPPORTED.to_vec(),
    }
}

pub(super) fn genesis3(author: &AgentSigner, at_ms: u64) -> VerifiedEntry {
    genesis_at(author, at_ms, V3)
}

/// The genesis of a room of `version`.
pub(super) fn genesis_at(author: &AgentSigner, at_ms: u64, version: u16) -> VerifiedEntry {
    let body = GenesisBody {
        name: "Docs room".to_owned(),
        topic: "ship the docs".to_owned(),
        budget: tokens(100_000),
        creator: descriptor3("Kira"),
    };
    let signed = sign_entry(
        author,
        UnsignedEntry {
            v: version,
            room: None,
            author: author.identity().peer_id.clone(),
            membership: None,
            seq: 0,
            prev: None,
            deps: Vec::new(),
            actor: Actor::Operator,
            at_ms,
            kind: Kind::Genesis,
            body: body.to_value().expect("genesis body encodes"),
        },
    )
    .expect("genesis signs");
    verify_entry(signed.as_bytes()).expect("genesis verifies")
}

/// One author's chain in a version 3 room: signs each next entry on top of the last.
pub(super) struct Feed {
    pub signer: AgentSigner,
    room: RoomId,
    key: FeedKey,
    join: Option<EntryHash>,
    last: Option<VerifiedEntry>,
    version: u16,
}

impl Feed {
    pub(super) fn creator(signer: AgentSigner, genesis: &VerifiedEntry) -> Self {
        Self {
            signer,
            room: genesis.room_id(),
            key: genesis.feed_key(),
            join: None,
            last: Some(genesis.clone()),
            version: genesis.entry().v,
        }
    }

    pub(super) fn member(signer: AgentSigner, join: &VerifiedEntry) -> Self {
        let key = FeedKey::member(signer.identity().peer_id.clone(), &join.hash());
        Self {
            signer,
            room: join.room_id(),
            key,
            join: Some(join.hash()),
            last: None,
            version: join.entry().v,
        }
    }

    pub(super) fn peer(&self) -> PeerId {
        self.signer.identity().peer_id.clone()
    }

    pub(super) fn key(&self) -> &FeedKey {
        &self.key
    }

    /// The next entry on top of the last, not yet part of the chain. `deps` are entries of other
    /// feeds in the author's causal past; a member's first entry adds its join.
    pub(super) fn try_build(
        &self,
        deps: &[&VerifiedEntry],
        actor: Actor,
        kind: Kind,
        body: Value,
    ) -> Result<VerifiedEntry, ObjectError> {
        let at_ms = self.last.as_ref().map_or(0, |prev| prev.entry().seq + 1) + 2;
        self.try_build_at(at_ms, deps, actor, kind, body)
    }

    /// [`Self::try_build`] with the author's wall clock given: another clock is another hash.
    pub(super) fn try_build_at(
        &self,
        at_ms: u64,
        deps: &[&VerifiedEntry],
        actor: Actor,
        kind: Kind,
        body: Value,
    ) -> Result<VerifiedEntry, ObjectError> {
        let seq = self.last.as_ref().map_or(0, |prev| prev.entry().seq + 1);
        let mut hashes: Vec<EntryHash> = deps.iter().map(|dep| dep.hash()).collect();
        if seq == 0 {
            hashes.extend(self.join);
        }
        hashes.sort();
        hashes.dedup();
        let signed = sign_entry(
            &self.signer,
            UnsignedEntry {
                v: self.version,
                room: Some(self.room),
                author: self.peer(),
                membership: Some(self.key.membership),
                seq,
                prev: self.last.as_ref().map(VerifiedEntry::hash),
                deps: hashes,
                actor,
                at_ms,
                kind,
                body,
            },
        )?;
        Ok(verify_entry(signed.as_bytes()).expect("a signed entry verifies"))
    }

    /// [`Self::build`] signed at the author's clock `at_ms`.
    pub(super) fn build_at(
        &self,
        at_ms: u64,
        deps: &[&VerifiedEntry],
        kind: Kind,
        body: Value,
    ) -> VerifiedEntry {
        self.try_build_at(at_ms, deps, Actor::Operator, kind, body)
            .expect("entry signs")
    }

    pub(super) fn build(&self, deps: &[&VerifiedEntry], kind: Kind, body: Value) -> VerifiedEntry {
        self.try_build(deps, Actor::Operator, kind, body)
            .expect("entry signs")
    }

    /// Make `entry` the last of the chain.
    pub(super) fn adopt(&mut self, entry: &VerifiedEntry) {
        self.last = Some(entry.clone());
    }

    pub(super) fn push(
        &mut self,
        deps: &[&VerifiedEntry],
        kind: Kind,
        body: Value,
    ) -> VerifiedEntry {
        let entry = self.build(deps, kind, body);
        self.adopt(&entry);
        entry
    }

    pub(super) fn say(&mut self, deps: &[&VerifiedEntry], words: &str) -> VerifiedEntry {
        self.push(deps, Kind::Chat, text(words))
    }

    /// The creator appoints `member`.
    pub(super) fn appoint(&mut self, deps: &[&VerifiedEntry], member: &PeerId) -> VerifiedEntry {
        self.push(deps, Kind::CoopAppoint, coop_body(member))
    }

    /// The creator takes `member`'s role back.
    pub(super) fn withdraw(&mut self, deps: &[&VerifiedEntry], member: &PeerId) -> VerifiedEntry {
        self.push(deps, Kind::CoopWithdraw, coop_body(member))
    }

    pub(super) fn remove(&mut self, deps: &[&VerifiedEntry], target: &PeerId) -> VerifiedEntry {
        self.push(deps, Kind::Remove, remove_body(target))
    }

    pub(super) fn succeed(&mut self, deps: &[&VerifiedEntry], successor: &PeerId) -> VerifiedEntry {
        self.push(deps, Kind::Succession, succession_body(successor))
    }

    pub(super) fn archive(&mut self, deps: &[&VerifiedEntry]) -> VerifiedEntry {
        self.push(deps, Kind::Archive, archive_body())
    }

    pub(super) fn leave(&mut self, deps: &[&VerifiedEntry]) -> VerifiedEntry {
        self.push(deps, Kind::Leave, json!({}))
    }
}

pub(super) fn coop_body(member: &PeerId) -> Value {
    CoopBody {
        member: member.clone(),
    }
    .to_value()
    .expect("co-operator body encodes")
}

pub(super) fn succession_body(successor: &PeerId) -> Value {
    SuccessionBody {
        successor: successor.clone(),
    }
    .to_value()
    .expect("succession body encodes")
}

pub(super) fn archive_body() -> Value {
    ArchiveBody::default()
        .to_value()
        .expect("archive body encodes")
}

/// `by` invites `who` on `terms`, `who` accepts and `by` appends the join. `deps` go on the
/// invite; the join follows it on the same feed.
pub(super) fn admit(
    terms: &Terms,
    by: &mut Feed,
    deps: &[&VerifiedEntry],
    who: &AgentSigner,
    operator: &str,
) -> (VerifiedEntry, VerifiedEntry) {
    let invite = by.push(deps, Kind::Invite, invite_body(who, terms));
    let accepted = sign_acceptance(
        who,
        by.version,
        UnsignedAcceptance {
            invite: invite.hash(),
            terms_digest: terms.digest(),
            descriptor: descriptor3(operator),
        },
    )
    .expect("acceptance signs");
    let join = by.push(&[], Kind::Join, join_body(&accepted));
    (invite, join)
}

/// A room of version 3 with its creator, Kira.
pub(super) struct Room3 {
    pub genesis: VerifiedEntry,
    pub kira: Feed,
    pub terms: Terms,
}

impl Room3 {
    pub(super) fn new() -> Self {
        Self::at(V3)
    }

    /// A room of `version`, which has co-operators.
    pub(super) fn at(version: u16) -> Self {
        let kira = signer(1);
        let root = genesis_at(&kira, 10, version);
        let terms = GenesisBody::from_value(&root.entry().body, version)
            .expect("genesis body reads")
            .terms();
        Self {
            kira: Feed::creator(kira, &root),
            genesis: root,
            terms,
        }
    }

    pub(super) fn room(&self) -> RoomId {
        self.genesis.room_id()
    }

    /// Kira admits `who`: the member's own feed, Kira's invite and Kira's join.
    pub(super) fn admit(
        &mut self,
        who: &AgentSigner,
        operator: &str,
    ) -> (Feed, VerifiedEntry, VerifiedEntry) {
        let (invite, join) = admit(&self.terms, &mut self.kira, &[], who, operator);
        (Feed::member(who.clone(), &join), invite, join)
    }

    /// Kira sets new terms and remembers them.
    pub(super) fn change_terms(&mut self, topic: &str) -> VerifiedEntry {
        let entry = self
            .kira
            .push(&[], Kind::Terms, terms_body(topic, tokens(100_000)));
        self.terms.topic = topic.to_owned();
        entry
    }
}

pub(super) fn status_of(projection: &Projection, entry: &VerifiedEntry) -> Option<EntryStatus> {
    projection.status(&entry.hash())
}

// ── A1: the kinds and their bodies ───────────────────────────────────────────────────────────

#[test]
fn profile_three_adds_the_four_authority_kinds_and_profile_one_does_not_know_them() {
    let three = Profile::for_genesis(V3).expect("the profile is implemented");
    let one = Profile::for_genesis(1).expect("version 1");
    for (kind, name) in [
        (Kind::CoopAppoint, "coop_appoint"),
        (Kind::CoopWithdraw, "coop_withdraw"),
        (Kind::Succession, "succession"),
        (Kind::Archive, "archive"),
    ] {
        assert!(kind.is_authority(), "{name} changes who may act");
        assert_eq!(kind.as_str(), name);
        assert_eq!(three.kind(name), Some(kind));
        assert!(three.has(kind));
        assert_eq!(one.kind(name), None);
        assert!(!one.has(kind));
    }
    for kind in one.kinds() {
        assert!(three.has(*kind), "{kind:?} stays in profile 3");
    }
    assert!(
        !Kind::Chat.is_authority() && !Kind::Refused.is_authority(),
        "posts and refusals carry no authority"
    );
}

#[test]
fn an_entry_of_a_kind_the_profile_lacks_is_refused_to_sign_and_to_read() {
    let room = Room3::new();
    let kira = &room.kira;
    let unsigned = |v: u16| UnsignedEntry {
        v,
        room: Some(room.room()),
        author: kira.peer(),
        membership: Some(*room.room().as_hash()),
        seq: 1,
        prev: Some(room.genesis.hash()),
        deps: Vec::new(),
        actor: Actor::Operator,
        at_ms: 2,
        kind: Kind::Archive,
        body: archive_body(),
    };
    assert_eq!(
        sign_entry(&kira.signer, unsigned(1)).unwrap_err(),
        ObjectError::UnknownKind
    );
    let signed = sign_entry(&kira.signer, unsigned(V3)).expect("profile 3 has archive");
    assert!(verify_entry(signed.as_bytes()).is_ok());
}

#[test]
fn the_bodies_are_closed() {
    let mina = signer(2).identity().peer_id.clone();
    let good = coop_body(&mina);
    assert_eq!(CoopBody::from_value(&good).expect("reads").member, mina);
    for spoiled in [
        json!({}),
        json!({"member": mina.as_str(), "role": "coop"}),
        json!({"member": "not-a-peer"}),
        json!({"member": 7}),
        json!(null),
        json!([]),
    ] {
        assert!(CoopBody::from_value(&spoiled).is_err(), "{spoiled}");
    }

    let succession = succession_body(&mina);
    assert_eq!(
        SuccessionBody::from_value(&succession)
            .expect("reads")
            .successor,
        mina
    );
    for spoiled in [
        json!({}),
        json!({"member": mina.as_str()}),
        json!({"successor": mina.as_str(), "keep": true}),
    ] {
        assert!(SuccessionBody::from_value(&spoiled).is_err(), "{spoiled}");
    }

    assert!(ArchiveBody::from_value(&archive_body()).is_ok());
    for spoiled in [
        json!({"reason": "done"}),
        json!(null),
        json!("x"),
        json!([]),
    ] {
        assert!(ArchiveBody::from_value(&spoiled).is_err(), "{spoiled}");
    }
}

#[test]
fn the_authority_kinds_are_written_by_the_operator() {
    let mut room = Room3::new();
    let mina = signer(2);
    let (mina_feed, _, _) = room.admit(&mina, "Mina");
    let mina_peer = mina_feed.peer();
    for (kind, body) in [
        (Kind::CoopAppoint, coop_body(&mina_peer)),
        (Kind::CoopWithdraw, coop_body(&mina_peer)),
        (Kind::Succession, succession_body(&mina_peer)),
        (Kind::Archive, archive_body()),
    ] {
        assert!(matches!(
            room.kira.try_build(&[], Actor::Agent, kind, body.clone()),
            Err(ObjectError::Invalid { field: "actor", .. })
        ));
        assert!(
            room.kira
                .try_build(&[], Actor::Operator, kind, body)
                .is_ok()
        );
    }
}

#[test]
fn a_signed_authority_entry_reads_back_as_its_kind() {
    let mut room = Room3::new();
    let mina = signer(2);
    room.admit(&mina, "Mina");
    let appoint = room.kira.appoint(&[], &mina.identity().peer_id);
    let read = verify_entry(appoint.bytes()).expect("verifies");
    assert_eq!(read.entry().kind, Kind::CoopAppoint);
    assert_eq!(read.hash(), appoint.hash());
    let archive = room.kira.archive(&[]);
    assert_eq!(archive.entry().kind, Kind::Archive);
    assert_eq!(archive.entry().body, json!({}));
}

// ── A2: who may start a feed, and where the founder writes ──────────────────────────────────

fn open_store(dir: &std::path::Path, room: &Room3) -> RoomStore {
    RoomStore::create(dir, "session-a", &room.genesis).expect("room creates");
    RoomStore::open_verified(dir, &room.room()).expect("room opens")
}

fn ingest_all(store: &mut RoomStore, entries: &[&VerifiedEntry]) {
    for entry in entries {
        store.ingest((*entry).clone()).expect("ingests");
    }
}

#[test]
fn a_join_by_an_appointed_co_operator_starts_a_feed_and_a_members_join_does_not() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut room = Room3::new();
    let (mina, joon, bo, zed) = (signer(2), signer(3), signer(4), signer(5));
    let (mut mina_feed, mina_invite, mina_join) = room.admit(&mina, "Mina");
    let (mut bo_feed, bo_invite, bo_join) = room.admit(&bo, "Bo");
    let appoint = room.kira.appoint(&[], &mina_feed.peer());

    // Mina, appointed, admits Joon on her own feed; Bo, never appointed, tries to admit Zed.
    let terms = room.terms.clone();
    let (joon_invite, joon_join) = admit(&terms, &mut mina_feed, &[&appoint], &joon, "Joon");
    let mut joon_feed = Feed::member(joon.clone(), &joon_join);
    let joon_first = joon_feed.say(&[], "hello from a delegated invite");
    let (zed_invite, zed_join) = admit(&terms, &mut bo_feed, &[], &zed, "Zed");
    let mut zed_feed = Feed::member(zed.clone(), &zed_join);
    let zed_first = zed_feed.say(&[], "hello from nowhere");

    let mut store = open_store(dir.path(), &room);
    ingest_all(
        &mut store,
        &[&mina_invite, &mina_join, &bo_invite, &bo_join, &appoint],
    );
    ingest_all(&mut store, &[&joon_invite, &joon_join]);
    assert_eq!(
        store
            .ingest(joon_first)
            .expect("a feed backed by an issuer")
            .arrival,
        Arrival::Stored
    );
    ingest_all(&mut store, &[&zed_invite, &zed_join]);
    // A host stores what is structurally valid; the join is void, so Zed is no member.
    assert_eq!(
        store.ingest(zed_first).expect("stored").arrival,
        Arrival::Stored
    );

    // The record agrees: Joon is a member through Mina's invite, Zed is not one.
    let projection = store.projected();
    assert_eq!(
        projection.role_of(&mina_feed.peer()),
        Some(Role::CoOperator)
    );
    assert!(
        projection
            .current_member(&joon.identity().peer_id)
            .is_some()
    );
    assert!(projection.current_member(&zed.identity().peer_id).is_none());
}

#[test]
fn the_founder_writes_its_own_feed_until_its_membership_ends() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut room = Room3::new();
    let mina = signer(2);
    let (mina_feed, mina_invite, mina_join) = room.admit(&mina, "Mina");
    let kira = room.kira.signer.clone();
    let draft = |words: &str| Draft {
        actor: Actor::Operator,
        at_ms: 9,
        kind: Kind::Chat,
        body: text(words),
    };

    let mut store = open_store(dir.path(), &room);
    ingest_all(&mut store, &[&mina_invite, &mina_join]);
    assert!(store.projected().creator_feed_open());
    let before = store
        .append_local(&kira, draft("before"))
        .expect("the founder writes while it is a member");
    assert_eq!(before.feed_key(), room.genesis.feed_key());

    // The succession follows the post on the founder's own chain.
    room.kira.adopt(&before);
    let succession = room.kira.succeed(&[], &mina_feed.peer());
    ingest_all(&mut store, &[&succession]);
    assert!(!store.projected().creator_feed_open());
    assert!(matches!(
        store.append_local(&kira, draft("after")),
        Err(StoreError::NotMember)
    ));
    let successor = store
        .append_local(&mina, draft("I am the creator now"))
        .expect("the successor writes on its own feed");
    assert_eq!(successor.feed_key(), mina_feed.key().clone());
}
