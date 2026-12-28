//! Story 28.6 unit 7: which items of a room wait for which operator, and that the roster says
//! it in the one order the plan fixes. The views are written by hand, field by field, the way
//! the room host projects them; the order is read back through the roster's own join.

use super::*;
use crate::adapters::shared_room::Attention;
use crate::adapters::shared_room::{
    Actor, BodyState, Budget, BundleView, CardInviter, CardShares, ChangedTerms, ConflictView,
    ContributionView, DecidedView, DeclaredLabels, DisagreementView, DiscussionView, EntryHash,
    FallbackMemberView, ItemStateView, ItemView, MemberSpendView, MemberView, Outcome, PhaseView,
    PostKind, PostView, Product, ReceivedState, RoomId, Standing, ViewAudience, WaitClass,
    WaitView,
};
use crate::domain::models::PeerId;
use crate::domain::models::roster::{
    PairFact, RosterChange, RosterProjection, RosterView, ScopedRosterEvent, SourceFacts, TargetRef,
};
use crate::domain::models::roster::{RoomMateState, RosterGroup};

fn peer(n: u8) -> PeerId {
    PeerId::from_public_key(&[n; 32]).unwrap()
}

fn hash(n: u8) -> EntryHash {
    EntryHash::parse(&format!("{n:02x}").repeat(32)).unwrap()
}

fn tokens(n: u64) -> Budget {
    Budget {
        tokens: Some(n),
        cost_micros: None,
    }
}

fn member(n: u8, creator: bool, state: MemberStateView) -> MemberView {
    MemberView {
        peer: peer(n),
        agent_name: format!("agent{n}"),
        domain: "dev".to_owned(),
        operator_label: format!("op{n}"),
        own_limit: tokens(1000),
        creator,
        coop: false,
        mediator: false,
        alias: None,
        state,
        introduced_by: (!creator).then(|| peer(1)),
    }
}

fn blank(you: u8, name: &str, members: Vec<MemberView>) -> RoomView {
    RoomView {
        room: RoomId::parse(&"ab".repeat(32)).unwrap(),
        you: peer(you),
        name: name.to_owned(),
        topic: String::new(),
        version: 8,
        budget: tokens(1_000_000),
        audience: ViewAudience::Writer,
        members,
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
        items: Vec::new(),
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

fn contribution(n: u8, item: u8) -> ContributionView {
    ContributionView {
        entry: hash(n),
        at_ms: 1,
        label: format!("C{n}"),
        item: hash(item),
        item_label: format!("#{item}"),
        author: peer(2),
        summary: String::new(),
        size: 1,
        product: Product::Patch,
        body: BodyState::Matches,
        later: false,
        conflicting: false,
        earlier: false,
    }
}

fn wait(n: u8, owner: u8, class: WaitClass, applied: bool) -> WaitView {
    WaitView {
        entry: hash(n),
        owner: peer(owner),
        id: format!("call-{n}"),
        class,
        applied,
    }
}

fn proposal(n: u8, item: Option<u8>) -> PostView {
    PostView {
        entry: hash(n),
        author: peer(3),
        agent_name: None,
        operator_label: None,
        actor: Actor::Agent,
        at_ms: 1,
        text: "close it".to_owned(),
        outcomes: Vec::new(),
        names: Vec::new(),
        reply_to: None,
        kind: PostKind::Proposal,
        item: item.map(hash),
    }
}

fn item_of(n: u8, opener: u8) -> ItemView {
    ItemView {
        entry: hash(n),
        label: format!("#{n}"),
        domain: "dev".to_owned(),
        title: "an item".to_owned(),
        state: ItemStateView::Open,
        holder: None,
        discussion: DiscussionView::Open,
        opener: peer(opener),
        mediator: peer(3),
    }
}

/// The creator's view (viewer 1) with every kind that a view can hold, one each.
fn full_room() -> RoomView {
    let mut view = blank(
        1,
        "docs room",
        vec![
            member(1, true, MemberStateView::Current),
            member(2, false, MemberStateView::Current),
            member(3, false, MemberStateView::Current),
            member(4, false, MemberStateView::Left),
        ],
    );
    view.may_decide = true;
    view.items = vec![item_of(50, 1)];
    view.contributions = vec![contribution(20, 50), contribution(21, 51)];
    view.bundles = vec![BundleView {
        entry: hash(30),
        revision: 2,
        author: peer(2),
        refs: Vec::new(),
        state: BundleStateView::Current,
        not_in: Vec::new(),
        undecided: Vec::new(),
    }];
    view.conflicts = vec![ConflictView {
        a: hash(20),
        b: hash(21),
        a_label: "C20".to_owned(),
        b_label: "C21".to_owned(),
        shared: vec!["src/a.rs".to_owned()],
        state: ConflictStateView::Undecided,
        decisions: Vec::new(),
    }];
    view.disagreements = vec![DisagreementView {
        item: hash(50),
        item_label: "#50".to_owned(),
        positions: Vec::new(),
        decisions: Vec::new(),
    }];
    view.approvals.deadlock_eligible = true;
    view.approvals.members = vec![FallbackMemberView {
        peer: peer(2),
        on: true,
    }];
    view.approvals.waits = vec![
        wait(60, 1, WaitClass::Ordinary, false),
        wait(61, 2, WaitClass::Ordinary, false),
    ];
    view.posts = vec![proposal(70, Some(50))];
    view
}

fn open_invite(n: u8) -> InviteCard {
    InviteCard {
        invite: hash(n),
        room: RoomId::parse(&"cd".repeat(32)).unwrap(),
        room_name: "other room".to_owned(),
        topic: String::new(),
        budget: tokens(1),
        inviter: CardInviter {
            peer: peer(9),
            alias: Some("Mina".to_owned()),
            declared: DeclaredLabels {
                agent_name: "a".to_owned(),
                domain: "d".to_owned(),
                operator_label: "o".to_owned(),
                unverified: true,
            },
        },
        roster: Vec::new(),
        shares: CardShares {
            agent_name: "a".to_owned(),
            domain: "d".to_owned(),
            operator_label: "o".to_owned(),
            tokens_measurable: true,
            money_measurable: false,
        },
        received_ms: 1,
        expires_ms: 2,
        state: ReceivedState::Open,
        blocked: None,
        has_terms: true,
        changed: ChangedTerms::default(),
    }
}

fn kinds(facts: &RoomRosterFacts) -> Vec<RoomTargetKind> {
    facts.items.iter().map(|item| item.kind).collect()
}

#[test]
fn the_creator_is_given_every_kind_the_view_holds_and_nothing_twice() {
    let facts = room_roster_facts(&full_room());
    assert_eq!(
        kinds(&facts),
        [
            RoomTargetKind::OwnApproval,
            RoomTargetKind::Bundle,
            RoomTargetKind::Conflict,
            RoomTargetKind::Disagreement,
            RoomTargetKind::Fallback,
            RoomTargetKind::CloseProposal,
        ]
    );
    // The own approval names the call by its id; every other item names its exact entry.
    assert_eq!(facts.items[0].entry, "call-60");
    assert_eq!(facts.items[1].entry, hash(30).to_hex());
    assert_eq!(
        facts.items[2].entry,
        format!("{}:{}", hash(20).to_hex(), hash(21).to_hex())
    );
    assert_eq!(facts.items[4].entry, hash(61).to_hex());
    assert!(facts.items.iter().all(|item| item.room_name == "docs room"));
}

#[test]
fn an_ordinary_member_is_given_its_own_approval_and_the_proposals_it_opened_and_no_decision() {
    let mut view = full_room();
    view.you = peer(2);
    view.may_decide = false;
    // Its own call waits; the item it opened has a proposal; the creator's calls are not its.
    view.approvals.waits = vec![
        wait(61, 2, WaitClass::Ordinary, false),
        wait(60, 1, WaitClass::Ordinary, false),
    ];
    view.items = vec![item_of(50, 2)];
    let facts = room_roster_facts(&view);
    assert_eq!(
        kinds(&facts),
        [RoomTargetKind::OwnApproval, RoomTargetKind::CloseProposal],
        "no bundle, conflict, disagreement or fallback for a member who may not decide"
    );
    assert_eq!(facts.items[0].entry, "call-61");
    // A proposal about someone else's item is not its to answer.
    view.items = vec![item_of(50, 1)];
    assert_eq!(
        kinds(&room_roster_facts(&view)),
        [RoomTargetKind::OwnApproval]
    );
}

#[test]
fn what_is_decided_replaced_answered_or_applied_waits_for_nobody() {
    let mut view = full_room();
    view.bundles[0].state = BundleStateView::Replaced {
        by: hash(31),
        revision: 3,
    };
    view.conflicts[0].state = ConflictStateView::Resolved { decision: hash(40) };
    view.disagreements[0].decisions = vec![DecidedView {
        entry: hash(41),
        decider: peer(1),
        creator: true,
        outcome: Outcome::KeepBoth,
        superseded_by: None,
    }];
    view.approvals.waits = vec![
        wait(60, 1, WaitClass::Ordinary, true),
        wait(61, 2, WaitClass::Ordinary, true),
    ];
    view.posts.push({
        let mut answer = proposal(71, None);
        answer.kind = PostKind::Answer;
        answer.reply_to = Some(hash(70));
        answer
    });
    assert!(room_roster_facts(&view).items.is_empty());
}

#[test]
fn a_protected_wait_and_a_member_who_did_not_opt_in_are_not_the_creators_to_answer() {
    let mut view = full_room();
    view.approvals.waits = vec![
        wait(61, 2, WaitClass::Elevated, false),
        wait(62, 3, WaitClass::Ordinary, false),
    ];
    assert!(
        !kinds(&room_roster_facts(&view)).contains(&RoomTargetKind::Fallback),
        "elevated stays on its own host; member 3 never turned the fallback on"
    );
    let mut view = full_room();
    view.approvals.deadlock_eligible = false;
    assert!(!kinds(&room_roster_facts(&view)).contains(&RoomTargetKind::Fallback));
}

#[test]
fn a_conflict_whose_contribution_the_view_does_not_list_waits_for_no_card_and_so_for_no_row() {
    let mut view = full_room();
    view.contributions.pop();
    assert!(!kinds(&room_roster_facts(&view)).contains(&RoomTargetKind::Conflict));
}

#[test]
fn only_current_members_other_than_the_viewer_are_room_mates() {
    let facts = room_roster_facts(&full_room());
    let mates: Vec<&str> = facts.mates.iter().map(|mate| mate.peer.as_str()).collect();
    assert_eq!(mates, [peer(2).as_str(), peer(3).as_str()]);
}

#[test]
fn what_a_member_wrote_cannot_pose_as_the_programs_words_or_stretch_a_row() {
    let mut view = full_room();
    view.name = format!("\u{1b}[2Jevil\nname {}", "x".repeat(200));
    let facts = room_roster_facts(&view);
    let name = &facts.items[0].room_name;
    assert!(name.chars().count() <= 40, "{name:?}");
    assert!(!name.chars().any(char::is_control), "{name:?}");
}

fn at(watermark: u64, facts: SourceFacts) -> ScopedRosterEvent {
    ScopedRosterEvent { watermark, facts }
}

fn viewed(facts: RoomRosterFacts, pairs: &[&str]) -> RosterView {
    let mut roster = RosterProjection::new();
    roster.apply(at(
        1,
        SourceFacts::Pairs(
            pairs
                .iter()
                .map(|peer| PairFact {
                    peer: (*peer).to_owned(),
                    label: (*peer).to_owned(),
                })
                .collect(),
        ),
    ));
    assert_eq!(
        roster.apply(at(1, SourceFacts::Rooms(facts))),
        RosterChange::Changed
    );
    roster.view(1, 1)
}

#[test]
fn the_roster_jumps_in_the_plans_order_whatever_order_the_facts_arrive_in() {
    let mut facts = room_roster_facts(&full_room());
    let mut answered = open_invite(81);
    answered.state = ReceivedState::Declined;
    let cards = [open_invite(80), answered];
    facts.items.extend(invite_facts(&cards));
    // Oldest first within a kind would be the 26.5 order: make the later kinds the older waits.
    for (age, item) in facts.items.iter_mut().rev().enumerate() {
        item.since = Some(i64::try_from(age).unwrap());
    }
    facts.items.reverse();
    let view = viewed(facts, &[]);
    let order: Vec<RoomTargetKind> = view
        .targets
        .as_ref()
        .unwrap()
        .iter()
        .map(|target| match &target.target {
            TargetRef::Room { kind, .. } => *kind,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        order,
        [
            RoomTargetKind::OwnApproval,
            RoomTargetKind::Bundle,
            RoomTargetKind::Conflict,
            RoomTargetKind::Disagreement,
            RoomTargetKind::Fallback,
            RoomTargetKind::CloseProposal,
            RoomTargetKind::Invite,
        ]
    );
    assert_eq!(
        view.tally.needs_you, 7,
        "each item is one row, counted once; an answered invite is none"
    );
    assert_eq!(view.rows.as_ref().unwrap().len(), 7);
}

#[test]
fn a_paired_member_keeps_its_one_row_and_says_in_room_and_an_introduced_member_gets_none() {
    let view = viewed(room_roster_facts(&full_room()), &[peer(2).as_str()]);
    let rows = view.rows.as_ref().unwrap();
    let paired: Vec<_> = rows.iter().filter(|row| row.remote).collect();
    assert_eq!(paired.len(), 1, "the one paired member has one row");
    assert_eq!(paired[0].in_room.as_deref(), Some("docs room"));
    // Member 3 is in the room but not paired: no row, whatever the room says.
    assert!(
        rows.iter().all(|row| !row.remote || row.in_room.is_some()),
        "no peer row without a pairing"
    );
    assert_eq!(
        rows.len(),
        6 + 1,
        "six room items and the one paired peer; the introduced member adds none"
    );
}

fn spend_row(n: u8, attention: Attention) -> MemberSpendView {
    MemberSpendView {
        peer: peer(n),
        tokens: None,
        cost_micros: None,
        limit: tokens(1_000),
        attention: vec![attention],
    }
}

#[test]
fn a_paired_member_shows_the_state_the_room_gives_it_and_the_pairing_report_does_not() {
    let mut view = full_room();
    view.items[0].holder = Some(peer(3));
    view.spend.members = vec![
        spend_row(2, Attention::WaitingOnApproval),
        spend_row(3, Attention::Working),
    ];
    let facts = room_roster_facts(&view);
    let view = viewed(facts, &[peer(2).as_str(), peer(3).as_str()]);
    let rows = view.rows.as_ref().unwrap();
    let row = |who: u8| {
        rows.iter()
            .find(|row| row.label == peer(who).as_str())
            .unwrap()
    };
    assert_eq!(row(2).group, RosterGroup::Waiting);
    assert_eq!(
        row(2).status,
        "in room: waiting on approval, operator not answering"
    );
    assert_eq!(row(3).group, RosterGroup::Working);
    assert_eq!(row(3).status, "in room: working on #50");
    assert_eq!(
        view.tally.needs_you, 6,
        "the room's word about another operator's agent never counts for this operator"
    );
}

#[test]
fn a_quiet_member_keeps_what_its_pairing_report_says() {
    let mut view = full_room();
    view.spend.members = vec![spend_row(2, Attention::Quiet)];
    let facts = room_roster_facts(&view);
    assert_eq!(facts.mates[0].state, RoomMateState::Quiet);
    let shown = viewed(facts, &[peer(2).as_str()]);
    let row = shown
        .rows
        .as_ref()
        .unwrap()
        .iter()
        .find(|row| row.remote)
        .unwrap();
    assert_eq!(row.status, "state not reported");
}

#[test]
fn a_mirror_is_sent_the_count_of_room_items_and_none_of_them() {
    let view = viewed(room_roster_facts(&full_room()), &[]);
    let mirror = view.for_mirror();
    assert_eq!(mirror.tally.needs_you, 6);
    assert!(mirror.rows.is_none() && mirror.targets.is_none());
}
