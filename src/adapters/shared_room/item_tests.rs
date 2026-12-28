//! Tests of profile 5's kinds and bodies (Story 28.3, unit I1), and the room the fold tests of
//! that profile (`fold_items_tests`) are built on.
//!

use serde_json::{Value, json};

use super::authority_tests::Feed;
use super::fold::{Projection, VerifiedSet, fold};
use super::object::{
    Actor, ChatBodyV5, ContributionBody, DiscussionCloseBody, EntryHash, GenesisBody, Hash32,
    ItemBody, MediatorBodyV5, MemberDescriptor, ObjectError, ReleaseBody, TakeBody,
    UnsignedAcceptance, UnsignedEntry, VerifiedEntry, sign_acceptance, sign_entry, verify_entry,
};
use super::product::{MAX_PRODUCT_BYTES, Product};
use super::profile::{
    Kind, MAX_DOMAIN_BYTES, MAX_ITEM_TITLE_BYTES, MAX_NAMES, MAX_RESOLVES, MAX_SUMMARY_BYTES,
    Profile,
};
use super::tests::{invite_body, join_body, signer, tokens};
use crate::adapters::rap::AgentSigner;
use crate::domain::models::PeerId;

/// The room protocol version of the work profile.
pub(super) const V5: u16 = 5;

fn descriptor(operator: &str, domain: &str) -> MemberDescriptor {
    MemberDescriptor {
        agent_name: format!("{operator}-agent"),
        domain: domain.to_owned(),
        operator_label: operator.to_owned(),
        home_relay: None,
        own_limit: tokens(5_000),
        supported_versions: vec![1, 2, 3, 4, 5],
    }
}

// ── bodies ───────────────────────────────────────────────────────────────────────────────────

pub(super) fn item_body(domain: &str, title: &str) -> Value {
    ItemBody {
        domain: domain.to_owned(),
        title: title.to_owned(),
    }
    .to_value()
    .expect("item body encodes")
}

pub(super) fn take_body(item: &VerifiedEntry) -> Value {
    TakeBody { item: item.hash() }
        .to_value()
        .expect("take body encodes")
}

pub(super) fn release_body(item: &VerifiedEntry) -> Value {
    ReleaseBody { item: item.hash() }
        .to_value()
        .expect("release body encodes")
}

/// The body of a version 5 `chat`; the names are put in ascending order.
pub(super) fn chat5(
    words: &str,
    names: &[&PeerId],
    reply_to: Option<&VerifiedEntry>,
    item: Option<&VerifiedEntry>,
) -> Value {
    let mut names: Vec<PeerId> = names.iter().map(|peer| (*peer).clone()).collect();
    names.sort();
    ChatBodyV5 {
        text: words.to_owned(),
        names,
        reply_to: reply_to.map(VerifiedEntry::hash),
        item: item.map(VerifiedEntry::hash),
    }
    .to_value()
    .expect("chat body encodes")
}

/// The body of a version 5 `mediator`: the room's, or one item's.
pub(super) fn mediator5(member: &PeerId, item: Option<&VerifiedEntry>) -> Value {
    MediatorBodyV5 {
        member: member.clone(),
        item: item.map(VerifiedEntry::hash),
    }
    .to_value()
    .expect("mediator body encodes")
}

/// A contribution marker; the body of the product is whatever `seed` hashes to.
pub(super) fn contribution(
    item: &VerifiedEntry,
    product: Product,
    seed: &str,
    supersedes: Option<&VerifiedEntry>,
) -> ContributionBody {
    ContributionBody {
        item: item.hash(),
        content_hash: Hash32::of(seed.as_bytes()),
        size: u64::try_from(seed.len()).unwrap_or(0),
        summary: format!("summary of {seed}"),
        product,
        touches: vec!["src/lib.rs".to_owned()],
        repo: "a".repeat(40),
        supersedes: supersedes.map(VerifiedEntry::hash),
        resolves: Vec::new(),
    }
}

pub(super) fn contribution_body(body: &ContributionBody) -> Value {
    body.to_value().expect("contribution body encodes")
}

pub(super) fn close_body(
    item: &VerifiedEntry,
    proposal: Option<&VerifiedEntry>,
    kept: bool,
) -> Value {
    DiscussionCloseBody {
        item: item.hash(),
        proposal: proposal.map(VerifiedEntry::hash),
        kept,
    }
    .to_value()
    .expect("discussion close body encodes")
}

// ── the room ─────────────────────────────────────────────────────────────────────────────────

/// An entry the agent of `feed` writes.
pub(super) fn by_agent(
    feed: &mut Feed,
    deps: &[&VerifiedEntry],
    kind: Kind,
    body: Value,
) -> VerifiedEntry {
    let entry = feed
        .try_build(deps, Actor::Agent, kind, body)
        .expect("entry signs");
    feed.adopt(&entry);
    entry
}

/// An entry the operator of `feed` writes.
pub(super) fn by_operator(
    feed: &mut Feed,
    deps: &[&VerifiedEntry],
    kind: Kind,
    body: Value,
) -> VerifiedEntry {
    feed.push(deps, kind, body)
}

/// A room of version 5. Kira (dev) creates it; Mina (test), Joon (docs) and Lena (test) are
/// admitted. While it lives, this thread serves version 5.
pub(super) struct World5 {
    pub genesis: VerifiedEntry,
    pub kira: Feed,
    pub mina: Feed,
    pub joon: Feed,
    pub lena: Feed,
    /// The invites and joins that admitted the three.
    pub base: Vec<VerifiedEntry>,
}

impl World5 {
    pub(super) fn new() -> Self {
        let creator = signer(1);
        let body = GenesisBody {
            name: "Docs room".to_owned(),
            topic: "ship the docs".to_owned(),
            budget: tokens(100_000),
            creator: descriptor("Kira", "dev"),
        };
        let signed = sign_entry(
            &creator,
            UnsignedEntry {
                v: V5,
                room: None,
                author: creator.identity().peer_id.clone(),
                membership: None,
                seq: 0,
                prev: None,
                deps: Vec::new(),
                actor: Actor::Operator,
                at_ms: 10,
                kind: Kind::Genesis,
                body: body.to_value().expect("genesis body encodes"),
            },
        )
        .expect("genesis signs");
        let genesis = verify_entry(signed.as_bytes()).expect("genesis verifies");
        let terms = body.terms();
        let mut kira = Feed::creator(creator, &genesis);
        let mut base = Vec::new();
        let mut admit = |who: AgentSigner, operator: &str, domain: &str| {
            let invite = kira.push(&[], Kind::Invite, invite_body(&who, &terms));
            let accepted = sign_acceptance(
                &who,
                V5,
                UnsignedAcceptance {
                    invite: invite.hash(),
                    terms_digest: terms.digest(),
                    descriptor: descriptor(operator, domain),
                },
            )
            .expect("acceptance signs");
            let join = kira.push(&[], Kind::Join, join_body(&accepted));
            let feed = Feed::member(who, &join);
            base.extend([invite, join]);
            feed
        };
        let mina = admit(signer(2), "Mina", "test");
        let joon = admit(signer(3), "Joon", "docs");
        let lena = admit(signer(4), "Lena", "test");
        Self {
            genesis,
            kira,
            mina,
            joon,
            lena,
            base,
        }
    }

    pub(super) fn profile(&self) -> Profile {
        Profile::for_genesis(V5).expect("version 5 is served for this test")
    }

    /// The set of the room's base entries and `entries`.
    pub(super) fn set(&self, entries: &[&VerifiedEntry]) -> VerifiedSet {
        let mut set = VerifiedSet::new(&self.genesis).expect("a genesis opens a set");
        for entry in self.base.iter().chain(entries.iter().copied()) {
            set.insert(entry.clone()).expect("same room");
        }
        set
    }

    pub(super) fn project(&self, entries: &[&VerifiedEntry]) -> Projection {
        fold(&self.set(entries), self.profile())
    }
}

// ── the profile ──────────────────────────────────────────────────────────────────────────────

const NEW_KINDS: [Kind; 5] = [
    Kind::Item,
    Kind::Take,
    Kind::Release,
    Kind::Contribution,
    Kind::DiscussionClose,
];

#[test]
fn version_eight_is_the_newest_and_every_older_version_is_still_served() {
    assert_eq!(Profile::HIGHEST_VERSION, 8);
    assert_eq!(Profile::SUPPORTED, &[1, 2, 3, 4, 5, 6, 7, 8]);
    for version in Profile::SUPPORTED {
        assert_eq!(
            Profile::for_genesis(*version).expect("served").version(),
            *version
        );
    }
    assert_eq!(
        Profile::for_genesis(V5 + 4).unwrap_err(),
        ObjectError::UnsupportedVersion(V5 + 4)
    );
}

#[test]
fn version_five_is_version_four_and_the_five_kinds_of_work() {
    let four = Profile::for_genesis(4).expect("version 4");
    let five = Profile::for_genesis(V5).expect("version 5");
    assert_eq!(five.kinds().len(), four.kinds().len() + NEW_KINDS.len());
    for kind in four.kinds() {
        assert!(five.has(*kind), "{kind:?} is a kind of version 4");
    }
    for kind in NEW_KINDS {
        assert!(five.has(kind));
        assert!(!four.has(kind), "{kind:?} is not a version 4 kind");
        assert_eq!(five.kind(kind.as_str()), Some(kind));
        assert!(
            !kind.is_authority(),
            "{kind:?} is judged as a member's entry"
        );
    }
    for lower in 1..=3 {
        let profile = Profile::for_genesis(lower).expect("an older profile");
        for kind in NEW_KINDS {
            assert!(!profile.has(kind));
        }
    }
}

fn unsigned(world: &World5, actor: Actor, kind: Kind, body: Value) -> UnsignedEntry {
    UnsignedEntry {
        v: V5,
        room: Some(world.genesis.room_id()),
        author: world.kira.peer(),
        membership: Some(*world.genesis.room_id().as_hash()),
        seq: 9,
        prev: Some(world.base[3].hash()),
        deps: Vec::new(),
        actor,
        at_ms: 1,
        kind,
        body,
    }
}

#[test]
fn each_kind_has_its_writer_the_agent_the_operator_or_either() {
    let world = World5::new();
    let item = world.base[1].clone();
    let creator = signer(1);
    let sign = |actor: Actor, kind: Kind, body: Value| {
        sign_entry(&creator, unsigned(&world, actor, kind, body))
    };
    let wrong = |found: Result<_, ObjectError>| {
        matches!(found, Err(ObjectError::Invalid { field: "actor", .. }))
    };

    // `item` from either hand.
    for actor in [Actor::Operator, Actor::Agent] {
        assert!(sign(actor, Kind::Item, item_body("docs", "Write the guide")).is_ok());
    }
    // `take` and `contribution` from the agent only.
    assert!(sign(Actor::Agent, Kind::Take, take_body(&item)).is_ok());
    assert!(wrong(sign(Actor::Operator, Kind::Take, take_body(&item))));
    let marker = contribution_body(&contribution(&item, Product::Note, "words", None));
    assert!(sign(Actor::Agent, Kind::Contribution, marker.clone()).is_ok());
    assert!(wrong(sign(Actor::Operator, Kind::Contribution, marker)));
    // `release` and `discussion_close` from the operator only.
    assert!(sign(Actor::Operator, Kind::Release, release_body(&item)).is_ok());
    assert!(wrong(sign(
        Actor::Agent,
        Kind::Release,
        release_body(&item)
    )));
    let close = close_body(&item, None, false);
    assert!(sign(Actor::Operator, Kind::DiscussionClose, close.clone()).is_ok());
    assert!(wrong(sign(Actor::Agent, Kind::DiscussionClose, close)));
}

#[test]
fn a_chat_and_a_mediator_name_an_item_in_version_five_only() {
    let world = World5::new();
    let item = world.base[1].clone();
    let mina = world.mina.peer();
    let five = world.profile();
    let four = Profile::for_genesis(4).expect("version 4");
    let entry = |version: u16, kind: Kind, body: Value| UnsignedEntry {
        v: version,
        ..unsigned(&world, Actor::Operator, kind, body)
    };

    let chat = chat5("hello", &[], None, Some(&item));
    assert!(five.check(&entry(V5, Kind::Chat, chat.clone())).is_ok());
    // A version 4 chat has three fields; a version 5 chat has four.
    assert!(four.check(&entry(4, Kind::Chat, chat)).is_err());
    let room_chat = json!({"text": "hi", "names": [], "reply_to": null});
    assert!(four.check(&entry(4, Kind::Chat, room_chat.clone())).is_ok());
    assert!(five.check(&entry(V5, Kind::Chat, room_chat)).is_err());

    let scoped = mediator5(&mina, Some(&item));
    let whole = mediator5(&mina, None);
    assert!(five.check(&entry(V5, Kind::Mediator, scoped)).is_ok());
    assert!(five.check(&entry(V5, Kind::Mediator, whole)).is_ok());
    let old = json!({"member": mina});
    assert!(four.check(&entry(4, Kind::Mediator, old.clone())).is_ok());
    assert!(five.check(&entry(V5, Kind::Mediator, old)).is_err());
}

// ── the bodies ───────────────────────────────────────────────────────────────────────────────

#[test]
fn an_item_is_a_domain_and_a_title_each_one_short_line() {
    let make = |domain: &str, title: &str| item_body(domain, title);
    let domain = "d".repeat(MAX_DOMAIN_BYTES);
    let title = "t".repeat(MAX_ITEM_TITLE_BYTES);
    assert!(ItemBody::from_value(&make(&domain, &title)).is_ok());
    assert!(ItemBody::from_value(&make(&format!("{domain}d"), "ok")).is_err());
    assert!(ItemBody::from_value(&make("docs", &format!("{title}t"))).is_err());
    assert!(ItemBody::from_value(&make("", "ok")).is_err());
    assert!(ItemBody::from_value(&make("docs", "")).is_err());
    assert!(ItemBody::from_value(&make("do\ncs", "ok")).is_err());
    assert!(ItemBody::from_value(&make("docs", "a\u{202e}b")).is_err());
    assert!(ItemBody::from_value(&json!({"domain": "docs"})).is_err());
    assert!(ItemBody::from_value(&json!({"domain": "docs", "title": "x", "more": 1})).is_err());
}

#[test]
fn a_title_of_one_hundred_bytes_is_accepted_and_one_more_is_not() {
    // The bound counts bytes, not characters.
    let hundred = format!("{}{}", "é".repeat(49), "ab");
    assert_eq!(hundred.len(), MAX_ITEM_TITLE_BYTES);
    assert!(ItemBody::from_value(&item_body("docs", &hundred)).is_ok());
    let over = format!("{}{}", "é".repeat(50), "a");
    assert_eq!(over.len(), MAX_ITEM_TITLE_BYTES + 1);
    assert!(ItemBody::from_value(&item_body("docs", &over)).is_err());
}

#[test]
fn a_take_and_a_release_name_exactly_one_item() {
    let item = EntryHash::from_hash(Hash32::of(b"item"));
    assert_eq!(
        TakeBody::from_value(&json!({"item": item}))
            .expect("reads")
            .item,
        item
    );
    assert_eq!(
        ReleaseBody::from_value(&json!({"item": item}))
            .expect("reads")
            .item,
        item
    );
    for body in [
        json!({}),
        json!({"item": item, "extra": 1}),
        json!({"item": "x"}),
    ] {
        assert!(TakeBody::from_value(&body).is_err(), "{body}");
        assert!(ReleaseBody::from_value(&body).is_err(), "{body}");
    }
}

fn item_hash() -> EntryHash {
    EntryHash::from_hash(Hash32::of(b"an item"))
}

fn plain() -> ContributionBody {
    ContributionBody {
        item: item_hash(),
        content_hash: Hash32::of(b"body"),
        size: 4,
        summary: "a report".to_owned(),
        product: Product::Report,
        touches: Vec::new(),
        repo: String::new(),
        supersedes: None,
        resolves: Vec::new(),
    }
}

fn reads(body: &ContributionBody) -> bool {
    ContributionBody::from_value(&body.to_value().expect("encodes")).is_ok()
}

#[test]
fn a_contribution_is_at_most_sixteen_mebibytes_inclusive() {
    let mut body = plain();
    body.size = MAX_PRODUCT_BYTES;
    assert!(reads(&body));
    body.size = MAX_PRODUCT_BYTES + 1;
    assert!(!reads(&body));
    body.size = 0;
    assert!(reads(&body));
}

#[test]
fn a_contribution_summary_is_a_label_of_at_most_two_hundred_and_forty_bytes() {
    let mut body = plain();
    body.summary = "s".repeat(MAX_SUMMARY_BYTES);
    assert!(reads(&body));
    body.summary.push('s');
    assert!(!reads(&body));
    for bad in ["", "two\nlines", "a\u{200b}b"] {
        body.summary = bad.to_owned();
        assert!(!reads(&body), "{bad:?}");
    }
}

#[test]
fn touches_are_plain_ascending_repository_paths() {
    let mut body = plain();
    body.touches = vec!["a/b.rs".to_owned(), "a/c.rs".to_owned()];
    assert!(reads(&body));
    for bad in [
        vec!["b".to_owned(), "a".to_owned()],
        vec!["a".to_owned(), "a".to_owned()],
        vec!["/etc/passwd".to_owned()],
        vec!["../x".to_owned()],
        vec!["a/../x".to_owned()],
        vec!["a//b".to_owned()],
        vec!["a/./b".to_owned()],
        vec!["a/".to_owned()],
        vec![String::new()],
        vec!["a\nb".to_owned()],
        vec!["a\\b".to_owned()],
        vec!["x".repeat(513)],
    ] {
        body.touches = bad.clone();
        assert!(!reads(&body), "{bad:?}");
    }
    body.touches = (0..257).map(|n| format!("f{n:04}")).collect();
    assert!(!reads(&body), "more than 256 paths");
    body.touches.truncate(256);
    assert!(reads(&body));
}

#[test]
fn repo_is_empty_or_a_lowercase_commit_hash() {
    let mut body = plain();
    for good in [String::new(), "a".repeat(40), "0".repeat(64)] {
        body.repo = good;
        assert!(reads(&body));
    }
    for bad in [
        "a".repeat(39),
        "A".repeat(40),
        "g".repeat(40),
        "a".repeat(41),
    ] {
        body.repo = bad.clone();
        assert!(!reads(&body), "{bad:?}");
    }
}

#[test]
fn resolves_are_short_and_ascending_and_this_profile_refuses_any() {
    let mut body = plain();
    let mut hashes: Vec<EntryHash> = (0..=u8::try_from(MAX_RESOLVES).expect("small"))
        .map(|seed| EntryHash::from_hash(Hash32::of(&[seed])))
        .collect();
    hashes.sort();
    body.resolves = hashes[..MAX_RESOLVES].to_vec();
    assert!(reads(&body), "the body allows a list");
    body.resolves = hashes.clone();
    assert!(!reads(&body), "too many");
    body.resolves = vec![hashes[1], hashes[0]];
    assert!(!reads(&body), "not ascending");

    // The profile says nothing is resolved before the story that gives it meaning.
    let world = World5::new();
    let item = world.base[1].clone();
    let creator = signer(1);
    let mut marker = contribution(&item, Product::Note, "words", None);
    marker.resolves = vec![hashes[0]];
    let refused = sign_entry(
        &creator,
        unsigned(
            &world,
            Actor::Agent,
            Kind::Contribution,
            contribution_body(&marker),
        ),
    );
    assert!(matches!(
        refused.unwrap_err(),
        ObjectError::Invalid {
            field: "resolves",
            ..
        }
    ));
}

#[test]
fn a_contribution_has_exactly_its_nine_fields_and_a_closed_product() {
    let body = plain().to_value().expect("encodes");
    assert!(ContributionBody::from_value(&body).is_ok());
    for field in [
        "item",
        "content_hash",
        "size",
        "summary",
        "product",
        "touches",
        "repo",
        "supersedes",
        "resolves",
    ] {
        let mut cut = body.clone();
        cut.as_object_mut().expect("an object").remove(field);
        assert!(
            ContributionBody::from_value(&cut).is_err(),
            "{field} missing"
        );
    }
    let mut extra = body.clone();
    extra["extra"] = json!(1);
    assert!(ContributionBody::from_value(&extra).is_err());
    for product in ["patch", "report", "note", "position"] {
        let mut with = body.clone();
        with["product"] = json!(product);
        assert!(ContributionBody::from_value(&with).is_ok(), "{product}");
    }
    let mut other = body;
    other["product"] = json!("binary");
    assert!(ContributionBody::from_value(&other).is_err());
}

#[test]
fn a_discussion_close_says_what_it_answers_and_whether_it_kept_the_discussion_open() {
    let item = EntryHash::from_hash(Hash32::of(b"item"));
    let proposal = EntryHash::from_hash(Hash32::of(b"proposal"));
    for body in [
        json!({"item": item, "proposal": null, "kept": false}),
        json!({"item": item, "proposal": proposal, "kept": true}),
    ] {
        assert!(DiscussionCloseBody::from_value(&body).is_ok());
    }
    for body in [
        json!({"item": item, "kept": true}),
        json!({"item": item, "proposal": null}),
        json!({"item": item, "proposal": null, "kept": "yes"}),
        json!({"item": item, "proposal": null, "kept": true, "extra": 1}),
    ] {
        assert!(DiscussionCloseBody::from_value(&body).is_err(), "{body}");
    }
}

#[test]
fn names_of_a_version_five_chat_stay_ascending_unique_and_short() {
    let make = |names: Vec<PeerId>| {
        ChatBodyV5 {
            text: "hi".to_owned(),
            names,
            reply_to: None,
            item: None,
        }
        .to_value()
        .expect("encodes")
    };
    let mut peers: Vec<PeerId> = (1..=u8::try_from(MAX_NAMES + 1).expect("small"))
        .map(|seed| signer(seed).identity().peer_id.clone())
        .collect();
    peers.sort();
    assert!(ChatBodyV5::from_value(&make(peers[..MAX_NAMES].to_vec())).is_ok());
    assert!(ChatBodyV5::from_value(&make(peers.clone())).is_err());
    assert!(ChatBodyV5::from_value(&make(vec![peers[1].clone(), peers[0].clone()])).is_err());
    assert!(ChatBodyV5::from_value(&make(vec![peers[0].clone(), peers[0].clone()])).is_err());
}

#[test]
fn a_version_two_chat_becomes_a_version_five_chat_of_no_item() {
    let old = super::object::ChatBodyV2 {
        text: "hi".to_owned(),
        names: Vec::new(),
        reply_to: None,
    };
    let new = ChatBodyV5::from(old.clone());
    assert_eq!(new.text, old.text);
    assert_eq!(new.item, None);
}
