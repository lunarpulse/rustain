//! The view's own rules: the order of posts and who is shown a refused post.

use serde_json::{Value, json};

use super::super::fold::{VerifiedSet, fold};
use super::super::object::{
    Actor, EntryHash, Hash32, UnsignedEntry, VerifiedEntry, sign_entry, verify_entry,
};
use super::super::profile::{Kind, Profile};
use super::super::tests::{Scene, remove_body, signer, text};
use super::*;
use crate::adapters::rap::AgentSigner;

/// One entry of a feed, with the declared clock chosen by the test.
fn entry(
    who: &AgentSigner,
    scene: &Scene,
    membership: Hash32,
    seq: u64,
    prev: Option<&VerifiedEntry>,
    deps: &[&VerifiedEntry],
    at_ms: u64,
    body: Value,
    kind: Kind,
) -> VerifiedEntry {
    let mut hashes: Vec<EntryHash> = deps.iter().map(|dep| dep.hash()).collect();
    hashes.sort();
    let signed = sign_entry(
        who,
        UnsignedEntry {
            v: 1,
            room: Some(scene.room()),
            author: who.identity().peer_id.clone(),
            membership: Some(membership),
            seq,
            prev: prev.map(VerifiedEntry::hash),
            deps: hashes,
            actor: Actor::Operator,
            at_ms,
            kind,
            body,
        },
    )
    .expect("entry signs");
    verify_entry(signed.as_bytes()).expect("entry verifies")
}

fn project_of(
    entries: &[&VerifiedEntry],
    scene: &Scene,
    you: &AgentSigner,
    audience: ViewAudience,
) -> RoomView {
    let mut set = VerifiedSet::new(&scene.genesis).expect("a genesis");
    for held in entries {
        set.insert((*held).clone()).expect("same room");
    }
    let projection = fold(&set, Profile::for_genesis(1).expect("version 1"));
    RoomView::project(&set, &projection, audience, &you.identity().peer_id)
}

/// Kira, with Mina admitted; Kira's feed ends at the join.
struct Room {
    scene: Scene,
    kira: AgentSigner,
    mina: AgentSigner,
    invite: VerifiedEntry,
    join: VerifiedEntry,
}

fn room() -> Room {
    let mut scene = Scene::new();
    let mina = signer(2);
    let (invite, join) = scene.admit(&mina, "Mina");
    Room {
        scene,
        kira: signer(1),
        mina,
        invite,
        join,
    }
}

fn texts(view: &RoomView) -> Vec<&str> {
    view.posts.iter().map(|post| post.text.as_str()).collect()
}

/// Causal order first: a back-dated second post stays behind the first, and only between
/// entries that do not follow one another does the declared clock decide. Every host that
/// holds the same entries lists them alike, whatever order it received them in.
#[test]
fn posts_follow_causality_and_the_clock_orders_only_concurrent_ones() {
    let room = room();
    let root = room.scene.room();
    let first = entry(
        &room.kira,
        &room.scene,
        *root.as_hash(),
        3,
        Some(&room.join),
        &[],
        100,
        text("kira-1"),
        Kind::Chat,
    );
    // The clock stepped back: declared earlier than the post it follows.
    let second = entry(
        &room.kira,
        &room.scene,
        *root.as_hash(),
        4,
        Some(&first),
        &[],
        50,
        text("kira-2"),
        Kind::Chat,
    );
    // Concurrent with both: declared between them.
    let mina = entry(
        &room.mina,
        &room.scene,
        *room.join.hash().as_hash(),
        0,
        None,
        &[&room.join],
        75,
        text("mina-1"),
        Kind::Chat,
    );
    let base = [&room.invite, &room.join];
    let one = [base[0], base[1], &first, &second, &mina];
    let two = [&mina, &second, &first, base[1], base[0]];

    let view = project_of(&one, &room.scene, &room.kira, ViewAudience::Writer);
    assert_eq!(texts(&view), ["mina-1", "kira-1", "kira-2"]);
    let again = project_of(&two, &room.scene, &room.kira, ViewAudience::Writer);
    assert_eq!(texts(&again), texts(&view), "the same on every host");
}

/// A refused post is the creator's alone to see, named by what its author declared.
#[test]
fn a_refused_post_is_shown_to_the_creator_with_the_authors_declared_names() {
    let room = room();
    let root = room.scene.room();
    let removal = entry(
        &room.kira,
        &room.scene,
        *root.as_hash(),
        3,
        Some(&room.join),
        &[],
        200,
        remove_body(&room.mina.identity().peer_id),
        Kind::Remove,
    );
    // Concurrent with the removal: it does not precede it, so it is void.
    let late = entry(
        &room.mina,
        &room.scene,
        *room.join.hash().as_hash(),
        0,
        None,
        &[&room.join],
        300,
        text("too late"),
        Kind::Chat,
    );
    let held = [&room.invite, &room.join, &removal, &late];

    let creator = project_of(&held, &room.scene, &room.kira, ViewAudience::Writer);
    let [void] = creator.voids.as_slice() else {
        panic!("one void entry: {:?}", creator.voids);
    };
    assert_eq!(void.entry, late.hash());
    assert_eq!(void.kind, EntryKind::Chat);
    assert_eq!(void.agent_name.as_deref(), Some("Mina-agent"));
    assert_eq!(void.operator_label.as_deref(), Some("Mina"));
    assert!(creator.posts.is_empty(), "and it is no post");

    let observer = project_of(&held, &room.scene, &room.kira, ViewAudience::Observer);
    assert!(
        observer.voids.is_empty(),
        "the creator's observer is not told of the refusal"
    );
    // The author is told which of its own posts the room refused, and nothing of others.
    let author = project_of(&held, &room.scene, &room.mina, ViewAudience::Writer);
    let [own] = author.voids.as_slice() else {
        panic!("its own post: {:?}", author.voids);
    };
    assert_eq!(own.entry, late.hash());
}
