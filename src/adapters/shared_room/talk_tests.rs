//! Tests of the talk profile's kinds and bodies (Story 28.2, unit U1), and the scene the fold
//! tests of that profile (`fold_talk_tests`) are built on.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use super::fold::{EntryStatus, VerifiedSet, fold};
use super::object::{
    Actor, ChatBodyV2, CloseProposalBody, EntryHash, FeedKey, GenesisBody, Hash32, MediatorBody,
    MemberDescriptor, ObjectError, RoomId, SummaryBody, Terms, UnsignedAcceptance, UnsignedEntry,
    VerifiedEntry, WakeBody, WakeClass, sign_acceptance, sign_entry, verify_entry,
};
use super::profile::{
    Kind, MAX_COVERS, MAX_NAMES, MAX_NOTE_BYTES, MAX_REASON_BYTES, MAX_SUMMARY_BYTES, Profile,
};
use super::tests::{join_body, signer, tokens};
use crate::adapters::rap::AgentSigner;
use crate::domain::models::PeerId;

// ── the scene ────────────────────────────────────────────────────────────────────────────────

fn descriptor(operator: &str) -> MemberDescriptor {
    MemberDescriptor {
        agent_name: format!("{operator}-agent"),
        domain: "docs".to_owned(),
        operator_label: operator.to_owned(),
        home_relay: None,
        own_limit: tokens(5_000),
        supported_versions: vec![1, 2],
    }
}

/// One author's chain at version 2.
pub(super) struct TalkChain {
    signer: AgentSigner,
    room: RoomId,
    key: FeedKey,
    join: Option<EntryHash>,
    last: Option<VerifiedEntry>,
}

impl TalkChain {
    pub(super) fn peer(&self) -> PeerId {
        self.signer.identity().peer_id.clone()
    }

    /// Sign the next entry. A member's first entry adds its join to `deps`.
    pub(super) fn push(
        &mut self,
        actor: Actor,
        deps: &[&VerifiedEntry],
        kind: Kind,
        body: Value,
    ) -> VerifiedEntry {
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
                v: 2,
                room: Some(self.room),
                author: self.peer(),
                membership: Some(self.key.membership),
                seq,
                prev: self.last.as_ref().map(VerifiedEntry::hash),
                deps: hashes,
                actor,
                at_ms: seq + 2,
                kind,
                body,
            },
        )
        .expect("entry signs");
        let entry = verify_entry(signed.as_bytes()).expect("entry verifies");
        self.last = Some(entry.clone());
        entry
    }

    /// An operator's chat naming `names` and answering `reply_to`.
    pub(super) fn operator_chat(
        &mut self,
        deps: &[&VerifiedEntry],
        words: &str,
        names: &[&PeerId],
        reply_to: Option<&VerifiedEntry>,
    ) -> VerifiedEntry {
        self.push(
            Actor::Operator,
            deps,
            Kind::Chat,
            chat_body(words, names, reply_to),
        )
    }

    /// An agent's chat naming `names` and answering `reply_to`.
    pub(super) fn agent_chat(
        &mut self,
        deps: &[&VerifiedEntry],
        words: &str,
        names: &[&PeerId],
        reply_to: Option<&VerifiedEntry>,
    ) -> VerifiedEntry {
        self.push(
            Actor::Agent,
            deps,
            Kind::Chat,
            chat_body(words, names, reply_to),
        )
    }

    /// An agent's `wake` entry about `naming`.
    pub(super) fn wake(
        &mut self,
        deps: &[&VerifiedEntry],
        naming: &EntryHash,
        class: WakeClass,
    ) -> VerifiedEntry {
        let body = WakeBody {
            naming: *naming,
            class,
            reason: None,
        };
        self.push(
            Actor::Agent,
            deps,
            Kind::Wake,
            body.to_value().expect("wake body encodes"),
        )
    }
}

/// The body of a version 2 `chat`; the names are put in ascending order.
pub(super) fn chat_body(words: &str, names: &[&PeerId], reply_to: Option<&VerifiedEntry>) -> Value {
    let mut names: Vec<PeerId> = names.iter().map(|peer| (*peer).clone()).collect();
    names.sort();
    ChatBodyV2 {
        text: words.to_owned(),
        names,
        reply_to: reply_to.map(VerifiedEntry::hash),
    }
    .to_value()
    .expect("chat body encodes")
}

pub(super) fn mediator_body(member: &PeerId) -> Value {
    MediatorBody {
        member: member.clone(),
    }
    .to_value()
    .expect("mediator body encodes")
}

pub(super) fn summary_body(words: &str, covers: &[&VerifiedEntry]) -> Value {
    let mut covers: Vec<EntryHash> = covers.iter().map(|entry| entry.hash()).collect();
    covers.sort();
    SummaryBody {
        text: words.to_owned(),
        covers,
    }
    .to_value()
    .expect("summary body encodes")
}

pub(super) fn proposal_body(discussion: &EntryHash, note: Option<&str>) -> Value {
    CloseProposalBody {
        discussion: *discussion,
        note: note.map(str::to_owned),
    }
    .to_value()
    .expect("proposal body encodes")
}

/// A room at version 2 with Kira (creator), Mina and Joon admitted, every entry one signed
/// object.
pub(super) struct Trio {
    pub genesis: VerifiedEntry,
    pub kira: TalkChain,
    pub mina: TalkChain,
    pub joon: TalkChain,
    /// The invites and joins that admitted Mina and Joon.
    pub base: Vec<VerifiedEntry>,
}

impl Trio {
    pub(super) fn new() -> Self {
        let creator = signer(1);
        let body = GenesisBody {
            name: "Docs room".to_owned(),
            topic: "ship the docs".to_owned(),
            budget: tokens(100_000),
            creator: descriptor("Kira"),
        };
        let signed = sign_entry(
            &creator,
            UnsignedEntry {
                v: 2,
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
        let mut kira = TalkChain {
            signer: creator,
            room: genesis.room_id(),
            key: genesis.feed_key(),
            join: None,
            last: Some(genesis.clone()),
        };
        let mut base = Vec::new();
        let mut admit = |who: AgentSigner, operator: &str| {
            let (invite, join) = admit_one(&mut kira, &who, operator, &terms);
            base.push(invite);
            let chain = TalkChain {
                room: join.room_id(),
                key: FeedKey::member(who.identity().peer_id.clone(), &join.hash()),
                join: Some(join.hash()),
                last: None,
                signer: who,
            };
            base.push(join);
            chain
        };
        let mina = admit(signer(2), "Mina");
        let joon = admit(signer(3), "Joon");
        Self {
            genesis,
            kira,
            mina,
            joon,
            base,
        }
    }

    pub(super) fn profile(&self) -> Profile {
        Profile::for_genesis(2).expect("version 2 is served for this test")
    }

    /// The set of the room's base entries and `entries`.
    pub(super) fn set(&self, entries: &[&VerifiedEntry]) -> VerifiedSet {
        let mut set = VerifiedSet::new(&self.genesis).expect("a genesis opens a set");
        for entry in self.base.iter().chain(entries.iter().copied()) {
            set.insert(entry.clone()).expect("same room");
        }
        set
    }

    pub(super) fn project(&self, entries: &[&VerifiedEntry]) -> super::fold::Projection {
        fold(&self.set(entries), self.profile())
    }
}

fn admit_one(
    kira: &mut TalkChain,
    who: &AgentSigner,
    operator: &str,
    terms: &Terms,
) -> (VerifiedEntry, VerifiedEntry) {
    let invite = kira.push(
        Actor::Operator,
        &[],
        Kind::Invite,
        super::object::InviteBody {
            invitee: who.identity().peer_id.clone(),
            invitee_key: URL_SAFE_NO_PAD.encode(&who.identity().public_key),
            invitee_relay: None,
            terms_digest: terms.digest(),
            issued_ms: 5,
        }
        .to_value()
        .expect("invite body encodes"),
    );
    let accepted = sign_acceptance(
        who,
        2,
        UnsignedAcceptance {
            invite: invite.hash(),
            terms_digest: terms.digest(),
            descriptor: descriptor(operator),
        },
    )
    .expect("acceptance signs");
    let join = kira.push(Actor::Operator, &[], Kind::Join, join_body(&accepted));
    (invite, join)
}

// ── the profile ──────────────────────────────────────────────────────────────────────────────

#[test]
fn this_build_serves_versions_one_to_seven_and_creates_rooms_at_the_newest() {
    assert_eq!(Profile::HIGHEST_VERSION, 7);
    for version in 1..=7 {
        assert_eq!(
            Profile::for_genesis(version).expect("served").version(),
            version
        );
    }
    assert_eq!(Profile::SUPPORTED, [1, 2, 3, 4, 5, 6, 7]);
    assert_eq!(
        Profile::for_genesis(8).unwrap_err(),
        ObjectError::UnsupportedVersion(8)
    );
    // The newest profile has the kinds of the talking room and of the room that outlives its
    // creator.
    let newest = Profile::for_genesis(6).expect("served");
    for kind in Profile::for_genesis(2)
        .expect("served")
        .kinds()
        .iter()
        .chain(Profile::for_genesis(3).expect("served").kinds())
    {
        assert!(newest.has(*kind), "{kind:?} is in the newest profile");
    }
}

#[test]
fn version_two_adds_four_kinds_to_version_ones_eight_and_version_one_keeps_its_own() {
    let one = Profile::for_genesis(1).expect("version 1");
    let two = Profile::for_genesis(2).expect("version 2");
    let added = [
        Kind::Mediator,
        Kind::Summary,
        Kind::CloseProposal,
        Kind::Wake,
    ];
    assert_eq!(one.kinds().len(), 8);
    assert_eq!(two.kinds().len(), 12);
    for kind in one.kinds() {
        assert!(two.has(*kind));
    }
    for kind in added {
        assert!(two.has(kind));
        assert!(!one.has(kind), "{kind:?} is not a version 1 kind");
        assert_eq!(one.kind(kind.as_str()), None);
        assert_eq!(two.kind(kind.as_str()), Some(kind));
    }
    assert!(one.has(Kind::Chat) && two.has(Kind::Chat));
    // Only a `mediator` changes who may act.
    for kind in added {
        assert_eq!(kind.is_authority(), kind == Kind::Mediator);
    }
}

#[test]
fn a_chat_body_is_the_profiles_own_and_never_the_others() {
    let t = Trio::new();
    let kira = t.kira.peer();
    let one = Profile::for_genesis(1).expect("version 1");
    let two = t.profile();
    let entry = |version: u16, body: Value| UnsignedEntry {
        v: version,
        room: Some(t.genesis.room_id()),
        author: kira.clone(),
        membership: Some(*t.genesis.room_id().as_hash()),
        seq: 4,
        prev: Some(t.base[3].hash()),
        deps: Vec::new(),
        actor: Actor::Operator,
        at_ms: 1,
        kind: Kind::Chat,
        body,
    };
    let v1_body = json!({"text": "hi"});
    let v2_body = chat_body("hi", &[], None);
    assert!(one.check(&entry(1, v1_body.clone())).is_ok());
    assert!(one.check(&entry(1, v2_body.clone())).is_err());
    assert!(two.check(&entry(2, v2_body)).is_ok());
    assert!(two.check(&entry(2, v1_body)).is_err());
}

#[test]
fn a_mediator_is_written_by_an_operator_and_a_wake_by_an_agent() {
    let mut t = Trio::new();
    let mina = t.mina.peer();
    let kira = t.kira.peer();
    let creator = signer(1);
    let room = t.genesis.room_id();
    let unsigned = |actor: Actor, kind: Kind, body: Value| UnsignedEntry {
        v: 2,
        room: Some(room),
        author: kira.clone(),
        membership: Some(*room.as_hash()),
        seq: 5,
        prev: Some(t.base[3].hash()),
        deps: Vec::new(),
        actor,
        at_ms: 1,
        kind,
        body,
    };
    let sign =
        |actor: Actor, kind: Kind, body: Value| sign_entry(&creator, unsigned(actor, kind, body));
    let mediator = mediator_body(&mina);
    assert!(sign(Actor::Operator, Kind::Mediator, mediator.clone()).is_ok());
    assert!(matches!(
        sign(Actor::Agent, Kind::Mediator, mediator).unwrap_err(),
        ObjectError::Invalid { field: "actor", .. }
    ));
    let question = t.kira.operator_chat(&[], "q", &[&mina], None);
    let wake = WakeBody {
        naming: question.hash(),
        class: WakeClass::Queued,
        reason: None,
    }
    .to_value()
    .expect("wake body encodes");
    assert!(sign(Actor::Agent, Kind::Wake, wake.clone()).is_ok());
    assert!(matches!(
        sign(Actor::Operator, Kind::Wake, wake).unwrap_err(),
        ObjectError::Invalid { field: "actor", .. }
    ));
    // A summary and a proposal come from either hand.
    let summary = summary_body("done", &[]);
    for actor in [Actor::Agent, Actor::Operator] {
        assert!(sign(actor, Kind::Summary, summary.clone()).is_ok());
        let proposal = proposal_body(&question.hash(), None);
        assert!(sign(actor, Kind::CloseProposal, proposal).is_ok());
    }
}

// ── the bodies ───────────────────────────────────────────────────────────────────────────────

fn peers(count: u8) -> Vec<PeerId> {
    let mut peers: Vec<PeerId> = (1..=count)
        .map(|seed| signer(seed).identity().peer_id.clone())
        .collect();
    peers.sort();
    peers
}

fn hashes(count: u8) -> Vec<EntryHash> {
    let mut hashes: Vec<EntryHash> = (1..=count)
        .map(|seed| EntryHash::from_hash(Hash32::of(&[seed])))
        .collect();
    hashes.sort();
    hashes
}

#[test]
fn names_are_ascending_unique_and_at_most_sixteen() {
    let make = |names: Vec<PeerId>| {
        ChatBodyV2 {
            text: "hi".to_owned(),
            names,
            reply_to: None,
        }
        .to_value()
        .expect("encodes")
    };
    let ascending = peers(u8::try_from(MAX_NAMES).expect("small"));
    assert!(ChatBodyV2::from_value(&make(ascending.clone())).is_ok());
    assert!(ChatBodyV2::from_value(&make(Vec::new())).is_ok());

    let mut too_many = peers(u8::try_from(MAX_NAMES + 1).expect("small"));
    assert!(ChatBodyV2::from_value(&make(too_many.clone())).is_err());
    too_many.truncate(MAX_NAMES);
    let mut descending = too_many.clone();
    descending.reverse();
    assert!(ChatBodyV2::from_value(&make(descending)).is_err());
    let mut doubled = peers(3);
    doubled[1] = doubled[0].clone();
    assert!(ChatBodyV2::from_value(&make(doubled)).is_err());
}

#[test]
fn a_chat_body_has_exactly_its_three_fields_and_visible_plain_text() {
    let good = chat_body_raw(&json!({"text": "hi", "names": [], "reply_to": null}));
    assert!(good.is_ok());
    for body in [
        json!({"text": "hi"}),
        json!({"text": "hi", "names": []}),
        json!({"text": "hi", "names": [], "reply_to": null, "extra": 1}),
        json!({"text": "", "names": [], "reply_to": null}),
        json!({"text": "a\u{202e}b", "names": [], "reply_to": null}),
        json!({"text": "hi", "names": [], "reply_to": "not-a-hash"}),
    ] {
        assert!(chat_body_raw(&body).is_err(), "{body}");
    }
}

fn chat_body_raw(body: &Value) -> Result<ChatBodyV2, ObjectError> {
    ChatBodyV2::from_value(body)
}

#[test]
fn a_summary_is_one_short_line_covering_at_most_sixteen_messages() {
    let make = |words: &str, covers: Vec<EntryHash>| {
        SummaryBody {
            text: words.to_owned(),
            covers,
        }
        .to_value()
        .expect("encodes")
    };
    let max = "x".repeat(MAX_SUMMARY_BYTES);
    assert!(SummaryBody::from_value(&make(&max, Vec::new())).is_ok());
    assert!(SummaryBody::from_value(&make(&format!("{max}x"), Vec::new())).is_err());
    assert!(SummaryBody::from_value(&make("", Vec::new())).is_err());
    assert!(SummaryBody::from_value(&make("two\nlines", Vec::new())).is_err());
    assert!(SummaryBody::from_value(&make("a\u{200b}b", Vec::new())).is_err());

    let full = hashes(u8::try_from(MAX_COVERS).expect("small"));
    assert!(SummaryBody::from_value(&make("ok", full.clone())).is_ok());
    let mut over = hashes(u8::try_from(MAX_COVERS + 1).expect("small"));
    assert!(SummaryBody::from_value(&make("ok", over.clone())).is_err());
    over.truncate(MAX_COVERS);
    over.reverse();
    assert!(SummaryBody::from_value(&make("ok", over)).is_err());
    let doubled = vec![full[0], full[0]];
    assert!(SummaryBody::from_value(&make("ok", doubled)).is_err());
}

#[test]
fn a_proposal_note_and_a_wake_reason_are_short_labels_or_absent() {
    let discussion = EntryHash::from_hash(Hash32::of(b"discussion"));
    let proposal = |note: Option<String>| {
        CloseProposalBody { discussion, note }
            .to_value()
            .expect("encodes")
    };
    assert!(CloseProposalBody::from_value(&proposal(None)).is_ok());
    assert!(CloseProposalBody::from_value(&proposal(Some("y".repeat(MAX_NOTE_BYTES)))).is_ok());
    assert!(
        CloseProposalBody::from_value(&proposal(Some("y".repeat(MAX_NOTE_BYTES + 1)))).is_err()
    );
    assert!(CloseProposalBody::from_value(&proposal(Some(String::new()))).is_err());
    assert!(CloseProposalBody::from_value(&proposal(Some("a\nb".to_owned()))).is_err());
    assert!(CloseProposalBody::from_value(&json!({"discussion": discussion})).is_err());

    let wake = |reason: Option<String>| {
        WakeBody {
            naming: discussion,
            class: WakeClass::Refused,
            reason,
        }
        .to_value()
        .expect("encodes")
    };
    assert!(WakeBody::from_value(&wake(None)).is_ok());
    assert!(WakeBody::from_value(&wake(Some("z".repeat(MAX_REASON_BYTES)))).is_ok());
    assert!(WakeBody::from_value(&wake(Some("z".repeat(MAX_REASON_BYTES + 1)))).is_err());
    assert!(WakeBody::from_value(&wake(Some("queue\u{202e}full".to_owned()))).is_err());
}

#[test]
fn a_wake_class_is_one_of_five_and_nothing_else() {
    let naming = EntryHash::from_hash(Hash32::of(b"naming"));
    for (class, word) in [
        (WakeClass::Queued, "queued"),
        (WakeClass::Held, "held"),
        (WakeClass::Admitted, "admitted"),
        (WakeClass::Refused, "refused"),
        (WakeClass::Unknown, "unknown"),
    ] {
        let body = json!({"naming": naming, "class": word, "reason": null});
        assert_eq!(WakeBody::from_value(&body).expect("reads").class, class);
        assert_eq!(
            WakeBody {
                naming,
                class,
                reason: None
            }
            .to_value()
            .expect("encodes"),
            body
        );
    }
    let other = json!({"naming": naming, "class": "woken", "reason": null});
    assert!(WakeBody::from_value(&other).is_err());
}

#[test]
fn a_mediator_body_names_exactly_one_member() {
    let member = signer(2).identity().peer_id.clone();
    let body = mediator_body(&member);
    assert_eq!(
        MediatorBody::from_value(&body).expect("reads").member,
        member
    );
    assert!(MediatorBody::from_value(&json!({"member": member, "extra": 1})).is_err());
    assert!(MediatorBody::from_value(&json!({})).is_err());
}

/// What a named agent's model is shown is read from the projection: the sender of each entry
/// from its descriptor, its signed actor and the viewer's pins; the discussion from the reply
/// chain; and text outside both only when the operator selected it.
#[cfg(unix)]
#[test]
fn the_model_context_is_read_from_the_projection_and_only_the_selection_adds_text() {
    use crate::adapters::conversation::room_input::{Context, sender_of};

    let mut t = Trio::new();
    let (kira, mina) = (t.kira.peer(), t.mina.peer());
    let root = t.joon.operator_chat(&[], "is the build red?", &[], None);
    let middle = t
        .kira
        .operator_chat(&[&root], "since when?", &[], Some(&root));
    let naming = t
        .kira
        .operator_chat(&[], "@mina can you look?", &[&mina], Some(&middle));
    let unrelated = t.joon.operator_chat(&[&naming], "lunch?", &[], None);
    let answer = t.mina.agent_chat(&[&naming], "on it", &[], Some(&naming));
    // An agent that speaks without being named is void: nobody is shown as its sender.
    let unprompted = t.joon.agent_chat(&[], "me too", &[], None);
    let projection = t.project(&[&root, &middle, &naming, &unrelated, &answer, &unprompted]);
    let alias = |peer: &PeerId| (*peer == kira).then(|| "kira-pin".to_owned());
    for (name, entry) in [
        ("root", &root),
        ("middle", &middle),
        ("naming", &naming),
        ("unrelated", &unrelated),
        ("answer", &answer),
    ] {
        assert_eq!(
            projection.status(&entry.hash()),
            Some(EntryStatus::Valid),
            "{name} is a valid entry of the scene"
        );
    }

    let sender = sender_of(&projection, &naming.hash(), &alias).expect("a valid chat");
    assert_eq!(
        (sender.agent.as_str(), sender.operator.as_str()),
        ("Kira-agent", "Kira")
    );
    assert!(sender.typed, "the signed actor is the operator");
    assert_eq!(sender.alias.as_deref(), Some("kira-pin"));
    assert!(!sender.introduced, "the creator was introduced by no one");
    let introduced = sender_of(&projection, &root.hash(), &alias).expect("a valid chat");
    assert!(introduced.introduced && introduced.alias.is_none());
    let said = sender_of(&projection, &answer.hash(), &alias).expect("a valid chat");
    assert!(!said.typed, "an agent's entry never claims to be typed");
    assert!(sender_of(&projection, &unprompted.hash(), &alias).is_none());
    assert!(sender_of(&projection, &t.genesis.hash(), &alias).is_none());

    // The discussion is the chain the naming answers, newest first, and nothing else.
    let context = Context::read(&projection, &naming.hash(), &[], None, &alias);
    let said: Vec<&str> = context
        .discussion
        .iter()
        .map(|earlier| earlier.text.as_str())
        .collect();
    assert_eq!(said, ["since when?", "is the build red?"]);
    assert!(
        context.selected.is_empty(),
        "nothing is added without a selection"
    );

    // Only what the operator selected is added, in the order given; an entry the room does not
    // hold, or that is void, is skipped.
    let nothing = EntryHash::from_hash(Hash32::of(b"nothing"));
    let selected = Context::read(
        &projection,
        &naming.hash(),
        &[unrelated.hash(), nothing, unprompted.hash()],
        None,
        &alias,
    );
    let chosen: Vec<&str> = selected
        .selected
        .iter()
        .map(|earlier| earlier.text.as_str())
        .collect();
    assert_eq!(chosen, ["lunch?"]);
    assert_eq!(selected.discussion, context.discussion);
}
