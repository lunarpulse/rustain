//! Story 28.3, unit I9a: the Work block, the item form, Release and the mediator of an item, as
//! the door draws and asks them. A room without items keeps its old screens.

use std::sync::Arc;
use std::time::Duration;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::*;
use crate::adapters::daemon::protocol::{RoomOutcome, SwitchOutcome};
use crate::adapters::shared_room::{
    BodyState, ContributionView, DiscussionView, EntryHash, EntryKind, ItemStateView, ItemView,
    MemberStateView, MemberView, NewItem, PhaseView, Product, RoomAction, RoomId, RoomRefusal,
    RoomView, RoomsLayer, RoomsSwitch, Standing, ViewAudience, VoidView, VoidWhy,
};
use crate::domain::clock::MockClock;

pub(super) const SIZES: [(u16, u16); 3] = [(60, 16), (80, 24), (120, 36)];

/// The version these tests give a room that has items.
const ITEM_VERSION: u16 = 5;

fn knows(version: u16) -> bool {
    version >= ITEM_VERSION
}

pub(super) fn peer(n: u8) -> PeerId {
    PeerId::from_public_key(&[n; 32]).unwrap()
}

pub(super) fn hash(n: u8) -> EntryHash {
    EntryHash::parse(&format!("{n:02x}").repeat(32)).unwrap()
}

fn member(n: u8, name: &str, operator: &str, creator: bool) -> MemberView {
    MemberView {
        peer: peer(n),
        agent_name: name.to_owned(),
        domain: name.to_owned(),
        operator_label: operator.to_owned(),
        own_limit: Budget {
            tokens: Some(60_000),
            cost_micros: None,
        },
        creator,
        coop: false,
        mediator: creator,
        state: MemberStateView::Current,
        introduced_by: (!creator).then(|| peer(1)),
        alias: None,
    }
}

pub(super) fn item(n: u8, label: &str, domain: &str, title: &str) -> ItemView {
    ItemView {
        entry: hash(n),
        label: label.to_owned(),
        domain: domain.to_owned(),
        title: title.to_owned(),
        state: ItemStateView::Open,
        holder: None,
        discussion: DiscussionView::Open,
        opener: peer(1),
        mediator: peer(1),
    }
}

pub(super) fn taken(mut item: ItemView, by: u8) -> ItemView {
    item.state = ItemStateView::Taken;
    item.holder = Some(peer(by));
    item
}

/// Kira creates; Mina and Joon are members. `you` is the viewer.
pub(super) fn room(you: u8, items: Vec<ItemView>) -> RoomView {
    RoomView {
        room: RoomId::parse(&"ab".repeat(32)).unwrap(),
        you: peer(you),
        name: "auth-flow".to_owned(),
        topic: "Add a --retries option to the fetch command (AUTH-412)".to_owned(),
        version: ITEM_VERSION,
        budget: Budget {
            tokens: Some(200_000),
            cost_micros: None,
        },
        audience: ViewAudience::Writer,
        members: vec![
            member(1, "dev", "Kira", true),
            member(2, "test", "Mina", false),
            member(3, "docs", "Joon", false),
        ],
        invites: Vec::new(),
        waiting: 0,
        sent: Vec::new(),
        posts: Vec::new(),
        voids: Vec::new(),
        phase: PhaseView::Active,
        restored: Vec::new(),
        standing: Standing::Normal,
        unreachable: Vec::new(),
        named_away: 0,
        named: Vec::new(),
        shared: Vec::new(),
        notice: None,
        items,
        contributions: Vec::new(),
        conflicts: Vec::new(),
        bundles: Vec::new(),
        disagreements: Vec::new(),
        may_decide: false,
        conflicts_more: 0,
        approvals: Default::default(),
        spend: Default::default(),
    }
}

pub(super) fn door_at(view: RoomView, clock: Arc<MockClock>) -> RoomDoor {
    let mut door = RoomDoor::with_clock(clock).with_items(knows);
    door.apply(&DaemonFrame::RoomsSwitchResult {
        outcome: SwitchOutcome::Switch {
            switch: RoomsSwitch {
                enabled: true,
                layer: RoomsLayer::User,
                config_path: Some("/home/op/.config/rustain/config.toml".to_owned()),
            },
        },
    });
    show(&mut door, view);
    door.on_key(RoomCmd::Open);
    door.take_outbox();
    door.expect.clear();
    door
}

pub(super) fn door_of(view: RoomView) -> RoomDoor {
    door_at(view, Arc::new(MockClock::at_wall_ms(0)))
}

pub(super) fn show(door: &mut RoomDoor, view: RoomView) {
    door.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::View {
            view: Box::new(view),
        },
    });
}

pub(super) fn text(door: &RoomDoor, width: u16, height: u16) -> String {
    let area = Rect::new(0, 0, width, height);
    let mut buf = Buffer::empty(area);
    door.draw(area, &mut buf, &KeyHints::default());
    (1..height - 1)
        .map(|y| {
            (1..width - 1)
                .map(|x| buf[(x, y)].symbol().to_owned())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn says(door: &RoomDoor, sentences: &[&str]) {
    says_at(door, &SIZES, sentences);
}

/// For text a 60x16 screen cannot hold beside the rest.
pub(super) fn says_tall(door: &RoomDoor, sentences: &[&str]) {
    says_at(door, &SIZES[1..], sentences);
}

fn says_at(door: &RoomDoor, sizes: &[(u16, u16)], sentences: &[&str]) {
    for (width, height) in sizes.iter().copied() {
        let shown = text(door, width, height);
        for sentence in sentences {
            assert!(
                shown.contains(sentence),
                "{width}x{height} lacks {sentence:?}:\n{shown}"
            );
        }
    }
}

pub(super) fn silent(door: &RoomDoor, words: &[&str]) {
    for (width, height) in SIZES {
        let shown = text(door, width, height);
        for word in words {
            assert!(
                !shown.contains(word),
                "{width}x{height} says {word:?}:\n{shown}"
            );
        }
    }
}

pub(super) fn wire(frames: &[ClientFrame]) -> serde_json::Value {
    serde_json::to_value(frames).expect("frames encode")
}

pub(super) fn act(action: RoomAction) -> ClientFrame {
    ClientFrame::RoomAct { action }
}

fn three_items() -> Vec<ItemView> {
    vec![
        taken(item(1, "#4f2a", "dev", "Add --retries to fetch"), 1),
        taken(item(2, "#b310", "test", "Test --retries 0, 1 and 3"), 2),
        item(3, "#09cc", "docs", "Document --retries"),
    ]
}

#[test]
fn the_work_line_names_each_item_and_the_block_has_no_take_key() {
    let mut door = door_of(room(1, three_items()));
    says(
        &door,
        &["Work #4f2a dev taken, #b310 test taken, #09cc docs open"],
    );
    door.on_key(RoomCmd::Work);
    says_tall(
        &door,
        &[
            "WORK ITEMS",
            "#4f2a dev taken by dev (you) \"Add --retries to fetch\"",
            "#b310 test taken by test \"Test --retries 0, 1 and 3\"",
            "#09cc docs open \"Document --retries\"",
        ],
    );
    silent(&door, &["Take", "take this"]);
    // Folding it again leaves the one line.
    door.on_key(RoomCmd::Close);
    says(&door, &["Work #4f2a dev taken"]);
}

#[test]
fn a_room_without_items_shows_no_work_and_w_does_nothing() {
    let mut old = room(1, Vec::new());
    old.version = 3;
    let mut door = door_of(old);
    let before = text(&door, 80, 24);
    assert!(door.on_key(RoomCmd::Work).is_empty());
    assert!(door.on_key(RoomCmd::PostItem).is_empty());
    assert_eq!(
        text(&door, 80, 24),
        before,
        "the screen is as it always was"
    );
    silent(&door, &["Work", "Post item", "WORK ITEMS"]);
}

#[test]
fn only_the_creator_or_the_mediator_posts_items_and_a_title_stops_at_100_bytes() {
    let mut other = door_of(room(3, Vec::new()));
    other.on_key(RoomCmd::PostItem);
    assert!(other.item_form.is_none());
    says(&other, &["Only the creator or the mediator posts items."]);

    let mut door = door_of(room(1, Vec::new()));
    says(&door, &["[p] Post item"]);
    door.on_key(RoomCmd::PostItem);
    assert!(door.pane() == Some(RoomPane::Form));
    says_tall(
        &door,
        &[
            "Post item",
            "This room has: dev, test, docs.",
            "0 of 100 bytes",
            "You can post items because you are the creator.",
        ],
    );
    for c in "x".repeat(130).chars() {
        door.on_key(RoomCmd::Char(c));
    }
    assert_eq!(door.item_form.as_ref().unwrap().title.len(), 100);
    // The title is the second field; the domain is typed in the first.
    door.on_key(RoomCmd::NextField);
    for _ in 0..4 {
        door.on_key(RoomCmd::Backspace);
    }
    for c in "docs".chars() {
        door.on_key(RoomCmd::Char(c));
    }
    door.on_key(RoomCmd::NextField);
    door.item_form.as_mut().unwrap().title = "Document --retries".to_owned();
    let sent = door.on_key(RoomCmd::Submit);
    assert_eq!(
        wire(&sent),
        wire(&[act(RoomAction::PostItems {
            items: vec![NewItem {
                domain: "docs".to_owned(),
                title: "Document --retries".to_owned()
            }]
        })])
    );
    // The host refuses: what was typed stays and the reason is read.
    door.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::Refused {
            reason: RoomRefusal::TitleTooLong,
        },
    });
    assert_eq!(door.item_form.as_ref().unwrap().title, "Document --retries");
    says_tall(&door, &[RoomRefusal::TitleTooLong.words()]);
    // A view closes the form.
    door.on_key(RoomCmd::Submit);
    show(&mut door, room(1, three_items()));
    door.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::View {
            view: Box::new(room(1, three_items())),
        },
    });
    assert!(door.item_form.is_none());
}

#[test]
fn an_empty_title_sends_nothing() {
    let mut door = door_of(room(1, Vec::new()));
    door.on_key(RoomCmd::PostItem);
    assert!(door.on_key(RoomCmd::Submit).is_empty());
    says_tall(&door, &["An item needs a domain and a title."]);
}

#[test]
fn release_asks_first_a_held_key_confirms_nothing_and_only_the_holder_has_it() {
    let clock = Arc::new(MockClock::at_wall_ms(0));
    let mut door = door_at(room(1, three_items()), clock.clone());
    door.on_key(RoomCmd::Work);
    says(&door, &["[R] Release"]);
    assert!(
        door.on_key(RoomCmd::Release).is_empty(),
        "the first press asks"
    );
    says_tall(
        &door,
        &["Release #4f2a? It is open again for any agent of its domain."],
    );
    assert!(
        door.on_key(RoomCmd::Release).is_empty(),
        "a held key is not a confirmation"
    );
    clock.advance(Duration::from_millis(600));
    let sent = door.on_key(RoomCmd::Release);
    assert_eq!(
        wire(&sent),
        wire(&[act(RoomAction::Release { item: hash(1) })])
    );

    // An item another member holds, and one nobody holds, have no Release.
    let mut door = door_of(room(1, three_items()));
    door.on_key(RoomCmd::Work);
    door.on_key(RoomCmd::Down);
    silent(&door, &["[R] Release"]);
    assert!(door.on_key(RoomCmd::Release).is_empty());
    says_tall(&door, &["Nothing to release here."]);
    // A watcher has none either.
    let mut watcher = door_of(room(1, three_items()));
    watcher.set_writer(false);
    watcher.on_key(RoomCmd::Work);
    silent(&watcher, &["[R] Release"]);
}

#[test]
fn esc_takes_back_an_armed_release_before_it_folds_anything() {
    let clock = Arc::new(MockClock::at_wall_ms(0));
    let mut door = door_at(room(1, three_items()), clock.clone());
    door.on_key(RoomCmd::Work);
    door.on_key(RoomCmd::Release);
    door.on_key(RoomCmd::Close);
    assert!(door.work_open, "the first Esc only took the question back");
    clock.advance(Duration::from_millis(600));
    assert!(
        door.on_key(RoomCmd::Release).is_empty(),
        "it asks again, sends nothing"
    );
}

#[test]
fn a_mediator_is_named_for_the_room_or_for_one_item() {
    let mut door = door_of(room(1, three_items()));
    // From the members block: the room.
    door.on_key(RoomCmd::Members);
    door.on_key(RoomCmd::Down);
    let sent = door.on_key(RoomCmd::Mediator);
    assert_eq!(
        wire(&sent),
        wire(&[act(RoomAction::Mediator {
            member: peer(2),
            item: None
        })])
    );
    // From the Work block: pick the item, then the member.
    let mut door = door_of(room(1, three_items()));
    door.on_key(RoomCmd::Work);
    door.on_key(RoomCmd::Down);
    assert!(door.on_key(RoomCmd::Mediator).is_empty());
    says_tall(
        &door,
        &["Select the member who mediates #b310 and press M."],
    );
    door.on_key(RoomCmd::Down);
    door.on_key(RoomCmd::Down);
    let sent = door.on_key(RoomCmd::Mediator);
    assert_eq!(
        wire(&sent),
        wire(&[act(RoomAction::Mediator {
            member: peer(3),
            item: Some(hash(2))
        })])
    );
    // Only the creator names one.
    let mut member = door_of(room(2, three_items()));
    member.on_key(RoomCmd::Members);
    assert!(member.on_key(RoomCmd::Mediator).is_empty());
    says_tall(&member, &["Only the creator names a mediator."]);
}

#[test]
fn a_refused_take_is_told_to_the_one_whose_agent_took_and_to_nobody_else() {
    let mut view = room(3, vec![taken(item(2, "#b310", "test", "Test"), 2)]);
    view.voids = vec![VoidView {
        entry: hash(40),
        kind: EntryKind::Take,
        author: peer(3),
        why: VoidWhy::NotAMember,
        by: None,
        agent_name: None,
        operator_label: None,
        item: Some(hash(2)),
    }];
    let door = door_of(view.clone());
    says_tall(
        &door,
        &["Your agent's take of #b310 was refused. #b310 is held by test (Mina)."],
    );
    let mut other = view;
    other.you = peer(1);
    let door = door_of(other);
    silent(&door, &["was refused"]);
}

#[test]
fn enter_on_an_item_goes_to_its_latest_contribution_or_says_there_is_none() {
    let mut view = room(1, three_items());
    view.contributions = vec![ContributionView {
        entry: hash(50),
        at_ms: 1_766_664_000_000,
        label: "C19ae".to_owned(),
        item: hash(2),
        item_label: "#b310".to_owned(),
        author: peer(2),
        summary: "Test report".to_owned(),
        size: 18 * 1024,
        product: Product::Report,
        body: BodyState::NotFetched,
        later: false,
        conflicting: false,
        earlier: false,
    }];
    let mut door = door_of(view);
    door.on_key(RoomCmd::Work);
    door.on_key(RoomCmd::Submit);
    says_tall(&door, &["#4f2a has no contribution yet."]);
    door.on_key(RoomCmd::Down);
    door.on_key(RoomCmd::Submit);
    assert!(!door.work_open);
    says_tall(
        &door,
        &["> 12:00 test (Mina) contributed to #b310 (report)"],
    );
}
