//! Tests of the room objects and the room store. They drive `sign_entry`, `verify_entry`,
//! `RoomStore::create` and `RoomStore::open_verified`; no byte value is pinned as a wire fixture
//! (captures come with the wire stories).

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::Barrier;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::SigningKey;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use super::evidence::{HeadRef, sign_heads, verify_heads};
use super::feeds::Limits;
use super::fold::{EntryStatus, VerifiedSet, VoidReason};
use super::object::{
    InviteBody, JoinBody, RefusalReason, RefusedBody, RemoveBody, SignedAcceptance, Terms,
    TermsBody, UnsignedAcceptance, sign_acceptance,
};
use super::profile::{MAX_MEMBERS, Profile};
use super::store::{Arrival, Draft};
use super::*;
use crate::adapters::rap::AgentSigner;
use crate::domain::models::PeerId;

pub(super) fn signer(seed: u8) -> AgentSigner {
    AgentSigner::from_signing_key(SigningKey::from_bytes(&[seed; 32]))
}

pub(super) fn descriptor(agent: &str) -> MemberDescriptor {
    MemberDescriptor {
        agent_name: agent.to_owned(),
        domain: "docs".to_owned(),
        operator_label: "Kira".to_owned(),
        home_relay: Some("https://relay.example".to_owned()),
        own_limit: Budget {
            tokens: Some(10_000),
            cost_micros: None,
        },
        supported_versions: vec![1],
    }
}

fn genesis_body() -> GenesisBody {
    GenesisBody {
        name: "Docs room".to_owned(),
        topic: "ship the docs".to_owned(),
        budget: Budget {
            tokens: Some(100_000),
            cost_micros: None,
        },
        creator: descriptor("kira-agent"),
    }
}

fn genesis_unsigned(author: &AgentSigner, at_ms: u64) -> UnsignedEntry {
    UnsignedEntry {
        v: 1,
        room: None,
        author: author.identity().peer_id.clone(),
        membership: None,
        seq: 0,
        prev: None,
        deps: Vec::new(),
        actor: Actor::Operator,
        at_ms,
        kind: Kind::Genesis,
        body: genesis_body().to_value().expect("genesis body encodes"),
    }
}

pub(super) fn genesis(author: &AgentSigner, at_ms: u64) -> VerifiedEntry {
    let signed = sign_entry(author, genesis_unsigned(author, at_ms)).expect("genesis signs");
    verify_entry(signed.as_bytes()).expect("genesis verifies")
}

fn chat_unsigned(
    author: &AgentSigner,
    room: &RoomId,
    prev: &VerifiedEntry,
    text: &str,
) -> UnsignedEntry {
    UnsignedEntry {
        v: 1,
        room: Some(*room),
        author: author.identity().peer_id.clone(),
        membership: Some(*room.as_hash()),
        seq: prev.entry().seq + 1,
        prev: Some(prev.hash()),
        deps: Vec::new(),
        actor: Actor::Operator,
        at_ms: 2,
        kind: Kind::Chat,
        body: ChatBody {
            text: text.to_owned(),
        }
        .to_value()
        .expect("chat body encodes"),
    }
}

fn chat(author: &AgentSigner, room: &RoomId, prev: &VerifiedEntry, text: &str) -> VerifiedEntry {
    let signed = sign_entry(author, chat_unsigned(author, room, prev, text)).expect("chat signs");
    verify_entry(signed.as_bytes()).expect("chat verifies")
}

/// The bytes of `entry` with one edit made to its JSON, written back as canonical bytes.
fn edited(bytes: &[u8], edit: impl FnOnce(&mut Map<String, Value>)) -> Vec<u8> {
    let mut value: Value = serde_json::from_slice(bytes).expect("entry is JSON");
    edit(value.as_object_mut().expect("entry is an object"));
    serde_json::to_vec(&value).expect("value encodes")
}

pub(super) fn feed_path(data: &Path, entry: &VerifiedEntry) -> PathBuf {
    data.join("shared-rooms")
        .join(entry.room_id().to_hex())
        .join("feeds")
        .join(entry.feed_key().file_name())
}

pub(super) fn append_line(path: &Path, bytes: &[u8]) {
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .expect("feed opens");
    file.write_all(bytes).expect("line writes");
    file.write_all(b"\n").expect("line feed writes");
}

fn room_dirs(data: &Path) -> usize {
    std::fs::read_dir(data.join("shared-rooms"))
        .expect("rooms dir lists")
        .filter_map(Result::ok)
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .count()
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path)
        .expect("path exists")
        .permissions()
        .mode()
        & 0o777
}

// ── scenario builders (shared with the fold tests) ───────────────────────────────────────────

pub(super) fn text(words: &str) -> Value {
    json!({ "text": words })
}

fn member_descriptor(operator: &str) -> MemberDescriptor {
    MemberDescriptor {
        agent_name: format!("{operator}-agent"),
        domain: "docs".to_owned(),
        operator_label: operator.to_owned(),
        home_relay: None,
        own_limit: Budget {
            tokens: Some(5_000),
            cost_micros: None,
        },
        supported_versions: vec![1],
    }
}

pub(super) fn invite_body(invitee: &AgentSigner, terms: &Terms) -> Value {
    InviteBody {
        invitee: invitee.identity().peer_id.clone(),
        invitee_key: URL_SAFE_NO_PAD.encode(&invitee.identity().public_key),
        invitee_relay: Some("https://relay.example".to_owned()),
        terms_digest: terms.digest(),
        issued_ms: 5,
    }
    .to_value()
    .expect("invite body encodes")
}

pub(super) fn acceptance(
    invitee: &AgentSigner,
    invite: &VerifiedEntry,
    digest: Hash32,
    operator: &str,
) -> SignedAcceptance {
    sign_acceptance(
        invitee,
        1,
        UnsignedAcceptance {
            invite: invite.hash(),
            terms_digest: digest,
            descriptor: member_descriptor(operator),
        },
    )
    .expect("acceptance signs")
}

pub(super) fn join_body(acceptance: &SignedAcceptance) -> Value {
    JoinBody {
        acceptance: acceptance.clone(),
    }
    .to_value()
    .expect("join body encodes")
}

pub(super) fn remove_body(target: &PeerId) -> Value {
    RemoveBody {
        target: target.clone(),
    }
    .to_value()
    .expect("remove body encodes")
}

pub(super) fn terms_body(topic: &str, budget: Budget) -> Value {
    TermsBody {
        topic: topic.to_owned(),
        budget,
    }
    .to_value()
    .expect("terms body encodes")
}

pub(super) fn refused_body(target: &VerifiedEntry, reason: RefusalReason) -> Value {
    RefusedBody {
        target: target.hash(),
        reason,
    }
    .to_value()
    .expect("refused body encodes")
}

pub(super) fn tokens(count: u64) -> Budget {
    Budget {
        tokens: Some(count),
        cost_micros: None,
    }
}

/// One author's chain: signs each next entry on top of the last.
pub(super) struct Chain {
    pub signer: AgentSigner,
    room: RoomId,
    key: FeedKey,
    join: Option<EntryHash>,
    last: Option<VerifiedEntry>,
}

impl Chain {
    pub(super) fn creator(signer: AgentSigner, genesis: &VerifiedEntry) -> Self {
        Self {
            signer,
            room: genesis.room_id(),
            key: genesis.feed_key(),
            join: None,
            last: Some(genesis.clone()),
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
        }
    }

    pub(super) fn peer(&self) -> PeerId {
        self.signer.identity().peer_id.clone()
    }

    pub(super) fn key(&self) -> &FeedKey {
        &self.key
    }

    /// The next entry on top of the last, not yet part of the chain. `deps` are entries of
    /// other feeds in the author's causal past; a member's first entry adds its join.
    pub(super) fn build(&self, deps: &[&VerifiedEntry], kind: Kind, body: Value) -> VerifiedEntry {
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
                v: 1,
                room: Some(self.room),
                author: self.peer(),
                membership: Some(self.key.membership),
                seq,
                prev: self.last.as_ref().map(VerifiedEntry::hash),
                deps: hashes,
                actor: Actor::Operator,
                at_ms: seq + 2,
                kind,
                body,
            },
        )
        .expect("entry signs");
        verify_entry(signed.as_bytes()).expect("entry verifies")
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
}

/// A room with its creator, Kira, who admits members one at a time.
pub(super) struct Scene {
    pub genesis: VerifiedEntry,
    pub kira: Chain,
    pub terms: Terms,
}

impl Scene {
    pub(super) fn new() -> Self {
        let kira = signer(1);
        let root = genesis(&kira, 10);
        let terms = GenesisBody::from_value(&root.entry().body, 1)
            .expect("genesis body reads")
            .terms();
        Self {
            kira: Chain::creator(kira, &root),
            genesis: root,
            terms,
        }
    }

    pub(super) fn room(&self) -> RoomId {
        self.genesis.room_id()
    }

    /// Kira invites `who` on the current terms; `who` accepts; Kira appends the join.
    pub(super) fn admit(
        &mut self,
        who: &AgentSigner,
        operator: &str,
    ) -> (VerifiedEntry, VerifiedEntry) {
        let invite = self
            .kira
            .push(&[], Kind::Invite, invite_body(who, &self.terms));
        let accepted = acceptance(who, &invite, self.terms.digest(), operator);
        let join = self.kira.push(&[], Kind::Join, join_body(&accepted));
        (invite, join)
    }

    /// Kira sets new terms and remembers them.
    pub(super) fn change_terms(&mut self, topic: &str, budget: Budget) -> VerifiedEntry {
        let entry = self.kira.push(&[], Kind::Terms, terms_body(topic, budget));
        self.terms.topic = topic.to_owned();
        self.terms.budget = budget;
        entry
    }
}

pub(super) fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    let mut out = Vec::new();
    for at in 0..items.len() {
        let mut rest = items.to_vec();
        let head = rest.remove(at);
        for mut tail in permutations(&rest) {
            tail.insert(0, head.clone());
            out.push(tail);
        }
    }
    out
}

/// The set holding `genesis` and `entries`.
pub(super) fn set_of(genesis: &VerifiedEntry, entries: &[&VerifiedEntry]) -> VerifiedSet {
    let mut set = VerifiedSet::new(genesis).expect("a genesis opens a set");
    for entry in entries {
        set.insert((*entry).clone()).expect("same room");
    }
    set
}

// ── objects ──────────────────────────────────────────────────────────────────────────────────

#[test]
fn a_signed_entry_verifies_and_the_room_id_hashes_the_signed_bytes_without_the_line_feed() {
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    assert_eq!(genesis.entry().author, kira.identity().peer_id);
    assert_eq!(genesis.entry().kind, Kind::Genesis);
    assert!(!genesis.bytes().contains(&b'\n'));
    assert_eq!(
        genesis.room_id().to_hex(),
        hex::encode(Sha256::digest(genesis.bytes()))
    );
    assert_eq!(genesis.room_id().as_hash(), genesis.hash().as_hash());

    let first = chat(&kira, &genesis.room_id(), &genesis, "hello");
    assert_eq!(first.room_id(), genesis.room_id());
    assert_eq!(first.entry().prev, Some(genesis.hash()));
    assert_eq!(first.feed_key(), genesis.feed_key());
    assert_eq!(first.public_key(), genesis.public_key());
}

#[test]
fn the_genesis_has_a_null_room_membership_and_prev() {
    let genesis = genesis(&signer(1), 10);
    let value: Value = serde_json::from_slice(genesis.bytes()).expect("entry is JSON");
    assert_eq!(value["room"], Value::Null);
    assert_eq!(value["membership"], Value::Null);
    assert_eq!(value["prev"], Value::Null);
    assert_eq!(value["seq"], json!(0));

    let kira = signer(1);
    for spoil in [
        |e: &mut UnsignedEntry| e.room = Some(RoomId::from_hash(Hash32::of(b"room"))),
        |e: &mut UnsignedEntry| e.membership = Some(Hash32::of(b"member")),
        |e: &mut UnsignedEntry| e.prev = Some(EntryHash::from_hash(Hash32::of(b"prev"))),
    ] {
        let mut entry = genesis_unsigned(&kira, 10);
        spoil(&mut entry);
        assert!(sign_entry(&kira, entry).is_err());
    }
}

#[test]
fn the_profile_is_closed() {
    let profile = Profile::for_genesis(1).expect("version 1 is implemented");
    assert_eq!(profile.version(), 1);
    assert_eq!(profile.kind("chat"), Some(Kind::Chat));
    assert!(profile.kinds().contains(&Kind::Genesis));
    for unknown in ["archive", "wake", "item", "spend", "CHAT", ""] {
        assert_eq!(profile.kind(unknown), None);
    }
    assert_eq!(
        Profile::for_genesis(0).unwrap_err(),
        ObjectError::UnsupportedVersion(0)
    );
    assert_eq!(
        Profile::for_genesis(6).unwrap_err(),
        ObjectError::UnsupportedVersion(6)
    );
}

#[test]
fn an_entry_of_an_unimplemented_version_or_an_unknown_kind_is_refused() {
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let first = chat(&kira, &genesis.room_id(), &genesis, "hello");

    let newer = edited(first.bytes(), |e| {
        e.insert("v".to_owned(), json!(6));
    });
    assert_eq!(
        verify_entry(&newer).unwrap_err(),
        ObjectError::UnsupportedVersion(6)
    );

    for kind in ["archive", "wake", "Chat", ""] {
        let other = edited(first.bytes(), |e| {
            e.insert("kind".to_owned(), json!(kind));
        });
        assert_eq!(verify_entry(&other).unwrap_err(), ObjectError::UnknownKind);
    }
}

#[test]
fn a_noncanonical_encoding_is_refused() {
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let value: Value = serde_json::from_slice(genesis.bytes()).expect("entry is JSON");

    let pretty = serde_json::to_vec_pretty(&value).expect("value encodes");
    assert_eq!(
        verify_entry(&pretty).unwrap_err(),
        ObjectError::Noncanonical
    );

    let mut trailing = genesis.bytes().to_vec();
    trailing.push(b' ');
    assert_eq!(
        verify_entry(&trailing).unwrap_err(),
        ObjectError::Noncanonical
    );

    let mut line = genesis.bytes().to_vec();
    line.push(b'\n');
    assert_eq!(verify_entry(&line).unwrap_err(), ObjectError::Noncanonical);

    // The same fields in another order are another encoding.
    let text = std::str::from_utf8(genesis.bytes()).expect("entry is UTF-8");
    let body_at = text.find("\"body\":").expect("body field");
    let mut reordered = String::from("{");
    reordered.push_str(&text[body_at..text.len() - 1]);
    reordered.push(',');
    reordered.push_str(&text[1..body_at - 1]);
    reordered.push('}');
    assert_eq!(
        verify_entry(reordered.as_bytes()).unwrap_err(),
        ObjectError::Noncanonical
    );

    // A noncanonical hash spelling does not parse.
    assert_eq!(
        Hash32::parse(&genesis.room_id().to_hex().to_uppercase()).unwrap_err(),
        ObjectError::BadHash
    );
}

#[test]
fn a_duplicate_field_is_refused() {
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let first = chat(&kira, &genesis.room_id(), &genesis, "hello");
    let mut duplicated = br#"{"seq":1,"#.to_vec();
    duplicated.extend_from_slice(&first.bytes()[1..]);
    assert_eq!(
        verify_entry(&duplicated).unwrap_err(),
        ObjectError::Noncanonical
    );
}

#[test]
fn an_unknown_or_missing_field_is_refused() {
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let extra = edited(genesis.bytes(), |e| {
        e.insert("to".to_owned(), json!("everyone"));
    });
    assert_eq!(verify_entry(&extra).unwrap_err(), ObjectError::UnknownField);
    let missing = edited(genesis.bytes(), |e| {
        e.remove("deps");
    });
    assert_eq!(
        verify_entry(&missing).unwrap_err(),
        ObjectError::MissingField
    );
    let unsigned = edited(genesis.bytes(), |e| {
        e.insert("sig".to_owned(), Value::Null);
    });
    assert_eq!(verify_entry(&unsigned).unwrap_err(), ObjectError::Unsigned);
}

#[test]
fn a_changed_entry_fails_its_signature() {
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let first = chat(&kira, &genesis.room_id(), &genesis, "hello");
    let changed = edited(first.bytes(), |e| {
        e.insert("body".to_owned(), json!({"text": "jello"}));
    });
    assert_eq!(
        verify_entry(&changed).unwrap_err(),
        ObjectError::BadSignature
    );
    let later = edited(first.bytes(), |e| {
        e.insert("at_ms".to_owned(), json!(3));
    });
    assert_eq!(verify_entry(&later).unwrap_err(), ObjectError::BadSignature);
}

#[test]
fn only_the_author_can_sign_and_a_forged_author_is_refused() {
    let kira = signer(1);
    let mallory = signer(2);
    assert_eq!(
        sign_entry(&mallory, genesis_unsigned(&kira, 10)).unwrap_err(),
        ObjectError::SignerNotAuthor
    );

    let genesis = genesis(&kira, 10);
    let by_mallory = chat(&mallory, &genesis.room_id(), &genesis, "I am Kira");
    // Changing only the author: the key in the entry derives another peer.
    let forged = edited(by_mallory.bytes(), |e| {
        e.insert("author".to_owned(), json!(kira.identity().peer_id.as_str()));
    });
    assert_eq!(
        verify_entry(&forged).unwrap_err(),
        ObjectError::KeyNotAuthor
    );
    // Changing the key as well: the signature is not Kira's.
    let stolen = edited(by_mallory.bytes(), |e| {
        e.insert("author".to_owned(), json!(kira.identity().peer_id.as_str()));
        e.insert(
            "key".to_owned(),
            json!(URL_SAFE_NO_PAD.encode(&kira.identity().public_key)),
        );
    });
    assert_eq!(
        verify_entry(&stolen).unwrap_err(),
        ObjectError::BadSignature
    );
}

#[test]
fn bounds_are_judged_before_anything_is_allocated_for_the_entry() {
    let oversized = vec![b' '; MAX_ENTRY_BYTES + 1];
    assert_eq!(
        verify_entry(&oversized).unwrap_err(),
        ObjectError::TooLarge {
            size: MAX_ENTRY_BYTES + 1,
            limit: MAX_ENTRY_BYTES
        }
    );

    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let room = genesis.room_id();
    let first = chat(&kira, &room, &genesis, "hello");

    // Within the entry bound but above the chat bound: refused without a signature check.
    let long = edited(first.bytes(), |e| {
        e.insert(
            "body".to_owned(),
            json!({"text": "x".repeat(MAX_CHAT_TEXT_WIRE_BYTES + 1)}),
        );
    });
    assert!(matches!(
        verify_entry(&long).unwrap_err(),
        ObjectError::Invalid { field: "text", .. }
    ));
    let mut signing = chat_unsigned(&kira, &room, &genesis, "x");
    signing.body = json!({"text": "x".repeat(MAX_CHAT_TEXT_WIRE_BYTES + 1)});
    assert!(matches!(
        sign_entry(&kira, signing).unwrap_err(),
        ObjectError::Invalid { field: "text", .. }
    ));

    let mut many = chat_unsigned(&kira, &room, &genesis, "x");
    many.deps = (0..=MAX_DEPS as u32)
        .map(|n| EntryHash::from_hash(Hash32::of(&n.to_be_bytes())))
        .collect();
    many.deps.sort();
    assert!(matches!(
        sign_entry(&kira, many).unwrap_err(),
        ObjectError::Invalid { field: "deps", .. }
    ));

    let mut name = genesis_body();
    name.name = "n".repeat(41);
    let mut unsigned = genesis_unsigned(&kira, 10);
    unsigned.body = name.to_value().expect("body encodes");
    assert!(matches!(
        sign_entry(&kira, unsigned).unwrap_err(),
        ObjectError::Invalid { field: "name", .. }
    ));
}

#[test]
fn dependency_lists_are_strictly_ascending() {
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let room = genesis.room_id();
    let low = EntryHash::from_hash(Hash32::of(b"a"));
    let high = EntryHash::from_hash(Hash32::of(b"b"));
    let (low, high) = if low < high { (low, high) } else { (high, low) };
    for deps in [vec![high, low], vec![low, low]] {
        let mut entry = chat_unsigned(&kira, &room, &genesis, "x");
        entry.deps = deps;
        assert!(matches!(
            sign_entry(&kira, entry).unwrap_err(),
            ObjectError::Invalid { field: "deps", .. }
        ));
    }
    let mut ordered = chat_unsigned(&kira, &room, &genesis, "x");
    ordered.deps = vec![low, high];
    assert!(sign_entry(&kira, ordered).is_ok());
}

#[test]
fn chat_is_operator_written_text_only() {
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let room = genesis.room_id();

    let mut by_agent = chat_unsigned(&kira, &room, &genesis, "hi");
    by_agent.actor = Actor::Agent;
    assert!(matches!(
        sign_entry(&kira, by_agent).unwrap_err(),
        ObjectError::Invalid { field: "actor", .. }
    ));

    for body in [
        json!({"text": "hi", "to": "dev"}),
        json!({"text": "hi", "reply_to": null}),
        json!({"text": ""}),
        json!({}),
        json!("hi"),
    ] {
        let mut addressed = chat_unsigned(&kira, &room, &genesis, "hi");
        addressed.body = body;
        assert!(sign_entry(&kira, addressed).is_err());
    }
}

#[test]
fn the_genesis_body_is_checked() {
    let kira = signer(1);
    let spoilers: [fn(&mut GenesisBody); 6] = [
        |b| {
            b.budget = Budget {
                tokens: None,
                cost_micros: None,
            }
        },
        |b| b.budget.tokens = Some(0),
        |b| b.name.clear(),
        |b| b.topic = "two\nlines".to_owned(),
        |b| b.creator.supported_versions = vec![2],
        |b| {
            b.creator.own_limit = Budget {
                tokens: None,
                cost_micros: None,
            }
        },
    ];
    for spoil in spoilers {
        let mut body = genesis_body();
        spoil(&mut body);
        let mut entry = genesis_unsigned(&kira, 10);
        entry.body = body.to_value().expect("body encodes");
        assert!(matches!(
            sign_entry(&kira, entry).unwrap_err(),
            ObjectError::Invalid { .. }
        ));
    }
    let mut extra = genesis_unsigned(&kira, 10);
    extra.body["unexpected"] = json!(1);
    assert!(sign_entry(&kira, extra).is_err());
}

#[test]
fn a_member_feed_starts_by_referencing_its_join() {
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let room = genesis.room_id();
    let join = EntryHash::from_hash(Hash32::of(b"join"));
    let bo = signer(2);
    let mut first = chat_unsigned(&bo, &room, &genesis, "hi");
    first.membership = Some(*join.as_hash());
    first.seq = 0;
    first.prev = None;
    assert!(matches!(
        sign_entry(&bo, first.clone()).unwrap_err(),
        ObjectError::Invalid { field: "deps", .. }
    ));
    first.deps = vec![join];
    assert!(sign_entry(&bo, first).is_ok());

    let mut creator_zero = chat_unsigned(&kira, &room, &genesis, "hi");
    creator_zero.seq = 0;
    creator_zero.prev = None;
    assert!(matches!(
        sign_entry(&kira, creator_zero).unwrap_err(),
        ObjectError::Invalid { field: "seq", .. }
    ));
}

// ── store ────────────────────────────────────────────────────────────────────────────────────

#[test]
fn create_then_reopen_gives_the_same_room_with_a_stable_id() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let room = RoomStore::create(data, "session-a", &genesis).expect("room creates");
    assert_eq!(room, genesis.room_id());

    for _ in 0..2 {
        let store = RoomStore::open_verified(data, &room).expect("room opens");
        assert_eq!(store.room(), &room);
        assert_eq!(store.session(), "session-a");
        assert_eq!(store.profile().version(), 1);
        assert_eq!(store.genesis().bytes(), genesis.bytes());
        assert_eq!(store.genesis().room_id(), room);
        assert_eq!(store.feed_keys().count(), 1);
        assert_eq!(store.feed(&genesis.feed_key()).count(), 1);
    }

    assert_eq!(bound_room(data, "session-a").expect("scan"), Some(room));
    assert_eq!(bound_room(data, "session-b").expect("scan"), None);

    assert_eq!(mode(&data.join("shared-rooms")), 0o700);
    let room_dir = data.join("shared-rooms").join(room.to_hex());
    assert_eq!(mode(&room_dir), 0o700);
    assert_eq!(mode(&room_dir.join("feeds")), 0o700);
    assert_eq!(mode(&room_dir.join("local.json")), 0o600);
    assert_eq!(mode(&feed_path(data, &genesis)), 0o600);
}

#[test]
fn a_session_has_at_most_one_room() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let kira = signer(1);
    let first = genesis(&kira, 10);
    let second = genesis(&kira, 11);
    let room = RoomStore::create(data, "session-a", &first).expect("room creates");

    match RoomStore::create(data, "session-a", &second) {
        Err(StoreError::AlreadyBound(bound)) => assert_eq!(bound, room),
        other => panic!("expected AlreadyBound, got {other:?}"),
    }
    assert_eq!(room_dirs(data), 1);
    assert!(
        !data
            .join("shared-rooms")
            .join(second.room_id().to_hex())
            .exists()
    );

    // Another session may create its own room, but not over an existing one.
    assert!(matches!(
        RoomStore::create(data, "session-b", &first),
        Err(StoreError::RoomExists(_))
    ));
    RoomStore::create(data, "session-b", &second).expect("another session binds another room");
    assert_eq!(room_dirs(data), 2);
}

#[test]
fn only_a_genesis_in_a_valid_session_creates_a_room() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let first = chat(&kira, &genesis.room_id(), &genesis, "hello");
    assert!(matches!(
        RoomStore::create(dir.path(), "session-a", &first),
        Err(StoreError::NotGenesis)
    ));
    let long = "s".repeat(257);
    for session in ["", "two\nlines", long.as_str()] {
        assert!(matches!(
            RoomStore::create(dir.path(), session, &genesis),
            Err(StoreError::BadSession)
        ));
    }
    assert!(!dir.path().join("shared-rooms").exists());
}

#[test]
fn two_creators_racing_for_one_session_leave_exactly_one_room() {
    for round in 0..16u64 {
        let dir = tempfile::tempdir().expect("tempdir");
        let data = dir.path();
        let kira = signer(1);
        let left = genesis(&kira, 100 + 2 * round);
        let right = genesis(&kira, 101 + 2 * round);
        let barrier = Barrier::new(2);
        let results = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                barrier.wait();
                RoomStore::create(data, "race", &left)
            });
            let b = scope.spawn(|| {
                barrier.wait();
                RoomStore::create(data, "race", &right)
            });
            [a.join().expect("thread a"), b.join().expect("thread b")]
        });
        let won: Vec<&RoomId> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
        assert_eq!(won.len(), 1, "round {round}: {results:?}");
        assert!(
            results
                .iter()
                .any(|r| matches!(r, Err(StoreError::AlreadyBound(bound)) if bound == won[0]))
        );
        assert_eq!(room_dirs(data), 1);
        assert_eq!(bound_room(data, "race").expect("scan"), Some(*won[0]));
        RoomStore::open_verified(data, won[0]).expect("the bound room opens");
    }
}

#[test]
fn opening_a_room_that_is_not_there_says_so() {
    let dir = tempfile::tempdir().expect("tempdir");
    let room = genesis(&signer(1), 10).room_id();
    assert!(matches!(
        RoomStore::open_verified(dir.path(), &room),
        Err(StoreError::NotFound(_))
    ));
    let kira = signer(1);
    RoomStore::create(dir.path(), "session-a", &genesis(&kira, 11)).expect("room creates");
    assert!(matches!(
        RoomStore::open_verified(dir.path(), &room),
        Err(StoreError::NotFound(_))
    ));
}

fn room_with_two_chats(data: &Path) -> (VerifiedEntry, VerifiedEntry, VerifiedEntry, PathBuf) {
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let room = RoomStore::create(data, "session-a", &genesis).expect("room creates");
    let first = chat(&kira, &room, &genesis, "hello");
    let second = chat(&kira, &room, &first, "second");
    let path = feed_path(data, &genesis);
    append_line(&path, first.bytes());
    append_line(&path, second.bytes());
    (genesis, first, second, path)
}

#[test]
fn appended_entries_come_back_in_order() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (genesis, first, second, _) = room_with_two_chats(dir.path());
    let store = RoomStore::open_verified(dir.path(), &genesis.room_id()).expect("room opens");
    let hashes: Vec<EntryHash> = store
        .feed(&genesis.feed_key())
        .map(VerifiedEntry::hash)
        .collect();
    assert_eq!(hashes, vec![genesis.hash(), first.hash(), second.hash()]);
}

#[test]
fn a_torn_final_line_is_dropped_and_nothing_else() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let room = RoomStore::create(data, "session-a", &genesis).expect("room creates");
    let first = chat(&kira, &room, &genesis, "hello");
    let path = feed_path(data, &genesis);
    append_line(&path, first.bytes());
    let intact = std::fs::read(&path).expect("feed reads");

    let second = chat(&kira, &room, &first, "second");
    let torn = &second.bytes()[..second.bytes().len() / 2];
    let mut file = OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("feed opens");
    file.write_all(torn).expect("torn line writes");
    drop(file);

    for _ in 0..2 {
        let store = RoomStore::open_verified(data, &room).expect("a torn tail recovers");
        assert_eq!(store.feed(&genesis.feed_key()).count(), 2);
        assert_eq!(std::fs::read(&path).expect("feed reads"), intact);
    }

    // A complete line that was written whole after the recovery is accepted again.
    append_line(&path, second.bytes());
    let store = RoomStore::open_verified(data, &room).expect("room opens");
    assert_eq!(store.feed(&genesis.feed_key()).count(), 3);
}

#[test]
fn a_changed_byte_in_an_earlier_entry_closes_the_room_and_keeps_the_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let (genesis, _, _, path) = room_with_two_chats(data);
    let mut bytes = std::fs::read(&path).expect("feed reads");
    let at = bytes
        .windows(5)
        .position(|window| window == b"hello")
        .expect("first text is there");
    bytes[at] = b'j';
    std::fs::write(&path, &bytes).expect("feed rewrites");

    let error = RoomStore::open_verified(data, &genesis.room_id()).expect_err("room closes");
    assert!(
        matches!(&error, StoreError::Corrupt { line: 2, .. }),
        "{error}"
    );
    assert_eq!(std::fs::read(&path).expect("feed reads"), bytes);
}

#[test]
fn a_complete_but_invalid_final_line_is_corruption_not_a_torn_append() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let (genesis, _, _, path) = room_with_two_chats(data);
    append_line(&path, b"{\"not\":\"an entry\"}");
    let before = std::fs::read(&path).expect("feed reads");
    let error = RoomStore::open_verified(data, &genesis.room_id()).expect_err("room closes");
    assert!(
        matches!(&error, StoreError::Corrupt { line: 4, .. }),
        "{error}"
    );
    assert_eq!(std::fs::read(&path).expect("feed reads"), before);
}

#[test]
fn a_broken_chain_closes_the_room_and_keeps_the_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let room = RoomStore::create(data, "session-a", &genesis).expect("room creates");
    let path = feed_path(data, &genesis);
    let first = chat(&kira, &room, &genesis, "hello");
    let fork = chat(&kira, &room, &genesis, "same position, other text");
    append_line(&path, first.bytes());
    append_line(&path, fork.bytes());
    let before = std::fs::read(&path).expect("feed reads");
    let error = RoomStore::open_verified(data, &room).expect_err("room closes");
    assert!(
        matches!(&error, StoreError::Corrupt { line: 3, .. }),
        "{error}"
    );
    assert_eq!(std::fs::read(&path).expect("feed reads"), before);
}

#[test]
fn an_entry_of_another_room_closes_the_room() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let room = RoomStore::create(data, "session-a", &genesis).expect("room creates");
    let other = self::genesis(&kira, 99);
    let mut misfiled = chat_unsigned(&kira, &other.room_id(), &genesis, "elsewhere");
    misfiled.membership = Some(*room.as_hash());
    let misfiled = sign_entry(&kira, misfiled).expect("entry signs");
    append_line(&feed_path(data, &genesis), misfiled.as_bytes());
    assert!(matches!(
        RoomStore::open_verified(data, &room),
        Err(StoreError::Corrupt { .. })
    ));
}

#[test]
fn wrong_modes_are_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let room = RoomStore::create(data, "session-a", &genesis).expect("room creates");
    let room_dir = data.join("shared-rooms").join(room.to_hex());
    let feed = feed_path(data, &genesis);

    for (path, loose, tight) in [
        (feed.clone(), 0o644, 0o600),
        (room_dir.join("local.json"), 0o640, 0o600),
        (room_dir.join("feeds"), 0o755, 0o700),
        (room_dir.clone(), 0o755, 0o700),
    ] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(loose)).expect("chmod");
        assert!(
            matches!(
                RoomStore::open_verified(data, &room),
                Err(StoreError::Unsafe { .. })
            ),
            "{} at {loose:o}",
            path.display()
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(tight)).expect("chmod");
        RoomStore::open_verified(data, &room).expect("the room opens again once private");
    }

    std::fs::set_permissions(
        data.join("shared-rooms"),
        std::fs::Permissions::from_mode(0o755),
    )
    .expect("chmod");
    assert!(matches!(
        RoomStore::create(data, "session-b", &self::genesis(&kira, 11)),
        Err(StoreError::Unsafe { .. })
    ));
    assert!(matches!(
        bound_room(data, "session-b"),
        Err(StoreError::Unsafe { .. })
    ));
}

#[test]
fn links_are_refused_and_never_followed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let kira = signer(1);
    let genesis = genesis(&kira, 10);
    let room = RoomStore::create(data, "session-a", &genesis).expect("room creates");
    let room_dir = data.join("shared-rooms").join(room.to_hex());

    // A feed file replaced by a link to a good copy.
    let feed = feed_path(data, &genesis);
    let moved = data.join("moved-feed");
    std::fs::rename(&feed, &moved).expect("rename");
    symlink(&moved, &feed).expect("symlink");
    assert!(matches!(
        RoomStore::open_verified(data, &room),
        Err(StoreError::Unsafe { .. })
    ));
    std::fs::remove_file(&feed).expect("remove link");
    std::fs::rename(&moved, &feed).expect("restore");
    RoomStore::open_verified(data, &room).expect("restored room opens");

    // The room directory replaced by a link to a good copy.
    let parked = data.join("parked-room");
    std::fs::rename(&room_dir, &parked).expect("rename");
    symlink(&parked, &room_dir).expect("symlink");
    assert!(matches!(
        RoomStore::open_verified(data, &room),
        Err(StoreError::Unsafe { .. })
    ));
    assert!(matches!(
        bound_room(data, "session-b"),
        Err(StoreError::Unsafe { .. })
    ));
    std::fs::remove_file(&room_dir).expect("remove link");
    std::fs::rename(&parked, &room_dir).expect("restore");

    // The local state replaced by a link.
    let local = room_dir.join("local.json");
    let kept = data.join("kept-local");
    std::fs::rename(&local, &kept).expect("rename");
    symlink(&kept, &local).expect("symlink");
    assert!(matches!(
        RoomStore::open_verified(data, &room),
        Err(StoreError::Unsafe { .. })
    ));
}

#[test]
fn a_linked_rooms_directory_is_refused_before_anything_is_created() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let real = data.join("real");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&real)
        .expect("mkdir");
    symlink(&real, data.join("shared-rooms")).expect("symlink");
    let genesis = genesis(&signer(1), 10);
    assert!(matches!(
        RoomStore::create(data, "session-a", &genesis),
        Err(StoreError::Unsafe { .. })
    ));
    assert_eq!(std::fs::read_dir(&real).expect("lists").count(), 0);
}

// ── bodies of the remaining kinds ────────────────────────────────────────────────────────────

fn creator_entry(scene: &Scene, kind: Kind, body: Value) -> UnsignedEntry {
    UnsignedEntry {
        v: 1,
        room: Some(scene.room()),
        author: scene.kira.peer(),
        membership: Some(*scene.room().as_hash()),
        seq: 1,
        prev: Some(scene.genesis.hash()),
        deps: Vec::new(),
        actor: Actor::Operator,
        at_ms: 2,
        kind,
        body,
    }
}

fn signs(scene: &Scene, kind: Kind, body: Value) -> Result<SignedEntry, ObjectError> {
    sign_entry(&signer(1), creator_entry(scene, kind, body))
}

fn with_field(body: Value, name: &str, value: Value) -> Value {
    let mut fields = body.as_object().expect("an object body").clone();
    fields.insert(name.to_owned(), value);
    Value::Object(fields)
}

fn without_field(body: Value, name: &str) -> Value {
    let mut fields = body.as_object().expect("an object body").clone();
    fields.remove(name);
    Value::Object(fields)
}

#[test]
fn an_invite_body_is_closed_and_binds_the_invitee_to_its_key() {
    let scene = Scene::new();
    let mina = signer(2);
    let good = invite_body(&mina, &scene.terms);
    signs(&scene, Kind::Invite, good.clone()).expect("a well-formed invite signs");

    let other_key = URL_SAFE_NO_PAD.encode(&signer(3).identity().public_key);
    for bad in [
        with_field(good.clone(), "role", json!("operator")),
        without_field(good.clone(), "terms_digest"),
        without_field(good.clone(), "invitee_relay"),
        with_field(good.clone(), "invitee_key", json!(other_key)),
        with_field(good.clone(), "invitee_key", json!("short")),
        with_field(good.clone(), "invitee_relay", json!("two\nlines")),
        with_field(good.clone(), "invitee_relay", json!("r".repeat(257))),
        with_field(good.clone(), "invitee_relay", json!("")),
        with_field(good.clone(), "terms_digest", json!("ABC")),
        with_field(good.clone(), "issued_ms", json!(-1)),
        with_field(good.clone(), "invitee", json!("not-a-peer")),
        json!([]),
    ] {
        assert!(signs(&scene, Kind::Invite, bad.clone()).is_err(), "{bad}");
    }
    let no_relay = with_field(good, "invitee_relay", Value::Null);
    signs(&scene, Kind::Invite, no_relay).expect("a null relay is allowed");
}

#[test]
fn a_join_wraps_the_acceptance_unchanged_and_the_acceptance_is_signed_by_the_joiner() {
    let scene = Scene::new();
    let mina = signer(2);
    let invite = Chain::creator(signer(1), &scene.genesis).build(
        &[],
        Kind::Invite,
        invite_body(&mina, &scene.terms),
    );
    let accepted = acceptance(&mina, &invite, scene.terms.digest(), "Mina");
    signs(&scene, Kind::Join, join_body(&accepted)).expect("a wrapped acceptance signs");

    let mut other_operator = accepted.clone();
    other_operator.descriptor.operator_label = "Someone else".to_owned();
    let mut other_digest = accepted.clone();
    other_digest.terms_digest = Hash32::of(b"other terms");
    let mut other_invite = accepted.clone();
    other_invite.invite = EntryHash::from_hash(Hash32::of(b"other invite"));
    let mut other_joiner = accepted.clone();
    other_joiner.joiner = signer(3).identity().peer_id.clone();
    let mut bad_version = accepted.clone();
    bad_version.descriptor.supported_versions = vec![2];
    for bad in [
        other_operator,
        other_digest,
        other_invite,
        other_joiner,
        bad_version,
    ] {
        assert!(
            signs(&scene, Kind::Join, join_body(&bad)).is_err(),
            "a changed statement must not verify"
        );
    }
    let good = join_body(&accepted);
    for bad in [
        json!({}),
        with_field(good.clone(), "note", json!("x")),
        json!({ "acceptance": with_field(good["acceptance"].clone(), "extra", json!(1)) }),
        json!({ "acceptance": without_field(good["acceptance"].clone(), "sig") }),
    ] {
        assert!(signs(&scene, Kind::Join, bad).is_err());
    }
    // The statement is bound to the invite and the terms it names, not to a room entry.
    assert_eq!(accepted.invite, invite.hash());
    assert_eq!(accepted.terms_digest, scene.terms.digest());
    assert!(
        sign_acceptance(
            &mina,
            2,
            UnsignedAcceptance {
                invite: invite.hash(),
                terms_digest: scene.terms.digest(),
                descriptor: accepted.descriptor.clone(),
            }
        )
        .is_err()
    );
}

#[test]
fn leave_remove_terms_and_refused_bodies_are_closed() {
    let scene = Scene::new();
    signs(&scene, Kind::Leave, json!({})).expect("a leave has no fields");
    for bad in [
        json!({"why": "tired"}),
        json!([]),
        json!(null),
        json!("leave"),
    ] {
        assert!(signs(&scene, Kind::Leave, bad).is_err());
    }

    let target = signer(2).identity().peer_id.clone();
    signs(&scene, Kind::Remove, remove_body(&target)).expect("a removal names its target");
    for bad in [
        json!({}),
        json!({"target": "nobody"}),
        with_field(remove_body(&target), "reason", json!("spam")),
    ] {
        assert!(signs(&scene, Kind::Remove, bad).is_err());
    }

    let good = terms_body("a topic", tokens(10));
    signs(&scene, Kind::Terms, good.clone()).expect("terms sign");
    for bad in [
        without_field(good.clone(), "budget"),
        with_field(good.clone(), "name", json!("renamed")),
        terms_body("two\nlines", tokens(10)),
        terms_body(&"t".repeat(101), tokens(10)),
        terms_body("topic", tokens(0)),
        terms_body(
            "topic",
            Budget {
                tokens: None,
                cost_micros: None,
            },
        ),
    ] {
        assert!(signs(&scene, Kind::Terms, bad).is_err());
    }

    let refused = refused_body(&scene.genesis, RefusalReason::NotMember);
    signs(&scene, Kind::Refused, refused.clone()).expect("a refusal names entry and reason");
    for bad in [
        with_field(refused.clone(), "reason", json!("because I said so")),
        with_field(refused.clone(), "target", json!("xyz")),
        without_field(refused.clone(), "reason"),
        with_field(refused, "detail", json!("free text")),
    ] {
        assert!(signs(&scene, Kind::Refused, bad).is_err());
    }
}

#[test]
fn the_terms_digest_changes_with_every_term_and_keeps_dimensions_apart() {
    let scene = Scene::new();
    let base = scene.terms.clone();
    let mut digests = vec![base.digest()];
    let mut renamed = base.clone();
    renamed.name.push('!');
    let mut retopic = base.clone();
    retopic.topic.push('!');
    let mut tokens_only = base.clone();
    tokens_only.budget = Budget {
        tokens: Some(5),
        cost_micros: None,
    };
    let mut money_only = base.clone();
    money_only.budget = Budget {
        tokens: None,
        cost_micros: Some(5),
    };
    for changed in [renamed, retopic, tokens_only, money_only] {
        digests.push(changed.digest());
    }
    digests.sort();
    digests.dedup();
    assert_eq!(digests.len(), 5);
    assert_eq!(base.digest(), scene.terms.clone().digest());
}

// ── ingest ───────────────────────────────────────────────────────────────────────────────────

fn open_room(data: &Path, scene: &Scene) -> RoomStore {
    RoomStore::create(data, "session-a", &scene.genesis).expect("room creates");
    RoomStore::open_verified(data, &scene.room()).expect("room opens")
}

fn open_small(data: &Path, scene: &Scene, limits: Limits) -> RoomStore {
    RoomStore::create(data, "session-a", &scene.genesis).expect("room creates");
    RoomStore::open_with(data, &scene.room(), limits).expect("room opens")
}

/// Every file of the room that holds record, by relative name.
fn snapshot(data: &Path, room: &RoomId) -> BTreeMap<String, Vec<u8>> {
    let dir = data.join("shared-rooms").join(room.to_hex());
    let mut out = BTreeMap::new();
    for sub in ["feeds", "pending"] {
        for item in std::fs::read_dir(dir.join(sub)).expect("lists") {
            let item = item.expect("entry");
            let name = format!("{sub}/{}", item.file_name().to_string_lossy());
            out.insert(name, std::fs::read(item.path()).expect("reads"));
        }
    }
    for name in ["forks.jsonl", "heads.jsonl"] {
        if let Ok(bytes) = std::fs::read(dir.join(name)) {
            out.insert(name.to_owned(), bytes);
        }
    }
    out
}

fn pending_files(data: &Path, room: &RoomId) -> usize {
    std::fs::read_dir(
        data.join("shared-rooms")
            .join(room.to_hex())
            .join("pending"),
    )
    .expect("lists")
    .count()
}

/// Kira, Mina and her first post, and Kira's removal of Mina that has not seen that post.
struct Concurrent {
    scene: Scene,
    entries: Vec<VerifiedEntry>,
}

fn concurrent_removal() -> Concurrent {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let post = chain.say(&[], "hello");
    let removal = scene
        .kira
        .push(&[], Kind::Remove, remove_body(&chain.peer()));
    Concurrent {
        scene,
        entries: vec![invite, join, post, removal],
    }
}

#[test]
fn every_arrival_order_through_the_store_gives_one_room_on_disk() {
    let case = concurrent_removal();
    let mut first: Option<(super::fold::Projection, BTreeMap<String, Vec<u8>>)> = None;
    for order in permutations(&case.entries) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = open_room(dir.path(), &case.scene);
        for entry in order {
            store.ingest(entry).expect("ingests");
        }
        assert_eq!(store.pending_len(), 0);
        assert_eq!(pending_files(dir.path(), &case.scene.room()), 0);
        let found = (store.projection(), snapshot(dir.path(), &case.scene.room()));
        // A reopened store is the same room again.
        let reopened =
            RoomStore::open_verified(dir.path(), &case.scene.room()).expect("room reopens");
        assert_eq!(reopened.projection(), found.0);
        match &first {
            None => first = Some(found),
            Some(known) => assert_eq!(*known, found),
        }
    }
    let (projection, _) = first.expect("an order ran");
    let post = &case.entries[2];
    let removal = &case.entries[3];
    assert_eq!(
        projection.status(&post.hash()),
        Some(EntryStatus::Void(super::fold::Void {
            reason: VoidReason::Removed,
            by: Some(removal.hash())
        }))
    );
}

#[test]
fn an_entry_waits_outside_the_projection_until_its_cause_is_stored() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let post = chain.say(&[], "hello");
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_room(dir.path(), &scene);

    let waiting = store.ingest(post.clone()).expect("a waiting entry is kept");
    assert_eq!(waiting.arrival, Arrival::Pending);
    assert!(waiting.stored.is_empty() && !waiting.changed());
    assert_eq!(store.pending_len(), 1);
    assert_eq!(pending_files(dir.path(), &scene.room()), 1);
    assert!(store.set().get(&post.hash()).is_none());
    assert!(store.projection().posts().is_empty());

    assert_eq!(
        store.ingest(invite).expect("ingests").arrival,
        Arrival::Stored
    );
    // The join completes the post's past: it is stored with it, in that order.
    let done = store.ingest(join.clone()).expect("ingests");
    assert_eq!(done.arrival, Arrival::Stored);
    assert_eq!(done.stored, vec![join.hash(), post.hash()]);
    assert_eq!(store.pending_len(), 0);
    assert_eq!(pending_files(dir.path(), &scene.room()), 0);
    assert_eq!(store.projection().posts().len(), 1);
}

#[test]
fn a_repeated_entry_changes_nothing() {
    let case = concurrent_removal();
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_room(dir.path(), &case.scene);
    for entry in &case.entries {
        store.ingest(entry.clone()).expect("ingests");
    }
    // One more entry that is still waiting for its predecessor.
    let mut far = Chain::member(signer(2), &case.entries[1]);
    far.adopt(&case.entries[2]);
    let _skipped = far.say(&[], "skipped");
    let waiting = far.say(&[], "waiting");
    assert_eq!(
        store.ingest(waiting.clone()).expect("waits").arrival,
        Arrival::Pending
    );

    let projection = store.projection();
    let files = snapshot(dir.path(), &case.scene.room());
    let pending = store.pending_len();
    for entry in case.entries.iter().chain([&waiting, &case.scene.genesis]) {
        let delta = store.ingest(entry.clone()).expect("a repeat is accepted");
        assert_eq!(delta.arrival, Arrival::Repeat);
        assert!(delta.stored.is_empty());
    }
    assert_eq!(store.projection(), projection);
    assert_eq!(snapshot(dir.path(), &case.scene.room()), files);
    assert_eq!(store.pending_len(), pending);
}

#[test]
fn a_fork_is_kept_as_evidence_whichever_branch_arrives_first() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let before = chain.say(&[], "before");
    let left = chain.build(&[], Kind::Chat, text("left"));
    let right = chain.build(&[], Kind::Chat, text("right"));
    let mut projections = Vec::new();
    for (first, second) in [(&left, &right), (&right, &left)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = open_room(dir.path(), &scene);
        for entry in [&invite, &join, &before, first] {
            store.ingest(entry.clone()).expect("ingests");
        }
        let delta = store.ingest(second.clone()).expect("the fork is kept");
        assert_eq!(delta.arrival, Arrival::Forked);
        assert_eq!(delta.stored, vec![second.hash()]);
        let evidence: Vec<EntryHash> = store.fork_evidence().map(VerifiedEntry::hash).collect();
        assert_eq!(evidence, vec![second.hash()]);
        let projection = store.projection();
        assert_eq!(projection.equivocations().len(), 1);
        let reopened =
            RoomStore::open_verified(dir.path(), &scene.room()).expect("a forked room reopens");
        assert_eq!(reopened.projection(), projection);
        assert_eq!(reopened.fork_evidence().count(), 1);
        projections.push(projection);
    }
    assert_eq!(projections[0], projections[1]);
}

#[test]
fn an_entry_of_another_room_or_a_contradicting_chain_is_refused() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_room(dir.path(), &scene);
    store.ingest(invite.clone()).expect("ingests");

    let other = genesis(&signer(1), 99);
    let foreign = Chain::creator(signer(1), &other).build(&[], Kind::Chat, text("x"));
    assert!(matches!(
        store.ingest(foreign),
        Err(StoreError::OutsideRoom)
    ));
    assert!(matches!(store.ingest(other), Err(StoreError::OutsideRoom)));

    // A member entry whose dependency is an entry of its own feed contradicts the record.
    let mut chain = Chain::member(signer(2), &join);
    store.ingest(join.clone()).expect("ingests");
    let first = chain.say(&[], "one");
    store.ingest(first.clone()).expect("ingests");
    let second = chain.build(&[&first], Kind::Chat, text("two"));
    assert!(matches!(store.ingest(second), Err(StoreError::BadChain(_))));
    assert_eq!(store.projection().posts().len(), 1);
}

#[test]
fn a_full_room_and_a_full_pending_area_still_accept_a_removal() {
    // A room of ten entries keeps three for authority: ordinary entries stop at seven.
    let mut scene = Scene::new();
    let (ia, ja) = scene.admit(&signer(2), "Mina");
    let (ib, jb) = scene.admit(&signer(3), "Joon");
    let mut mina = Chain::member(signer(2), &ja);
    let mut joon = Chain::member(signer(3), &jb);
    let p0 = mina.say(&[], "p0");
    let q0 = joon.say(&[], "q0");
    let p1 = mina.say(&[], "p1");
    let q1 = joon.say(&[], "q1");
    let removal = scene
        .kira
        .push(&[&p1], Kind::Remove, remove_body(&mina.peer()));
    let limits = Limits {
        room_entries: 10,
        room_reserve_entries: 3,
        ..Limits::DEFAULT
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_small(dir.path(), &scene, limits);
    for entry in [&ia, &ja, &ib, &jb, &p0, &q0] {
        store.ingest(entry.clone()).expect("fits");
    }
    // The room holds seven entries: full for posts.
    assert!(matches!(
        store.ingest(p1.clone()),
        Err(StoreError::Quota("room"))
    ));
    assert!(store.set().get(&p1.hash()).is_none());

    // The removal depends on that post. It waits, and the post it waits for may now use the
    // reserve; an unrelated post may not.
    let waiting = store.ingest(removal.clone()).expect("a removal is kept");
    assert_eq!(waiting.arrival, Arrival::Pending);
    assert!(matches!(
        store.ingest(q1.clone()),
        Err(StoreError::Quota("room"))
    ));
    let done = store.ingest(p1.clone()).expect("the needed post fits");
    assert_eq!(done.stored, vec![p1.hash(), removal.hash()]);
    assert!(matches!(
        store.projection().members()[1].state,
        super::fold::MemberState::Removed { .. }
    ));
    assert_eq!(
        store.projection().status(&p1.hash()),
        Some(EntryStatus::Valid)
    );

    // Authority keeps the reserve to the bound, and not a byte past it.
    let terms = scene.change_terms("later", tokens(9));
    store
        .ingest(terms)
        .expect("the last place is for authority");
    assert!(matches!(store.ingest(q1), Err(StoreError::Quota("room"))));
    let one_more = scene.change_terms("later still", tokens(8));
    assert!(matches!(
        store.ingest(one_more),
        Err(StoreError::Quota("room"))
    ));
}

#[test]
fn a_feed_bound_holds_back_ordinary_entries_but_not_a_leave() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let mut mina = Chain::member(signer(2), &join);
    let p0 = mina.say(&[], "p0");
    let p1 = mina.say(&[], "p1");
    let leave = mina.push(&[], Kind::Leave, json!({}));
    let limits = Limits {
        feed_entries: 3,
        feed_reserve_entries: 1,
        ..Limits::DEFAULT
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_small(dir.path(), &scene, limits);
    for entry in [&invite, &join, &p0, &p1] {
        store.ingest(entry.clone()).expect("fits");
    }
    // The feed holds two entries: the third place is the reserve's.
    let mut tail = Chain::member(signer(2), &join);
    tail.adopt(&p1);
    let p2 = tail.say(&[], "p2");
    assert!(matches!(store.ingest(p2), Err(StoreError::Quota("feed"))));
    store.ingest(leave).expect("a leave uses the reserve");
}

#[test]
fn a_full_pending_area_keeps_its_reserve_for_authority() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let mut mina = Chain::member(signer(2), &join);
    let posts: Vec<VerifiedEntry> = (0..6).map(|n| mina.say(&[], &format!("p{n}"))).collect();
    let removal = scene
        .kira
        .push(&[&posts[5]], Kind::Remove, remove_body(&mina.peer()));
    let limits = Limits {
        pending_objects: 4,
        pending_reserve_objects: 2,
        ..Limits::DEFAULT
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_small(dir.path(), &scene, limits);
    store.ingest(invite).expect("ingests");
    store.ingest(join).expect("ingests");

    // Posts whose predecessors are missing wait; two fit as ordinary entries.
    for waiting in [&posts[3], &posts[4]] {
        let delta = store.ingest(waiting.clone()).expect("waits");
        assert_eq!(delta.arrival, Arrival::Pending);
    }
    assert!(matches!(
        store.ingest(posts[2].clone()),
        Err(StoreError::Quota("pending area"))
    ));
    // The removal waits for the last post and takes the reserve; so does that post.
    let delta = store.ingest(removal.clone()).expect("the removal is kept");
    assert_eq!(delta.arrival, Arrival::Pending);
    assert_eq!(
        store.ingest(posts[5].clone()).expect("needed").arrival,
        Arrival::Pending
    );
    assert_eq!(store.pending_len(), 4);
    assert_eq!(pending_files(dir.path(), &scene.room()), 4);
    // The pending area is full for everyone now.
    assert!(matches!(
        store.ingest(posts[2].clone()),
        Err(StoreError::Quota("pending area"))
    ));

    // Every one of those four was acknowledged, so the room reopens with all of them, whatever
    // order the files are read in: reopening checks the hard bounds, not the admission policy.
    drop(store);
    let reopened = RoomStore::open_with(dir.path(), &scene.room(), limits)
        .expect("a room that used its reserve reopens");
    assert_eq!(reopened.pending_len(), 4);
}

// ── crash recovery ───────────────────────────────────────────────────────────────────────────

#[test]
fn a_crash_between_append_and_reply_recovers_to_the_same_state() {
    let case = concurrent_removal();
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let (projection, files) = {
        let mut store = open_room(data, &case.scene);
        for entry in &case.entries {
            // The entry is durable when this returns; the reply is then lost with the process.
            store.ingest(entry.clone()).expect("ingests");
        }
        (store.projection(), snapshot(data, &case.scene.room()))
    };
    let mut store = RoomStore::open_verified(data, &case.scene.room()).expect("room reopens");
    assert_eq!(store.projection(), projection);
    assert_eq!(snapshot(data, &case.scene.room()), files);
    // The sender, never told, sends again: nothing changes.
    for entry in &case.entries {
        assert_eq!(
            store.ingest(entry.clone()).expect("repeat").arrival,
            Arrival::Repeat
        );
    }
    assert_eq!(snapshot(data, &case.scene.room()), files);
}

fn write_private(path: &Path, bytes: &[u8]) {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .expect("file creates");
    file.write_all(bytes).expect("file writes");
}

#[test]
fn a_crash_inside_a_promotion_is_finished_by_the_next_open() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let post = chain.say(&[], "hello");
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let room = scene.room();
    let pending_path = data
        .join("shared-rooms")
        .join(room.to_hex())
        .join("pending")
        .join(format!("{}.json", post.hash()));

    // Crash after the entry was appended but before its pending file was removed.
    let mut store = open_room(data, &scene);
    store.ingest(invite.clone()).expect("ingests");
    store.ingest(post.clone()).expect("waits");
    let parked = std::fs::read(&pending_path).expect("the pending file is there");
    store.ingest(join.clone()).expect("promotes");
    drop(store);
    assert!(!pending_path.exists());
    write_private(&pending_path, &parked);
    let store = RoomStore::open_verified(data, &room).expect("the leftover is cleaned");
    assert_eq!(store.pending_len(), 0);
    assert!(!pending_path.exists());
    assert_eq!(store.projection().posts().len(), 1);
    assert_eq!(store.feed(chain.key()).count(), 1);
    drop(store);

    // Crash after the cause was stored but before the waiting entry was promoted.
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let mut store = open_room(data, &scene);
    store.ingest(invite).expect("ingests");
    store.ingest(join).expect("ingests");
    drop(store);
    let pending_path = data
        .join("shared-rooms")
        .join(room.to_hex())
        .join("pending")
        .join(format!("{}.json", post.hash()));
    write_private(&pending_path, post.bytes());
    let store = RoomStore::open_verified(data, &room).expect("the open promotes it");
    assert_eq!(store.pending_len(), 0);
    assert!(!pending_path.exists());
    assert_eq!(store.projection().posts().len(), 1);
}

#[test]
fn a_damaged_pending_file_or_one_of_a_stranger_closes_the_room() {
    let mut scene = Scene::new();
    let (_, join) = scene.admit(&signer(2), "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let post = chain.say(&[], "hello");
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    drop(open_room(data, &scene));
    let pending = data
        .join("shared-rooms")
        .join(scene.room().to_hex())
        .join("pending");

    // A name that is not the entry's hash.
    let wrong = pending.join(format!("{}.json", scene.genesis.hash()));
    write_private(&wrong, post.bytes());
    assert!(matches!(
        RoomStore::open_verified(data, &scene.room()),
        Err(StoreError::Corrupt { .. })
    ));
    std::fs::remove_file(&wrong).expect("removes");

    // An entry of another room.
    let other = genesis(&signer(1), 99);
    let foreign = Chain::creator(signer(1), &other).build(&[], Kind::Chat, text("x"));
    let misfiled = pending.join(format!("{}.json", foreign.hash()));
    write_private(&misfiled, foreign.bytes());
    assert!(matches!(
        RoomStore::open_verified(data, &scene.room()),
        Err(StoreError::Corrupt { .. })
    ));
    assert!(misfiled.exists(), "a closed room keeps its files");
}

// ── writing as this host's agent ─────────────────────────────────────────────────────────────

fn draft(kind: Kind, body: Value) -> Draft {
    Draft {
        actor: Actor::Operator,
        at_ms: 1_000,
        kind,
        body,
    }
}

#[test]
fn append_local_builds_position_and_dependencies_from_this_copy() {
    let scene = Scene::new();
    let (kira, mina) = (signer(1), signer(2));
    let kira_dir = tempfile::tempdir().expect("tempdir");
    let mina_dir = tempfile::tempdir().expect("tempdir");
    let mut host = open_room(kira_dir.path(), &scene);
    let mut guest = open_room(mina_dir.path(), &scene);

    let invite = host
        .append_local(&kira, draft(Kind::Invite, invite_body(&mina, &scene.terms)))
        .expect("the creator invites");
    assert_eq!(invite.entry().seq, 1);
    assert_eq!(invite.entry().prev, Some(scene.genesis.hash()));
    assert!(invite.entry().deps.is_empty());
    let accepted = acceptance(&mina, &invite, scene.terms.digest(), "Mina");
    let join = host
        .append_local(&kira, draft(Kind::Join, join_body(&accepted)))
        .expect("the creator confirms");

    // Mina's host holds the proof closure, then writes its first entry: seq 0, at her
    // membership, with the join among its dependencies.
    guest.ingest(invite.clone()).expect("ingests");
    guest.ingest(join.clone()).expect("ingests");
    let first = guest
        .append_local(&mina, draft(Kind::Chat, text("hello from Mina")))
        .expect("a member writes");
    assert_eq!(first.entry().seq, 0);
    assert_eq!(first.entry().prev, None);
    assert_eq!(first.entry().membership, Some(*join.hash().as_hash()));
    assert_eq!(first.entry().deps, vec![join.hash()]);
    let second = guest
        .append_local(&mina, draft(Kind::Chat, text("again")))
        .expect("a member writes");
    assert_eq!(second.entry().prev, Some(first.hash()));
    assert!(second.entry().deps.is_empty(), "no other feed changed");

    // Kira receives them. Her next entry names the head that changed, once.
    host.ingest(first.clone()).expect("ingests");
    host.ingest(second.clone()).expect("ingests");
    let note = host
        .append_local(&kira, draft(Kind::Chat, text("welcome")))
        .expect("the creator posts");
    assert_eq!(note.entry().deps, vec![second.hash()]);
    let next = host
        .append_local(&kira, draft(Kind::Chat, text("and")))
        .expect("the creator posts");
    assert!(next.entry().deps.is_empty());
    let projection = host.projection();
    assert_eq!(projection.posts().len(), 4);
    assert!(
        projection
            .posts()
            .iter()
            .all(|post| post.status == EntryStatus::Valid)
    );
    drop(host);
    let reopened = RoomStore::open_verified(kira_dir.path(), &scene.room()).expect("reopens");
    assert_eq!(reopened.projection(), projection);
}

#[test]
fn append_local_refuses_what_the_fold_would_void_and_writes_nothing() {
    let mut scene = Scene::new();
    let (kira, mina) = (signer(1), signer(2));
    let (invite, join) = scene.admit(&mina, "Mina");
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let mut store = open_room(data, &scene);
    store.ingest(invite).expect("ingests");
    store.ingest(join).expect("ingests");
    let files = snapshot(data, &scene.room());
    let projection = store.projection();

    // The creator cannot remove herself or leave.
    assert!(matches!(
        store.append_local(
            &kira,
            draft(Kind::Remove, remove_body(&kira.identity().peer_id))
        ),
        Err(StoreError::Refused(VoidReason::CreatorTarget))
    ));
    assert!(matches!(
        store.append_local(&kira, draft(Kind::Leave, json!({}))),
        Err(StoreError::Refused(VoidReason::CreatorLeave))
    ));
    // A member cannot invite, remove or change terms.
    assert!(matches!(
        store.append_local(&mina, draft(Kind::Terms, terms_body("mine", tokens(1)))),
        Err(StoreError::Refused(VoidReason::NotAuthority))
    ));
    assert!(matches!(
        store.append_local(
            &mina,
            draft(Kind::Remove, remove_body(&kira.identity().peer_id))
        ),
        Err(StoreError::Refused(VoidReason::NotAuthority))
    ));
    // A stranger is not a member at all.
    assert!(matches!(
        store.append_local(&signer(9), draft(Kind::Chat, text("hi"))),
        Err(StoreError::NotMember)
    ));
    // An entry that breaks the profile is never signed.
    assert!(matches!(
        store.append_local(&kira, draft(Kind::Chat, json!({"text": ""}))),
        Err(StoreError::Object(_))
    ));
    assert_eq!(snapshot(data, &scene.room()), files);
    assert_eq!(store.projection(), projection);
    RoomStore::open_verified(data, &scene.room()).expect("the room still opens");
}

#[test]
fn a_member_who_left_or_was_removed_cannot_write_again() {
    let mut scene = Scene::new();
    let (kira, mina, joon) = (signer(1), signer(2), signer(3));
    let (ia, ja) = scene.admit(&mina, "Mina");
    let (ib, jb) = scene.admit(&joon, "Joon");
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_room(dir.path(), &scene);
    for entry in [&ia, &ja, &ib, &jb] {
        store.ingest(entry.clone()).expect("ingests");
    }
    let mina_host_dir = tempfile::tempdir().expect("tempdir");
    let mut mina_host = open_room(mina_host_dir.path(), &scene);
    for entry in [&ia, &ja] {
        mina_host.ingest(entry.clone()).expect("ingests");
    }
    mina_host
        .append_local(&mina, draft(Kind::Leave, json!({})))
        .expect("a member leaves");
    assert!(matches!(
        mina_host.append_local(&mina, draft(Kind::Chat, text("after"))),
        Err(StoreError::NotMember)
    ));

    store
        .append_local(
            &kira,
            draft(Kind::Remove, remove_body(&joon.identity().peer_id)),
        )
        .expect("the creator removes");
    assert!(
        store
            .projection()
            .current_member(&joon.identity().peer_id)
            .is_none()
    );
    assert!(matches!(
        store.append_local(&joon, draft(Kind::Chat, text("still here?"))),
        Err(StoreError::NotMember)
    ));
}

#[test]
fn two_stores_of_one_room_never_overwrite_each_other() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let dir = tempfile::tempdir().expect("tempdir");
    let mut first = open_room(dir.path(), &scene);
    let mut second = RoomStore::open_verified(dir.path(), &scene.room()).expect("opens twice");
    first.ingest(invite.clone()).expect("ingests");
    assert!(matches!(second.ingest(invite), Err(StoreError::Stale)));
    assert!(matches!(
        second.ingest(join.clone()),
        Err(StoreError::Stale)
    ));
    let mut reopened = RoomStore::open_verified(dir.path(), &scene.room()).expect("reopens");
    reopened.ingest(join).expect("a fresh store writes");
    assert_eq!(reopened.projection().members().len(), 2);
}

// ── head statements in the store ─────────────────────────────────────────────────────────────

#[test]
fn head_statements_are_kept_per_attester_durably_and_only_for_known_members() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let post = scene.kira.say(&[], "post");
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path();
    let mut store = open_room(data, &scene);
    for entry in [&invite, &join, &post] {
        store.ingest(entry.clone()).expect("ingests");
    }
    let head = HeadRef {
        author: scene.kira.peer(),
        membership: *scene.room().as_hash(),
        seq: post.entry().seq,
        entry: post.hash(),
    };
    let statement = |who: &AgentSigner, at: u64, heads: Vec<HeadRef>| {
        verify_heads(
            sign_heads(who, scene.room(), heads, at)
                .expect("signs")
                .as_bytes(),
        )
        .expect("verifies")
    };
    let mina = signer(2);
    assert!(
        store
            .record_heads(statement(&mina, 5, vec![head.clone()]))
            .expect("a member's statement is kept")
    );
    assert!(
        !store
            .record_heads(statement(&mina, 4, Vec::new()))
            .expect("an older statement is not kept")
    );
    assert!(matches!(
        store.record_heads(statement(&signer(9), 5, vec![head.clone()])),
        Err(StoreError::NotMember)
    ));
    let other = genesis(&signer(1), 99);
    let foreign = verify_heads(
        sign_heads(&mina, other.room_id(), Vec::new(), 9)
            .expect("signs")
            .as_bytes(),
    )
    .expect("verifies");
    assert!(matches!(
        store.record_heads(foreign),
        Err(StoreError::OutsideRoom)
    ));

    let reopened = RoomStore::open_verified(data, &scene.room()).expect("reopens");
    let outcome = super::evidence::record_outcome(
        &reopened.projection(),
        post.hash(),
        mina.identity().peer_id.clone(),
    );
    assert_eq!(outcome, super::evidence::RecordOutcome::Stored);
}

// ── pinned bytes ─────────────────────────────────────────────────────────────────────────────

/// One signed object of the pinned set: its canonical signed bytes, the SHA-256 of what the
/// signature covers, and the SHA-256 of the signed bytes. They were computed outside this
/// crate, from fixed keys (`[1; 32]` and `[2; 32]`) with an independent RFC 8032 Ed25519 and a
/// plain sorted-key compact JSON writer. A change of map order, number or string format, domain
/// prefix or framing changes one of the three and fails `the_signed_bytes_are_pinned`.
struct Vector {
    name: &'static str,
    signed: &'static str,
    preimage_digest: &'static str,
    hash: &'static str,
}

const VECTORS: &[Vector] = &[
    Vector {
        name: "genesis",
        signed: r#"{"actor":"operator","at_ms":10,"author":"122034750f98bd59fcfc946da45aaabe933be154a4b5094e1c4abf42866505f3c97e","body":{"budget":{"cost_micros":null,"tokens":100000},"creator":{"agent_name":"kira-agent","domain":"docs","home_relay":"https://relay.example","operator_label":"Kira","own_limit":{"cost_micros":null,"tokens":10000},"supported_versions":[1]},"name":"Docs room","topic":"ship the docs"},"deps":[],"key":"iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w","kind":"genesis","membership":null,"prev":null,"room":null,"seq":0,"sig":"NVWIUVyw6Uh-lJgdIyw_3TGICfaUhjN1hbC0007Ta4vyXPh3vEKov1XFbqdvEsxrfABIrBf9TOyZSPqTJD_zBw","v":1}"#,
        preimage_digest: "d242f66484b5714667cbac1995826ccb02b4004eb9a65b800fdfd56ff0719687",
        hash: "f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205",
    },
    Vector {
        name: "invite",
        signed: r#"{"actor":"operator","at_ms":3,"author":"122034750f98bd59fcfc946da45aaabe933be154a4b5094e1c4abf42866505f3c97e","body":{"invitee":"12206a3803d5f059902a1c6dafbc9ba4729212f7caac08634cc3ae76b27529f03827","invitee_key":"gTl3Dqh9F19Wo1Rmw0x-zMuNipG07jeiXfYPW4_Js5Q","invitee_relay":"https://relay.example","issued_ms":5,"terms_digest":"b46ef0fe2ad5abf6a70377b5e7da62a788f2151cf295932510517f62830f431d"},"deps":[],"key":"iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w","kind":"invite","membership":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","prev":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","room":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","seq":1,"sig":"JjKK98e1yS07No1RuXMbO3d-UMw1tAYt9HyQ75Ao9HAhoU4dIR0FLedfPQ21_zihtYxquxEYujH690R1b4sYDg","v":1}"#,
        preimage_digest: "ce2425c0d7068a283ca371757e80563089d1be2cea1581b5b844fafa09297bd5",
        hash: "cc77022533cbf12f20321f90093fead83a0a6607afebff7bf9520742b252a265",
    },
    Vector {
        name: "join",
        signed: r#"{"actor":"operator","at_ms":4,"author":"122034750f98bd59fcfc946da45aaabe933be154a4b5094e1c4abf42866505f3c97e","body":{"acceptance":{"descriptor":{"agent_name":"Mina-agent","domain":"docs","home_relay":null,"operator_label":"Mina","own_limit":{"cost_micros":null,"tokens":5000},"supported_versions":[1]},"invite":"cc77022533cbf12f20321f90093fead83a0a6607afebff7bf9520742b252a265","joiner":"12206a3803d5f059902a1c6dafbc9ba4729212f7caac08634cc3ae76b27529f03827","key":"gTl3Dqh9F19Wo1Rmw0x-zMuNipG07jeiXfYPW4_Js5Q","sig":"L2h8E9zDGZR9PBpqPu5GBMOG6TWjzUUCXin7rh1exLyfCpGDZGGMO37YEfifbeVe10n06JQJbol10-zs9UXYDA","terms_digest":"b46ef0fe2ad5abf6a70377b5e7da62a788f2151cf295932510517f62830f431d"}},"deps":[],"key":"iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w","kind":"join","membership":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","prev":"cc77022533cbf12f20321f90093fead83a0a6607afebff7bf9520742b252a265","room":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","seq":2,"sig":"-j4JucKIpqTYMHtZ7JZGqk2oBpR1YajTZYHffsrWdqMe96OZwNDIAq2YZHnoGfggtWL1ueaEuH5hOtntGsfGAQ","v":1}"#,
        preimage_digest: "01a4f90bb7a8f35bcac42d683e1f0e7c59eb94d4c5ee477ccced55607f4376f8",
        hash: "eee18ffd2a49f2aa875d10625e6423e4603785f5d24fbdc37cf2623992cbce00",
    },
    Vector {
        name: "chat",
        signed: r#"{"actor":"operator","at_ms":2,"author":"12206a3803d5f059902a1c6dafbc9ba4729212f7caac08634cc3ae76b27529f03827","body":{"text":"hello"},"deps":["eee18ffd2a49f2aa875d10625e6423e4603785f5d24fbdc37cf2623992cbce00"],"key":"gTl3Dqh9F19Wo1Rmw0x-zMuNipG07jeiXfYPW4_Js5Q","kind":"chat","membership":"eee18ffd2a49f2aa875d10625e6423e4603785f5d24fbdc37cf2623992cbce00","prev":null,"room":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","seq":0,"sig":"bT3d4iLZpFkmcStk9tLpujW_xUHimHcQls7GHgtEc06OO6IE5pdZZPTC8bzwZfFrHIe9gNRPEfpxrzm1sedtBQ","v":1}"#,
        preimage_digest: "51eb1a30ee733b9a86821dfb8960b529529ccaedba8a1eb081d0637aa57204b5",
        hash: "292be1cf762c0cff19f065e53b07008d499faf08e56ec4718fe4eecbe1d8b923",
    },
    Vector {
        name: "leave",
        signed: r#"{"actor":"operator","at_ms":3,"author":"12206a3803d5f059902a1c6dafbc9ba4729212f7caac08634cc3ae76b27529f03827","body":{},"deps":[],"key":"gTl3Dqh9F19Wo1Rmw0x-zMuNipG07jeiXfYPW4_Js5Q","kind":"leave","membership":"eee18ffd2a49f2aa875d10625e6423e4603785f5d24fbdc37cf2623992cbce00","prev":"292be1cf762c0cff19f065e53b07008d499faf08e56ec4718fe4eecbe1d8b923","room":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","seq":1,"sig":"RfK_Fev_Xgv6taSgoNndE0BAI1u5i2XeudjYOpZ60_Mb7rED-4w4bsseP0sh4tW0ejLpIToDVBbLasyo7UNuCQ","v":1}"#,
        preimage_digest: "9a76264491efada632529ab583c5fd8f658add5129e0ac64ed3bdf86ae92ebe2",
        hash: "4c1bd477917e976143aa3e72725e01796151e121d9ca0cbe84ba39df3cd21fb9",
    },
    Vector {
        name: "terms",
        signed: r#"{"actor":"operator","at_ms":5,"author":"122034750f98bd59fcfc946da45aaabe933be154a4b5094e1c4abf42866505f3c97e","body":{"budget":{"cost_micros":null,"tokens":9},"topic":"later"},"deps":[],"key":"iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w","kind":"terms","membership":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","prev":"eee18ffd2a49f2aa875d10625e6423e4603785f5d24fbdc37cf2623992cbce00","room":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","seq":3,"sig":"fwUfbYFE8OhWurLZycoAIQcFxIk4fFN76y84x0Do5z3NuJQy6v3rqKXvLWOOseKKORbmOWFdz53xhyogtTiMDw","v":1}"#,
        preimage_digest: "92d3b3c08bfe441e116fabc92c2a2291511c5f60ec2b0ec5ad4f6efbb34e99b6",
        hash: "f81349e2500ca6f9ca3403ec7d178d6588df002adbbc247493172514076e4a92",
    },
    Vector {
        name: "remove",
        signed: r#"{"actor":"operator","at_ms":6,"author":"122034750f98bd59fcfc946da45aaabe933be154a4b5094e1c4abf42866505f3c97e","body":{"target":"12206a3803d5f059902a1c6dafbc9ba4729212f7caac08634cc3ae76b27529f03827"},"deps":[],"key":"iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w","kind":"remove","membership":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","prev":"f81349e2500ca6f9ca3403ec7d178d6588df002adbbc247493172514076e4a92","room":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","seq":4,"sig":"ibCAQWahyGJ0CzcOSLyiSPXLlIosz2Qq4UykbhZqH2ypOk84HnfykmVBT2eo5r4HL1kGvOVGl4V3y8dCvwbABg","v":1}"#,
        preimage_digest: "67d0e48a52e49f4026c41b72c9b7c5fd315e001c844758af907e05c6adda5f8a",
        hash: "61be2117d7df431bb8e6f5fcfc7169545392b6fddf25e8677b569ec6686d0d8e",
    },
    Vector {
        name: "refused",
        signed: r#"{"actor":"operator","at_ms":7,"author":"122034750f98bd59fcfc946da45aaabe933be154a4b5094e1c4abf42866505f3c97e","body":{"reason":"removed","target":"292be1cf762c0cff19f065e53b07008d499faf08e56ec4718fe4eecbe1d8b923"},"deps":[],"key":"iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w","kind":"refused","membership":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","prev":"61be2117d7df431bb8e6f5fcfc7169545392b6fddf25e8677b569ec6686d0d8e","room":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","seq":5,"sig":"CmfX9vZWc_SOQVCNigFmTn1arnd0A1qNLEbbYuRRq35X3TSFVIUZVX93NQVMyEYLfeNBix2jHJQPzeRKux-cDQ","v":1}"#,
        preimage_digest: "6fdc460c04d13dcbc8354887375d7256ba6660cdcaa4c32c5b4676ce5b8d1df1",
        hash: "68e2113ccd8ce4ab40b7e52649ffea57947cc7d8a2d5c186c84a484495e04b53",
    },
    Vector {
        name: "acceptance",
        signed: r#"{"descriptor":{"agent_name":"Mina-agent","domain":"docs","home_relay":null,"operator_label":"Mina","own_limit":{"cost_micros":null,"tokens":5000},"supported_versions":[1]},"invite":"cc77022533cbf12f20321f90093fead83a0a6607afebff7bf9520742b252a265","joiner":"12206a3803d5f059902a1c6dafbc9ba4729212f7caac08634cc3ae76b27529f03827","key":"gTl3Dqh9F19Wo1Rmw0x-zMuNipG07jeiXfYPW4_Js5Q","sig":"L2h8E9zDGZR9PBpqPu5GBMOG6TWjzUUCXin7rh1exLyfCpGDZGGMO37YEfifbeVe10n06JQJbol10-zs9UXYDA","terms_digest":"b46ef0fe2ad5abf6a70377b5e7da62a788f2151cf295932510517f62830f431d"}"#,
        preimage_digest: "c020443c3cb0d32082c0302d9f679abfdd87953631bf4f05dd8d609338b9b59b",
        hash: "6c93a9fa9a41e27b264e96b06be8a791b429f6fb5d1326ee5105dfba9c449f5e",
    },
    Vector {
        name: "heads",
        signed: r#"{"at_ms":7,"attester":"12206a3803d5f059902a1c6dafbc9ba4729212f7caac08634cc3ae76b27529f03827","heads":[{"author":"122034750f98bd59fcfc946da45aaabe933be154a4b5094e1c4abf42866505f3c97e","entry":"68e2113ccd8ce4ab40b7e52649ffea57947cc7d8a2d5c186c84a484495e04b53","membership":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","seq":5}],"key":"gTl3Dqh9F19Wo1Rmw0x-zMuNipG07jeiXfYPW4_Js5Q","room":"f019fa11b684d91af886a1e7a7557d4e5da710c5719279a22dc7c8872ba18205","sig":"ie75-4VN3N2aMj5B8IFiCO40_IA0WtUDxdVFMksFjaEHPNo-jfw1cVDjcff0f5avuKJIoxVwfVMqKhyYhh4ADw"}"#,
        preimage_digest: "6b3fa9398cfc4ec3253d111b2fe40a744e9ec895ac78439dd7eb215b3247b4f6",
        hash: "b9453a71d48755ada7dace706b9d0cc372906e59c140817328f7264d1d0b39a8",
    },
];

/// The signed text with its own `sig` replaced by `null`: what the signature covers. The
/// outer signature is the last one in the text (keys are sorted, and a join carries a nested
/// acceptance with a signature of its own before it).
fn unsigned_of(signed: &str) -> String {
    let marker = "\"sig\":\"";
    let at = signed.rfind(marker).expect("a signature");
    let from = at + marker.len();
    let to = from + signed[from..].find('"').expect("the signature ends");
    format!("{}\"sig\":null{}", &signed[..at], &signed[to + 1..])
}

#[test]
fn the_signed_bytes_are_pinned() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join, accepted) = {
        let invite = scene
            .kira
            .push(&[], Kind::Invite, invite_body(&mina, &scene.terms));
        let accepted = acceptance(&mina, &invite, scene.terms.digest(), "Mina");
        let join = scene.kira.push(&[], Kind::Join, join_body(&accepted));
        (invite, join, accepted)
    };
    let mut chain = Chain::member(signer(2), &join);
    let chat = chain.say(&[], "hello");
    let leave = chain.push(&[], Kind::Leave, json!({}));
    let terms = scene.change_terms("later", tokens(9));
    let removal = scene
        .kira
        .push(&[], Kind::Remove, remove_body(&mina.identity().peer_id));
    let refused = scene.kira.push(
        &[],
        Kind::Refused,
        refused_body(&chat, RefusalReason::Removed),
    );
    let head = HeadRef {
        author: scene.kira.peer(),
        membership: *scene.room().as_hash(),
        seq: refused.entry().seq,
        entry: refused.hash(),
    };
    let heads = sign_heads(&mina, scene.room(), vec![head], 7).expect("statement signs");

    let entries = [
        &scene.genesis,
        &invite,
        &join,
        &chat,
        &leave,
        &terms,
        &removal,
        &refused,
    ];
    let acceptance_text =
        serde_json::to_string(&serde_json::to_value(&accepted).expect("value")).expect("encodes");
    let mut rebuilt: Vec<String> = entries
        .iter()
        .map(|entry| String::from_utf8(entry.bytes().to_vec()).expect("UTF-8"))
        .collect();
    rebuilt.push(acceptance_text);
    rebuilt.push(String::from_utf8(heads.as_bytes().to_vec()).expect("UTF-8"));
    assert_eq!(rebuilt.len(), VECTORS.len());

    for (vector, made) in VECTORS.iter().zip(&rebuilt) {
        assert_eq!(vector.signed, made, "{}: the bytes changed", vector.name);
        assert_eq!(
            Hash32::of(vector.signed.as_bytes()).to_hex(),
            vector.hash,
            "{}: the hash changed",
            vector.name
        );
        let domain = match vector.name {
            "acceptance" => super::object::ACCEPT_DOMAIN,
            "heads" => super::evidence::HEADS_DOMAIN,
            _ => super::object::ENTRY_DOMAIN,
        };
        let covered = unsigned_of(vector.signed);
        let mut framed = domain.to_vec();
        framed.push(0x01);
        framed.extend_from_slice(&(covered.len() as u64).to_be_bytes());
        framed.extend_from_slice(covered.as_bytes());
        assert_eq!(
            Hash32::of(&framed).to_hex(),
            vector.preimage_digest,
            "{}: what the signature covers changed",
            vector.name
        );
    }

    // The literals themselves verify, so the pinned set is a valid record.
    for vector in &VECTORS[..8] {
        let entry = verify_entry(vector.signed.as_bytes()).expect("a pinned entry verifies");
        assert_eq!(entry.hash().to_hex(), vector.hash);
    }
    let pinned: SignedAcceptance =
        serde_json::from_str(VECTORS[8].signed).expect("the acceptance parses");
    pinned.verify(1).expect("the pinned acceptance verifies");
    verify_heads(VECTORS[9].signed.as_bytes()).expect("the pinned statement verifies");
    assert_eq!(VECTORS[0].hash, scene.room().to_hex());
}

// ── hostile traces from the record review ────────────────────────────────────────────────────

/// A member's entry built by hand, for traces the honest builders cannot make.
fn entry_by(
    who: &AgentSigner,
    scene: &Scene,
    membership: Hash32,
    seq: u64,
    prev: Option<EntryHash>,
    deps: Vec<EntryHash>,
    kind: Kind,
    body: Value,
) -> VerifiedEntry {
    let mut deps = deps;
    deps.sort();
    let signed = sign_entry(
        who,
        UnsignedEntry {
            v: 1,
            room: Some(scene.room()),
            author: who.identity().peer_id.clone(),
            membership: Some(membership),
            seq,
            prev,
            deps,
            actor: Actor::Operator,
            at_ms: 9,
            kind,
            body,
        },
    )
    .expect("entry signs");
    verify_entry(signed.as_bytes()).expect("entry verifies")
}

#[test]
fn a_feed_must_start_at_a_join_of_the_creator_that_names_its_author() {
    let mut scene = Scene::new();
    let (mina, joon) = (signer(2), signer(3));
    let (ia, ja) = scene.admit(&mina, "Mina");
    let (ib, jb) = scene.admit(&joon, "Joon");
    let note = scene.kira.say(&[], "a held entry that is no join");
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_room(dir.path(), &scene);
    for entry in [&ia, &ja, &ib, &jb, &note] {
        store.ingest(entry.clone()).expect("ingests");
    }
    let feeds = store.feed_keys().count();

    // Membership names an entry that is held but is no join.
    let junk = entry_by(
        &mina,
        &scene,
        *note.hash().as_hash(),
        0,
        None,
        vec![note.hash()],
        Kind::Chat,
        text("junk feed"),
    );
    assert!(matches!(store.ingest(junk), Err(StoreError::BadChain(_))));
    // Membership names a real join, but another member's.
    let theft = entry_by(
        &mina,
        &scene,
        *jb.hash().as_hash(),
        0,
        None,
        vec![jb.hash()],
        Kind::Chat,
        text("under Joon's join"),
    );
    assert!(matches!(store.ingest(theft), Err(StoreError::BadChain(_))));
    assert_eq!(store.feed_keys().count(), feeds);

    // Membership names a join that is not held yet: it waits like any missing cause and
    // opens no feed.
    let unknown = EntryHash::from_hash(Hash32::of(b"a join that never came"));
    let waiting = entry_by(
        &mina,
        &scene,
        *unknown.as_hash(),
        0,
        None,
        vec![unknown],
        Kind::Chat,
        text("waits"),
    );
    assert_eq!(
        store.ingest(waiting).expect("waits").arrival,
        Arrival::Pending
    );
    assert_eq!(store.feed_keys().count(), feeds);
    assert!(store.projection().posts().len() == 1);
}

#[test]
fn a_member_cannot_use_up_the_room_of_a_removal() {
    let mut scene = Scene::new();
    let (ia, ja) = scene.admit(&signer(2), "Mina");
    let (ib, jb) = scene.admit(&signer(3), "Joon");
    let mut mina = Chain::member(signer(2), &ja);
    let mut joon = Chain::member(signer(3), &jb);
    let p0 = mina.say(&[], "p0");
    let q0 = joon.say(&[], "q0");
    let terms_by_member = mina.build(&[], Kind::Terms, terms_body("mine", tokens(1)));
    let first_leave = mina.build(&[], Kind::Leave, json!({}));
    let mut after = Chain::member(signer(2), &ja);
    after.adopt(&first_leave);
    let second_leave = after.build(&[], Kind::Leave, json!({}));
    let removal = scene
        .kira
        .push(&[], Kind::Remove, remove_body(&joon.peer()));
    let limits = Limits {
        room_entries: 10,
        room_reserve_entries: 3,
        ..Limits::DEFAULT
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_small(dir.path(), &scene, limits);
    for entry in [&ia, &ja, &ib, &jb, &p0, &q0] {
        store.ingest(entry.clone()).expect("fits");
    }
    // The room holds seven entries: full for posts, and an authority kind from a member does
    // not change that.
    assert!(matches!(
        store.ingest(terms_by_member),
        Err(StoreError::Quota("room"))
    ));
    // A member's first leave may use the reserve; a second one may not.
    store.ingest(first_leave).expect("the first leave fits");
    assert!(matches!(
        store.ingest(second_leave),
        Err(StoreError::Quota("room"))
    ));
    // The removal still fits.
    store.ingest(removal).expect("the creator's entry fits");
    assert!(store.projection().current_member(&joon.peer()).is_none());
}

#[test]
fn only_creator_entries_leaves_of_backed_feeds_and_their_causes_use_the_pending_reserve() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let mut mina = Chain::member(signer(2), &join);
    let posts: Vec<VerifiedEntry> = (0..4).map(|n| mina.say(&[], &format!("p{n}"))).collect();
    let removal = scene
        .kira
        .push(&[&posts[3]], Kind::Remove, remove_body(&mina.peer()));
    let limits = Limits {
        pending_objects: 4,
        pending_reserve_objects: 2,
        ..Limits::DEFAULT
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_small(dir.path(), &scene, limits);
    store.ingest(invite).expect("ingests");
    store.ingest(join).expect("ingests");
    for waiting in [&posts[2], &posts[3]] {
        assert_eq!(
            store.ingest(waiting.clone()).expect("waits").arrival,
            Arrival::Pending
        );
    }
    // A `leave` of a feed whose join is not held claims nothing; the ordinary places are gone.
    let stranger_join = EntryHash::from_hash(Hash32::of(b"no join"));
    let leave = entry_by(
        &signer(9),
        &scene,
        *stranger_join.as_hash(),
        3,
        Some(EntryHash::from_hash(Hash32::of(b"no prev"))),
        Vec::new(),
        Kind::Leave,
        json!({}),
    );
    assert!(matches!(
        store.ingest(leave),
        Err(StoreError::Quota("pending area"))
    ));
    // The creator's removal does.
    assert_eq!(
        store.ingest(removal).expect("kept").arrival,
        Arrival::Pending
    );
}

#[test]
fn a_strangers_join_in_a_member_feed_gives_no_right_to_attest() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let stranger = signer(9);
    let bait = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&stranger, &scene.terms));
    let mut mina = Chain::member(signer(2), &join);
    let accepted = acceptance(&stranger, &bait, scene.terms.digest(), "Stranger");
    let fake_join = mina.push(&[&bait], Kind::Join, join_body(&accepted));
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_room(dir.path(), &scene);
    for entry in [&invite, &join, &bait, &fake_join] {
        store.ingest(entry.clone()).expect("ingests");
    }
    let statement = verify_heads(
        sign_heads(&stranger, scene.room(), Vec::new(), 5)
            .expect("signs")
            .as_bytes(),
    )
    .expect("verifies");
    assert!(matches!(
        store.record_heads(statement),
        Err(StoreError::NotMember)
    ));
}

#[test]
fn a_late_joiner_in_a_room_with_a_departed_member_can_still_post_and_leave() {
    let mut scene = Scene::new();
    let mut all: Vec<VerifiedEntry> = Vec::new();
    let mut chains: Vec<Chain> = Vec::new();
    for seed in 0..15u8 {
        let who = signer(20 + seed);
        let (invite, join) = scene.admit(&who, "Member");
        chains.push(Chain::member(signer(20 + seed), &join));
        all.push(invite);
        all.push(join);
    }
    // The first member leaves; Kira sees it; a newcomer takes the place.
    let leave = chains[0].push(&[], Kind::Leave, json!({}));
    let note = scene.kira.say(&[&leave], "noted");
    let newcomer = signer(100);
    let (invite, join) = scene.admit(&newcomer, "Newcomer");
    all.extend([leave, note, invite, join.clone()]);
    // After the join, everyone else writes once, and so does the departed member's host.
    let mut late: Vec<VerifiedEntry> = Vec::new();
    for chain in chains.iter_mut().skip(1) {
        late.push(chain.say(&[], "after the join"));
    }
    late.push(chains[0].say(&[], "after leaving"));
    late.push(scene.kira.say(&[], "creator after the join"));
    all.extend(late);

    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_room(dir.path(), &scene);
    for entry in &all {
        store.ingest(entry.clone()).expect("ingests");
    }
    let first = store
        .append_local(&newcomer, draft(Kind::Chat, text("hello")))
        .expect("the newcomer posts in a crowded room");
    let deps = &first.entry().deps;
    // The head of the departed member's feed is what gives way, not a current member's.
    let departed_head = all
        .iter()
        .rev()
        .find(|entry| entry.feed_key() == chains[0].key().clone())
        .expect("the departed member wrote")
        .hash();
    assert!(!deps.contains(&departed_head));
    for chain in chains.iter().skip(1) {
        let head = all
            .iter()
            .rev()
            .find(|entry| entry.feed_key() == chain.key().clone())
            .expect("a member wrote")
            .hash();
        assert!(deps.contains(&head), "a current member's head is kept");
    }
    assert_eq!(deps.len(), super::profile::MAX_DEPS);
    assert!(deps.contains(&join.hash()), "the join is always named");
    assert!(
        deps.windows(2).all(|pair| pair[0] < pair[1]),
        "ascending and distinct"
    );
    let creator_head = store
        .feed(scene.kira.key())
        .last()
        .expect("the creator wrote")
        .hash();
    assert!(
        deps.contains(&creator_head),
        "the creator's head comes first"
    );
    store
        .append_local(&newcomer, draft(Kind::Leave, json!({})))
        .expect("the newcomer can leave");
    assert!(
        store
            .projection()
            .current_member(&newcomer.identity().peer_id)
            .is_none()
    );
}

#[test]
fn a_departed_member_does_not_come_back_by_equivocating() {
    let mut scene = Scene::new();
    let mut members: Vec<(VerifiedEntry, VerifiedEntry)> = Vec::new();
    for seed in 0..(MAX_MEMBERS as u8 - 1) {
        members.push(scene.admit(&signer(20 + seed), "Member"));
    }
    let mut leaver = Chain::member(signer(20), &members[0].1);
    let first = leaver.build(&[], Kind::Chat, text("first"));
    let other = leaver.build(&[], Kind::Chat, text("other"));
    leaver.adopt(&first);
    let leave = leaver.push(&[], Kind::Leave, json!({}));
    let note = scene.kira.say(&[&leave], "noted");
    let newcomer = signer(100);
    let (invite, join) = scene.admit(&newcomer, "Newcomer");
    let post = Chain::member(signer(100), &join).say(&[], "hello");

    let mut base = set_of(&scene.genesis, &[]);
    for (invite, join) in &members {
        base.insert(invite.clone()).expect("same room");
        base.insert(join.clone()).expect("same room");
    }
    // Every arrival order of the fork, the leave and the places it frees gives one room.
    let mut seen: Option<super::fold::Projection> = None;
    for order in permutations(&[&first, &other, &leave, &note, &invite, &join]) {
        let mut set = base.clone();
        for entry in order {
            set.insert(entry.clone()).expect("same room");
        }
        set.insert(post.clone()).expect("same room");
        let projection = super::fold::fold(&set, Profile::for_genesis(1).expect("v1"));
        match &seen {
            None => seen = Some(projection),
            Some(known) => assert_eq!(*known, projection),
        }
    }
    let projection = seen.expect("an order ran");
    let left = &projection.members()[1];
    assert_eq!(
        left.state,
        super::fold::MemberState::Left {
            entry: leave.hash()
        }
    );
    assert_eq!(left.equivocated, Some(0));
    assert!(projection.current_member(&leaver.peer()).is_none());
    assert_eq!(projection.status(&join.hash()), Some(EntryStatus::Valid));
    assert_eq!(projection.status(&post.hash()), Some(EntryStatus::Valid));
}

#[test]
fn a_join_spends_the_joiners_other_open_invites() {
    let mut scene = Scene::new();
    let mina = signer(2);
    let spare = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&mina, &scene.terms));
    let spare_acceptance = acceptance(&mina, &spare, scene.terms.digest(), "Mina");
    let (invite, join) = scene.admit(&mina, "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let leave = chain.push(&[], Kind::Leave, json!({}));
    let note = scene.kira.say(&[&leave], "noted");
    // A creator that appends the join of the unused acceptance anyway gets nothing.
    let again = scene
        .kira
        .push(&[], Kind::Join, join_body(&spare_acceptance));
    let set = set_of(
        &scene.genesis,
        &[&spare, &invite, &join, &leave, &note, &again],
    );
    let projection = super::fold::fold(&set, Profile::for_genesis(1).expect("v1"));
    assert!(matches!(
        projection.invites()[0].state,
        super::fold::InviteState::Void(super::fold::Void {
            reason: VoidReason::AlreadyMember,
            ..
        })
    ));
    assert!(matches!(
        projection.status(&again.hash()),
        Some(EntryStatus::Void(_))
    ));
    assert!(
        projection
            .current_member(&mina.identity().peer_id)
            .is_none()
    );
}

#[test]
fn a_below_fork_outcome_is_the_same_on_either_branch() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let (invite_j, join_j) = scene.admit(&signer(3), "Joon");
    let mut mina = Chain::member(signer(2), &join);
    let before = mina.say(&[], "before");
    let left = mina.build(&[], Kind::Chat, text("left"));
    let right = mina.build(&[], Kind::Chat, text("right"));
    mina.adopt(&left);
    let beyond = mina.say(&[], "beyond");
    let all = [
        &invite, &join, &invite_j, &join_j, &before, &left, &right, &beyond,
    ];
    for tip in [&beyond, &right] {
        let mut set = set_of(&scene.genesis, &all);
        let head = HeadRef {
            author: mina.peer(),
            membership: mina.key().membership,
            seq: tip.entry().seq,
            entry: tip.hash(),
        };
        let statement = verify_heads(
            sign_heads(&signer(3), scene.room(), vec![head], 5)
                .expect("signs")
                .as_bytes(),
        )
        .expect("verifies");
        set.insert_heads(statement).expect("same room");
        let projection = super::fold::fold(&set, Profile::for_genesis(1).expect("v1"));
        let joon = signer(3).identity().peer_id.clone();
        let outcome = |entry: &VerifiedEntry| {
            super::evidence::record_outcome(&projection, entry.hash(), joon.clone())
        };
        let stored = super::evidence::RecordOutcome::Stored;
        let pending = super::evidence::RecordOutcome::Pending;
        assert_eq!(outcome(&before), stored);
        assert_eq!(outcome(tip), stored);
        let other = if std::ptr::eq(tip, &beyond) {
            &right
        } else {
            &left
        };
        assert_eq!(outcome(other), pending);
    }
}

#[test]
fn a_replaced_head_file_of_the_same_size_is_noticed() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_room(dir.path(), &scene);
    for entry in [&invite, &join] {
        store.ingest(entry.clone()).expect("ingests");
    }
    // It names a head this copy holds, so the fold reads it and the file is written.
    let head = HeadRef {
        author: scene.kira.peer(),
        membership: *scene.room().as_hash(),
        seq: join.entry().seq,
        entry: join.hash(),
    };
    let statement = verify_heads(
        sign_heads(&signer(2), scene.room(), vec![head], 5)
            .expect("signs")
            .as_bytes(),
    )
    .expect("verifies");
    assert!(store.record_heads(statement).expect("kept"));
    assert!(store.is_current().expect("lists"));
    let path = dir
        .path()
        .join("shared-rooms")
        .join(scene.room().to_hex())
        .join("heads.jsonl");
    let file = OpenOptions::new().write(true).open(&path).expect("opens");
    file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000))
        .expect("sets the time");
    drop(file);
    assert!(!store.is_current().expect("lists"));
    assert!(matches!(
        store.ingest(scene.kira.say(&[], "late")),
        Err(StoreError::Stale)
    ));
}

// ── labels and chat text ─────────────────────────────────────────────────────────────────────

#[test]
fn one_label_rule_covers_every_signed_one_line_text() {
    use super::object::check_label;
    assert!(check_label("Docs room", 40).is_ok());
    assert!(check_label("日本語の部屋", 40).is_ok());
    for bad in [
        "",
        "   ",
        "\u{00A0}",
        "tab\there",
        "two\nlines",
        "bell\u{7}",
        "line\u{2028}separator",
        "paragraph\u{2029}separator",
        "zero\u{200B}width",
        "joiner\u{200D}",
        "word\u{2060}joiner",
        "bom\u{FEFF}",
        "right\u{202E}to left",
        "isolate\u{2066}x\u{2069}",
        "mark\u{200F}",
        "letter\u{061C}mark",
    ] {
        assert!(check_label(bad, 40).is_err(), "{bad:?}");
    }
    assert!(check_label(&"x".repeat(41), 40).is_err());

    // Every signed label goes through it: room name, topic, and the descriptor's three.
    let scene = Scene::new();
    let spoilers: [fn(&mut GenesisBody); 7] = [
        |b: &mut GenesisBody| b.name = "Docs\u{202E}room".to_owned(),
        |b: &mut GenesisBody| b.topic = "   ".to_owned(),
        |b: &mut GenesisBody| b.topic = "a\u{200B}b".to_owned(),
        |b: &mut GenesisBody| b.creator.agent_name = "kira\u{2066}".to_owned(),
        |b: &mut GenesisBody| b.creator.domain = "do\u{200D}cs".to_owned(),
        |b: &mut GenesisBody| b.creator.operator_label = " ".to_owned(),
        |b: &mut GenesisBody| b.creator.operator_label = "o".repeat(41),
    ];
    for spoil in spoilers {
        let mut body = genesis_body();
        spoil(&mut body);
        let mut unsigned = genesis_unsigned(&signer(1), 10);
        unsigned.body = body.to_value().expect("encodes");
        assert!(sign_entry(&signer(1), unsigned).is_err());
    }
    // An empty topic is allowed; so is a changed topic that is plain text.
    let mut body = genesis_body();
    body.topic = String::new();
    let mut unsigned = genesis_unsigned(&signer(1), 10);
    unsigned.body = body.to_value().expect("encodes");
    sign_entry(&signer(1), unsigned).expect("an empty topic signs");
    assert!(signs(&scene, Kind::Terms, terms_body("a\u{202E}b", tokens(1))).is_err());
    assert!(signs(&scene, Kind::Terms, terms_body("  ", tokens(1))).is_err());
}

#[test]
fn chat_text_keeps_newline_and_tab_and_refuses_the_other_controls_and_bidi() {
    let scene = Scene::new();
    for good in [
        "one line",
        "two\nlines",
        "a\ttab",
        "zero\u{200B}width is plain text",
    ] {
        signs(&scene, Kind::Chat, text(good)).expect(good);
    }
    for bad in [
        "bell\u{7}",
        "carriage\rreturn",
        "esc\u{1b}[31m",
        "nul\u{0}",
        "right\u{202E}to left",
        "isolate\u{2067}x",
        "mark\u{200F}",
        "",
    ] {
        assert!(signs(&scene, Kind::Chat, text(bad)).is_err(), "{bad:?}");
    }
}

// ── second review ────────────────────────────────────────────────────────────────────────────

#[test]
fn a_leave_on_a_fork_branch_holds_its_place_until_the_creator_removes_the_member() {
    let mut scene = Scene::new();
    let mut members: Vec<(VerifiedEntry, VerifiedEntry)> = Vec::new();
    for seed in 0..(MAX_MEMBERS as u8 - 1) {
        members.push(scene.admit(&signer(20 + seed), "Member"));
    }
    let leaver = signer(20);
    let mut chain = Chain::member(signer(20), &members[0].1);
    let one = chain.say(&[], "one");
    let two = chain.say(&[], "two");
    // A second entry at the next position, a `leave`, that no creator entry ever cites.
    let main = chain.build(&[], Kind::Chat, text("three"));
    let branch_leave = chain.build(&[], Kind::Leave, json!({}));
    chain.adopt(&main);

    let newcomer = signer(100);
    let (invite, join) = scene.admit(&newcomer, "Newcomer");
    let removal = scene
        .kira
        .push(&[], Kind::Remove, remove_body(&leaver.identity().peer_id));
    let second = signer(101);
    let (invite_two, join_two) = scene.admit(&second, "Second");

    let mut base = set_of(&scene.genesis, &[]);
    for (invite, join) in &members {
        base.insert(invite.clone()).expect("same room");
        base.insert(join.clone()).expect("same room");
    }
    for entry in [&one, &two, &main, &branch_leave] {
        base.insert(entry.clone()).expect("same room");
    }
    let v1 = Profile::for_genesis(1).expect("v1");

    // Before the removal: the member is shown as left and has lost admission, the place is
    // held, and the room is full.
    let mut held = base.clone();
    for entry in [&invite, &join] {
        held.insert(entry.clone()).expect("same room");
    }
    let projection = super::fold::fold(&held, v1);
    let member = &projection.members()[1];
    assert!(matches!(
        member.state,
        super::fold::MemberState::Left { .. }
    ));
    assert!(member.holds_place);
    assert!(
        projection
            .current_member(&leaver.identity().peer_id)
            .is_none()
    );
    assert!(projection.holds_place(&leaver.identity().peer_id));
    assert_eq!(projection.places_held(), MAX_MEMBERS);
    assert_eq!(
        projection.status(&join.hash()),
        Some(EntryStatus::Void(super::fold::Void {
            reason: VoidReason::RoomFull,
            by: None
        }))
    );

    // The creator can remove it: the fold accepts the removal, and the place is free again.
    let mut freed = base.clone();
    for entry in [&invite, &join, &removal, &invite_two, &join_two] {
        freed.insert(entry.clone()).expect("same room");
    }
    let projection = super::fold::fold(&freed, v1);
    assert_eq!(projection.status(&removal.hash()), Some(EntryStatus::Valid));
    assert!(!projection.holds_place(&leaver.identity().peer_id));
    assert_eq!(
        projection.status(&join_two.hash()),
        Some(EntryStatus::Valid)
    );
    assert_eq!(projection.places_held(), MAX_MEMBERS);
}

#[test]
fn an_ordinary_leave_frees_the_place_at_once_and_a_branch_leave_only_when_seen() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let leave = chain.push(&[], Kind::Leave, json!({}));
    let v1 = Profile::for_genesis(1).expect("v1");

    // A leave on the feed's chain: the next creator entry cites it, so the place is free for
    // the offer and no removal is needed, before anyone has written that entry.
    let uncited = set_of(&scene.genesis, &[&invite, &join, &leave]);
    let projection = super::fold::fold(&uncited, v1);
    assert!(!projection.holds_place(&chain.peer()));
    assert_eq!(projection.places_held(), 1);

    let note = scene.kira.say(&[&leave], "noted");
    let cited = set_of(&scene.genesis, &[&invite, &join, &leave, &note]);
    let projection = super::fold::fold(&cited, v1);
    assert!(!projection.holds_place(&chain.peer()));
    assert_eq!(projection.places_held(), 1);
    assert!(projection.members()[1].state != super::fold::MemberState::Current);
}

#[test]
fn a_back_dated_leave_on_a_branch_neither_takes_a_place_back_nor_voids_the_join() {
    let mut scene = Scene::new();
    let mut members: Vec<(VerifiedEntry, VerifiedEntry)> = Vec::new();
    for seed in 0..(MAX_MEMBERS as u8 - 1) {
        members.push(scene.admit(&signer(20 + seed), "Member"));
    }
    let mut chain = Chain::member(signer(20), &members[0].1);
    let m0 = chain.say(&[], "m0");
    let m1 = chain.say(&[], "m1");
    let m2 = chain.say(&[], "m2");
    // The back-dated leave stands at the same position as the member's next post.
    let back_dated = chain.build(&[], Kind::Leave, json!({}));
    let m3 = chain.build(&[], Kind::Chat, text("m3"));
    chain.adopt(&m3);
    let leave = chain.push(&[], Kind::Leave, json!({}));
    let note = scene.kira.say(&[&leave], "noted");
    let newcomer = signer(100);
    let (invite, join) = scene.admit(&newcomer, "Newcomer");
    let post = Chain::member(signer(100), &join).say(&[], "hello");

    let mut base = set_of(&scene.genesis, &[]);
    for (invite, join) in &members {
        base.insert(invite.clone()).expect("same room");
        base.insert(join.clone()).expect("same room");
    }
    for entry in [&m0, &m1, &m2] {
        base.insert(entry.clone()).expect("same room");
    }
    let v1 = Profile::for_genesis(1).expect("v1");
    // Host A never saw the back-dated leave; host B holds it. Every arrival order on each.
    let host_a = [&m3, &leave, &note, &invite, &join, &post];
    let host_b = [&m3, &leave, &note, &invite, &join, &post, &back_dated];
    let mut projections = Vec::new();
    for entries in [&host_a[..], &host_b[..]] {
        let mut known: Option<super::fold::Projection> = None;
        for order in permutations(entries) {
            let mut set = base.clone();
            for entry in order {
                set.insert(entry.clone()).expect("same room");
            }
            let projection = super::fold::fold(&set, v1);
            match &known {
                None => known = Some(projection),
                Some(first) => assert_eq!(*first, projection),
            }
        }
        projections.push(known.expect("an order ran"));
    }
    for projection in &projections {
        assert_eq!(projection.status(&join.hash()), Some(EntryStatus::Valid));
        assert_eq!(projection.status(&post.hash()), Some(EntryStatus::Valid));
        assert!(
            projection
                .current_member(&newcomer.identity().peer_id)
                .is_some()
        );
        assert!(!projection.holds_place(&signer(20).identity().peer_id));
        assert_eq!(projection.places_held(), MAX_MEMBERS);
    }
}

#[test]
fn a_repeated_entry_keeps_the_cached_fold_and_a_new_one_drops_it() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let mut chain = Chain::member(signer(2), &join);
    let waiting = chain.say(&[], "one");
    let next = chain.say(&[], "two");
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_room(dir.path(), &scene);
    for entry in [&invite, &join, &waiting] {
        store.ingest(entry.clone()).expect("ingests");
    }
    let _ = store.projected();
    assert!(store.is_folded());
    for repeat in [&invite, &waiting, &scene.genesis] {
        assert_eq!(
            store.ingest(repeat.clone()).expect("repeat").arrival,
            Arrival::Repeat
        );
        assert!(store.is_folded(), "a repeat must not drop the fold");
    }
    // An entry that only waits changes nothing the fold sees either.
    let gap = chain.say(&[], "three");
    store.ingest(gap).expect("waits");
    assert!(store.is_folded());
    store.ingest(next).expect("stores");
    assert!(!store.is_folded(), "a stored entry drops the fold");
}

#[test]
fn the_label_rule_covers_the_repositorys_display_rule_and_the_blank_letters() {
    use super::object::check_label;
    for bad in [
        "soft\u{AD}hyphen",
        "\u{206A}",
        "x\u{206F}",
        "x\u{2065}",
        "a\u{FFF9}b",
        "a\u{FFFB}b",
        "\u{3164}",
        "name\u{115F}",
        "\u{1160}x",
        "x\u{FFA0}",
        "x\u{180E}",
    ] {
        assert!(check_label(bad, 40).is_err(), "{bad:?}");
    }
    // Whatever the display rule strips, the label rule refuses: they cannot drift apart.
    for code in 0..=0x10_FFFFu32 {
        let Some(c) = char::from_u32(code) else {
            continue;
        };
        if crate::adapters::cli::session::work_record::is_display_control(c) {
            assert!(
                check_label(&format!("a{c}b"), 40).is_err(),
                "U+{code:04X} is stripped on screen and must not be signed"
            );
        }
    }
}

#[test]
fn one_author_cannot_hold_more_than_its_share_of_the_pending_area() {
    let mut scene = Scene::new();
    let (ia, ja) = scene.admit(&signer(2), "Mina");
    let (ib, jb) = scene.admit(&signer(3), "Joon");
    let mut mina = Chain::member(signer(2), &ja);
    let mut joon = Chain::member(signer(3), &jb);
    let mina_posts: Vec<VerifiedEntry> = (0..6).map(|n| mina.say(&[], &format!("m{n}"))).collect();
    let joon_posts: Vec<VerifiedEntry> = (0..4).map(|n| joon.say(&[], &format!("j{n}"))).collect();
    let removal = scene
        .kira
        .push(&[&mina_posts[5]], Kind::Remove, remove_body(&mina.peer()));
    let limits = Limits {
        pending_per_author: 2,
        ..Limits::DEFAULT
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_small(dir.path(), &scene, limits);
    for entry in [&ia, &ja, &ib, &jb] {
        store.ingest(entry.clone()).expect("ingests");
    }
    // Mina's entries wait for a predecessor that never comes: two places, then no more.
    for waiting in [&mina_posts[3], &mina_posts[4]] {
        assert_eq!(
            store.ingest(waiting.clone()).expect("waits").arrival,
            Arrival::Pending
        );
    }
    assert!(matches!(
        store.ingest(mina_posts[2].clone()),
        Err(StoreError::Quota("pending author"))
    ));
    // Another member still has its own share.
    for waiting in [&joon_posts[2], &joon_posts[3]] {
        assert_eq!(
            store.ingest(waiting.clone()).expect("waits").arrival,
            Arrival::Pending
        );
    }
    // The creator's removal waits, and the post it waits on is let in beyond Mina's share.
    assert_eq!(
        store.ingest(removal).expect("kept").arrival,
        Arrival::Pending
    );
    assert_eq!(
        store
            .ingest(mina_posts[5].clone())
            .expect("a cause of the creator's entry is let in")
            .arrival,
        Arrival::Pending
    );
    // The share is storage policy: the projection never saw any of it.
    assert!(store.projection().posts().is_empty());
}

#[test]
fn a_statement_that_changes_nothing_the_fold_reads_keeps_the_fold_and_the_file() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let post = scene.kira.say(&[], "post");
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_room(dir.path(), &scene);
    for entry in [&invite, &join, &post] {
        store.ingest(entry.clone()).expect("ingests");
    }
    let mina = signer(2);
    let path = dir
        .path()
        .join("shared-rooms")
        .join(scene.room().to_hex())
        .join("heads.jsonl");
    let statement = |head: HeadRef, at: u64| {
        verify_heads(
            sign_heads(&mina, scene.room(), vec![head], at)
                .expect("signs")
                .as_bytes(),
        )
        .expect("verifies")
    };

    // It names a position this copy does not hold: sync reads it, the fold does not.
    let ahead = statement(
        HeadRef {
            author: scene.kira.peer(),
            membership: *scene.room().as_hash(),
            seq: post.entry().seq + 40,
            entry: EntryHash::from_hash(Hash32::of(b"further on")),
        },
        1,
    );
    let _ = store.projected();
    assert!(store.record_heads(ahead).expect("kept"));
    assert!(store.is_folded(), "the cached fold stays");
    assert!(!path.exists(), "the file is not written");
    assert!(store.is_current().expect("lists"));

    // One that names a held head changes what the fold reads: written, and the fold drops. It
    // comes from another attester: Mina's own further position would replace her first.
    let held = verify_heads(
        sign_heads(
            &signer(1),
            scene.room(),
            vec![HeadRef {
                author: scene.kira.peer(),
                membership: *scene.room().as_hash(),
                seq: post.entry().seq,
                entry: post.hash(),
            }],
            2,
        )
        .expect("signs")
        .as_bytes(),
    )
    .expect("verifies");
    assert!(store.record_heads(held).expect("kept"));
    assert!(!store.is_folded());
    assert!(path.exists());
}

// ── memberships over a room's life ───────────────────────────────────────────────────────────

#[test]
fn the_sixty_fifth_membership_is_void_in_every_arrival_order() {
    use super::profile::MAX_MEMBERSHIPS;
    let mut scene = Scene::new();
    let mut entries: Vec<VerifiedEntry> = Vec::new();
    // Sixty-two members come and go, each leaving before the next is invited, so the room
    // is never full by the cap of current members: only its life is.
    for seed in 0..(MAX_MEMBERSHIPS as u8 - 2) {
        let who = signer(20 + seed);
        let (invite, join) = scene.admit(&who, "Member");
        let mut chain = Chain::member(signer(20 + seed), &join);
        let leave = chain.push(&[], Kind::Leave, json!({}));
        let note = scene.kira.say(&[&leave], "noted");
        entries.extend([invite, join, leave, note]);
    }
    // The creator and sixty-two members are sixty-three memberships. Two more are invited
    // before either joins: the first takes the last one, the second has none left.
    let (a, b) = (signer(150), signer(151));
    let invite_a = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&a, &scene.terms));
    let invite_b = scene
        .kira
        .push(&[], Kind::Invite, invite_body(&b, &scene.terms));
    let accepted_a = acceptance(&a, &invite_a, scene.terms.digest(), "A");
    let accepted_b = acceptance(&b, &invite_b, scene.terms.digest(), "B");
    let join_a = scene.kira.push(&[], Kind::Join, join_body(&accepted_a));
    let join_b = scene.kira.push(&[], Kind::Join, join_body(&accepted_b));
    let post_a = Chain::member(signer(150), &join_a).say(&[], "a");
    let post_b = Chain::member(signer(151), &join_b).say(&[], "b");

    let mut base = set_of(&scene.genesis, &[]);
    for entry in &entries {
        base.insert(entry.clone()).expect("same room");
    }
    let v1 = Profile::for_genesis(1).expect("v1");
    let tail = [&invite_a, &invite_b, &join_a, &join_b, &post_a, &post_b];
    let mut known: Option<super::fold::Projection> = None;
    for order in permutations(&tail) {
        let mut set = base.clone();
        for entry in order {
            set.insert(entry.clone()).expect("same room");
        }
        let projection = super::fold::fold(&set, v1);
        match &known {
            None => known = Some(projection),
            Some(first) => assert_eq!(*first, projection),
        }
    }
    let projection = known.expect("an order ran");
    assert_eq!(projection.members().len(), MAX_MEMBERSHIPS);
    assert_eq!(projection.status(&join_a.hash()), Some(EntryStatus::Valid));
    assert_eq!(projection.status(&post_a.hash()), Some(EntryStatus::Valid));
    assert_eq!(
        projection.status(&join_b.hash()),
        Some(EntryStatus::Void(super::fold::Void {
            reason: VoidReason::TooManyMemberships,
            by: None
        }))
    );
    assert!(matches!(
        projection.status(&post_b.hash()),
        Some(EntryStatus::Void(super::fold::Void {
            reason: VoidReason::NoMembership,
            ..
        }))
    ));
    // Only two places are held: the limit is about the room's life, not its size.
    assert_eq!(projection.places_held(), 2);
}

#[test]
fn the_refusal_says_why_and_advises_a_new_room() {
    let words = RoomRefusal::RoomLifetimeFull.words();
    assert!(words.contains("64"), "{words}");
    assert!(words.contains("new room"), "{words}");
    assert!(words.contains("left"), "{words}");
    assert_ne!(words, RoomRefusal::RoomFull.words());
}

// ── batches ──────────────────────────────────────────────────────────────────────────────────

/// Kira, Mina and Joon, with `each` posts apiece, in an order every cause comes first in.
fn busy_room(each: usize) -> (Scene, Vec<VerifiedEntry>) {
    let mut scene = Scene::new();
    let (invite_m, join_m) = scene.admit(&signer(2), "Mina");
    let (invite_j, join_j) = scene.admit(&signer(3), "Joon");
    let mut mina = Chain::member(signer(2), &join_m);
    let mut joon = Chain::member(signer(3), &join_j);
    let mut all = vec![invite_m, join_m, invite_j, join_j];
    for n in 0..each {
        all.push(scene.kira.say(&[], &format!("k{n}")));
    }
    for n in 0..each {
        all.push(mina.say(&[], &format!("m{n}")));
    }
    for n in 0..each {
        all.push(joon.say(&[], &format!("j{n}")));
    }
    (scene, all)
}

#[test]
fn a_batch_stores_what_one_by_one_would_with_a_few_syncs() {
    use super::store::syncs_taken;
    let (scene, all) = busy_room(20);
    let one = tempfile::tempdir().expect("tempdir");
    let many = tempfile::tempdir().expect("tempdir");

    let mut single = open_room(one.path(), &scene);
    let before = syncs_taken();
    for entry in &all {
        single.ingest(entry.clone()).expect("ingests");
    }
    let one_by_one = syncs_taken() - before;

    let mut batched = open_room(many.path(), &scene);
    let before = syncs_taken();
    let batch = batched.ingest_batch(&all).expect("the batch stores");
    let together = syncs_taken() - before;

    assert_eq!(batch.stored.len(), all.len());
    assert_eq!(batch.parked, 0);
    // Kira's file once, then Mina's and Joon's (their first entries wait for Kira's join to be
    // durable) and the new files' directory once.
    assert!(together <= 6, "{together} syncs for the batch");
    assert!(
        one_by_one >= all.len(),
        "{one_by_one} syncs one by one for {} entries",
        all.len()
    );
    assert_eq!(batched.projection(), single.projection());
    assert_eq!(
        snapshot(many.path(), &scene.room()),
        snapshot(one.path(), &scene.room())
    );
    // What is on disk is a room that opens, with every cause where the closure check wants it.
    let reopened = RoomStore::open_verified(many.path(), &scene.room()).expect("reopens");
    assert_eq!(reopened.projection(), single.projection());
    assert!(batched.is_current().expect("lists"));
}

#[test]
fn a_batch_in_the_wrong_order_waits_and_promotes_without_leaving_files_behind() {
    let (scene, all) = busy_room(3);
    let reversed: Vec<VerifiedEntry> = all.iter().rev().cloned().collect();
    let forward = tempfile::tempdir().expect("tempdir");
    let backward = tempfile::tempdir().expect("tempdir");
    let mut first = open_room(forward.path(), &scene);
    first.ingest_batch(&all).expect("stores");
    let mut second = open_room(backward.path(), &scene);
    let batch = second.ingest_batch(&reversed).expect("stores");
    assert_eq!(batch.stored.len(), all.len());
    assert!(batch.parked > 0);
    assert_eq!(second.pending_len(), 0);
    assert_eq!(pending_files(backward.path(), &scene.room()), 0);
    assert_eq!(second.projection(), first.projection());
    assert_eq!(
        snapshot(backward.path(), &scene.room()),
        snapshot(forward.path(), &scene.room())
    );
}

#[test]
fn a_refused_entry_ends_a_batch_after_what_came_before_it_is_durable() {
    let (scene, all) = busy_room(2);
    let other = genesis(&signer(1), 99);
    let foreign = Chain::creator(signer(1), &other).build(&[], Kind::Chat, text("elsewhere"));
    let mut batch = all[..6].to_vec();
    batch.push(foreign);
    batch.extend_from_slice(&all[6..]);
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_room(dir.path(), &scene);
    assert!(matches!(
        store.ingest_batch(&batch),
        Err(StoreError::OutsideRoom)
    ));
    // The six before the refusal are stored and on disk; the ones after it never were.
    assert_eq!(store.set().len(), 1 + 6);
    assert!(store.is_current().expect("lists"));
    let reopened = RoomStore::open_verified(dir.path(), &scene.room()).expect("reopens");
    assert_eq!(reopened.set().len(), 1 + 6);
    store
        .ingest_batch(&all[6..])
        .expect("the rest still stores");
}

#[test]
fn a_landing_under_way_is_answered_busy() {
    use super::wire::{LinkRefusal, RoomReply};
    let reply = RoomReply::Refused(LinkRefusal::Busy);
    assert_eq!(RoomReply::from_answer(&reply.to_answer()), Ok(reply));
}
