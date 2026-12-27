use super::*;

fn pair(peer: &str) -> PairFact {
    PairFact {
        peer: peer.to_owned(),
        label: format!("{peer}-host"),
    }
}

fn status(peer: &str, word: RemoteWord) -> StatusFact {
    StatusFact {
        peer: peer.to_owned(),
        incarnation: Some(1),
        word,
        reason: Some("permission".to_owned()),
        stale: false,
        spend: None,
    }
}

fn ask(peer: &str, ask: &str, since: i64) -> AskFact {
    AskFact {
        peer: peer.to_owned(),
        ask: ask.to_owned(),
        since: Some(since),
        generation: 1,
    }
}

fn offer(peer: &str, offer: &str, since: i64) -> OfferFact {
    OfferFact {
        peer: peer.to_owned(),
        request_id: format!("req-{offer}"),
        offer_id: offer.to_owned(),
        since: Some(since),
        generation: 1,
    }
}

fn event(watermark: u64, facts: SourceFacts) -> ScopedRosterEvent {
    ScopedRosterEvent { watermark, facts }
}

fn child(label: &str, state: ChildState, since: Option<i64>) -> ChildFact {
    ChildFact {
        agent_id: AgentId::new(),
        label: label.to_owned(),
        state,
        spend: None,
        waiting_since: since,
        attempt: Some("1".to_owned()),
        generation: 1,
    }
}

#[test]
fn a_blocked_status_alone_is_waiting_with_no_target_and_never_needs_you() {
    let mut roster = RosterProjection::new();
    roster.apply(event(1, SourceFacts::Pairs(vec![pair("p1")])));
    roster.apply(event(
        1,
        SourceFacts::Status(vec![status("p1", RemoteWord::Blocked)]),
    ));
    let view = roster.view(1, 1);
    let row = &view.rows.as_ref().expect("rows")[0];
    assert_eq!(
        (row.group, row.status.as_str()),
        (RosterGroup::Waiting, "blocked")
    );
    assert!(row.targets.is_empty(), "nothing to act on");
    assert_eq!(view.tally.needs_you, 0);
    assert_eq!(roster.next_target(None), None, "nothing to jump to");
}

#[test]
fn an_agent_with_two_asks_and_a_real_offer_counts_once_and_the_jump_visits_all_three() {
    let mut roster = RosterProjection::new();
    roster.apply(event(1, SourceFacts::Pairs(vec![pair("p1")])));
    roster.apply(event(
        1,
        SourceFacts::Asks(vec![ask("p1", "a2", 20), ask("p1", "a1", 10)]),
    ));
    roster.apply(event(1, SourceFacts::Offers(vec![offer("p1", "o1", 30)])));
    let view = roster.view(1, 1);
    assert_eq!(view.tally.needs_you, 1, "one agent, one count");
    let order: Vec<&str> = view
        .targets
        .as_ref()
        .expect("targets")
        .iter()
        .map(|target| target.key.0.as_str())
        .collect();
    assert_eq!(
        order,
        ["ask|p1|a1", "ask|p1|a2", "offer|req-o1|o1"],
        "oldest wait first"
    );
    let first = roster.next_target(None).cloned().expect("first");
    let second = roster.next_target(Some(&first)).cloned().expect("second");
    let third = roster.next_target(Some(&second)).cloned().expect("third");
    let wrapped = roster.next_target(Some(&third)).cloned().expect("wrapped");
    assert_eq!(
        (first.0.as_str(), second.0.as_str(), third.0.as_str()),
        ("ask|p1|a1", "ask|p1|a2", "offer|req-o1|o1")
    );
    assert_eq!(wrapped, first);
}

#[test]
fn settling_one_target_leaves_the_others_and_the_row_keeps_asking() {
    let mut roster = RosterProjection::new();
    roster.apply(event(1, SourceFacts::Pairs(vec![pair("p1")])));
    roster.apply(event(
        1,
        SourceFacts::Asks(vec![ask("p1", "a1", 10), ask("p1", "a2", 20)]),
    ));
    roster.apply(event(2, SourceFacts::Asks(vec![ask("p1", "a2", 20)])));
    let view = roster.view(1, 2);
    assert_eq!(view.tally.needs_you, 1);
    assert_eq!(view.targets.expect("targets").len(), 1);
    roster.apply(event(3, SourceFacts::Asks(Vec::new())));
    assert_eq!(roster.tally().needs_you, 0);
}

#[test]
fn a_reset_replaces_only_its_own_source_and_an_old_event_changes_nothing() {
    let mut roster = RosterProjection::new();
    roster.apply(event(5, SourceFacts::Pairs(vec![pair("p1")])));
    roster.apply(event(5, SourceFacts::Asks(vec![ask("p1", "a1", 10)])));
    roster.apply(event(1, SourceFacts::Offers(vec![offer("p1", "o1", 30)])));
    // The offers source resets to nothing: the ask stays.
    assert_eq!(
        roster.apply(event(2, SourceFacts::Offers(Vec::new()))),
        RosterChange::Changed
    );
    assert_eq!(roster.view(1, 1).targets.expect("targets").len(), 1);
    // An event below the source's watermark is dropped.
    assert_eq!(
        roster.apply(event(1, SourceFacts::Offers(vec![offer("p1", "o2", 40)]))),
        RosterChange::Old
    );
    assert_eq!(roster.view(1, 1).targets.expect("targets").len(), 1);
}

#[test]
fn the_same_ask_after_a_reset_changes_nothing_so_nothing_is_announced_twice() {
    let mut roster = RosterProjection::new();
    roster.apply(event(1, SourceFacts::Pairs(vec![pair("p1")])));
    roster.apply(event(1, SourceFacts::Asks(vec![ask("p1", "a1", 10)])));
    assert_eq!(
        roster.apply(event(2, SourceFacts::Asks(vec![ask("p1", "a1", 10)]))),
        RosterChange::Unchanged
    );
}

#[test]
fn a_revoked_pairing_takes_its_row_and_every_target_with_it_but_not_others() {
    let mut roster = RosterProjection::new();
    roster.apply(event(1, SourceFacts::Pairs(vec![pair("p1"), pair("p2")])));
    roster.apply(event(
        1,
        SourceFacts::Asks(vec![ask("p1", "a1", 10), ask("p2", "b1", 11)]),
    ));
    roster.apply(event(2, SourceFacts::Pairs(vec![pair("p2")])));
    let view = roster.view(1, 2);
    let targets = view.targets.expect("targets");
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].key.0, "ask|p2|b1");
    assert_eq!(view.tally.total, 1);
}

#[test]
fn a_stale_report_is_history_and_asks_for_nothing() {
    let mut roster = RosterProjection::new();
    roster.apply(event(1, SourceFacts::Pairs(vec![pair("p1")])));
    let mut fact = status("p1", RemoteWord::Blocked);
    fact.stale = true;
    roster.apply(event(1, SourceFacts::Status(vec![fact])));
    let view = roster.view(1, 1);
    let row = &view.rows.as_ref().expect("rows")[0];
    assert!(row.stale);
    assert_eq!(row.group, RosterGroup::Finished);
}

#[test]
fn local_children_group_by_who_must_act_and_a_settled_failure_stops_asking() {
    let mut roster = RosterProjection::new();
    let asking = child("asks", ChildState::Asking, Some(5));
    let failed = child("failed", ChildState::Failed { settled: false }, Some(9));
    let settled = child("settled", ChildState::Failed { settled: true }, None);
    roster.apply(event(
        1,
        SourceFacts::Children(vec![
            child("working", ChildState::Working, None),
            settled.clone(),
            failed.clone(),
            asking.clone(),
            child("other", ChildState::WaitingOther, Some(1)),
        ]),
    ));
    let view = roster.view(1, 1);
    let labels: Vec<&str> = view
        .rows
        .as_ref()
        .expect("rows")
        .iter()
        .map(|row| row.label.as_str())
        .collect();
    assert_eq!(labels, ["asks", "failed", "other", "working", "settled"]);
    assert_eq!(view.tally.needs_you, 2);
    let failure = &view.targets.as_ref().expect("targets")[1];
    assert_eq!(
        failure.target,
        TargetRef::Child {
            agent_id: failed.agent_id,
            attempt: Some("1".to_owned())
        }
    );
}

#[test]
fn the_roster_is_bounded_for_a_writer_but_counts_every_agent() {
    let mut roster = RosterProjection::new();
    let many: Vec<ChildFact> = (0..MAX_ROWS + 5)
        .map(|n| child(&format!("c{n}"), ChildState::Working, None))
        .collect();
    roster.apply(event(1, SourceFacts::Children(many)));
    let view = roster.view(1, 1);
    assert_eq!(view.rows.as_ref().expect("rows").len(), MAX_ROWS);
    assert_eq!((view.omitted, view.tally.total), (5, MAX_ROWS + 5));
    let mirror = view.for_mirror();
    assert!(mirror.rows.is_none() && mirror.targets.is_none());
    assert_eq!(mirror.tally.total, MAX_ROWS + 5);
}
