//! The offer table's rules, driven through its public operations.

use super::*;

fn tool() -> Subject {
    Subject::Tool {
        fp: InvocationFingerprint([7; 32]),
        risk: ToolRisk::Standard,
    }
}

fn question() -> Subject {
    Subject::Question {
        choices: vec![
            OfferChoice {
                id: "a".into(),
                label: "Alpha".into(),
            },
            OfferChoice {
                id: "b".into(),
                label: "Beta".into(),
            },
        ],
    }
}

#[test]
fn an_offer_is_answered_once_and_a_second_answer_finds_nothing() {
    let (mut table, link) = (OfferTable::new(), LinkId::random());
    let offer = table.offer(link, "r1", tool()).unwrap();
    let first = table
        .consume(&link, "r1", &offer, Decision::AllowOnce)
        .unwrap();
    assert_eq!(first.request, "r1");
    assert!(first.fence_live());
    assert_eq!(
        table
            .consume(&link, "r1", &offer, Decision::AllowOnce)
            .unwrap_err(),
        OfferRefusal::Unknown
    );
    assert_eq!(table.open_for(&link), 0);
}

#[test]
fn an_answer_for_another_holder_or_another_request_changes_nothing() {
    let (mut table, mine, theirs) = (OfferTable::new(), LinkId::random(), LinkId::random());
    let offer = table.offer(mine, "r1", tool()).unwrap();
    assert_eq!(
        table
            .consume(&theirs, "r1", &offer, Decision::Deny)
            .unwrap_err(),
        OfferRefusal::Unknown
    );
    assert_eq!(
        table
            .consume(&mine, "r2", &offer, Decision::Deny)
            .unwrap_err(),
        OfferRefusal::OtherRequest
    );
    assert_eq!(
        table
            .consume(&mine, "r1", "nope", Decision::Deny)
            .unwrap_err(),
        OfferRefusal::Unknown
    );
    assert_eq!(table.open_for(&mine), 1, "the offer stands");
    assert!(table.consume(&mine, "r1", &offer, Decision::Deny).is_ok());
}

#[test]
fn a_question_resolves_only_its_offered_ids_and_a_call_only_allow_or_deny() {
    let (mut table, link) = (OfferTable::new(), LinkId::random());
    let asked = table.offer(link, "q1", question()).unwrap();
    for wrong in [
        Decision::AllowOnce,
        Decision::Deny,
        Decision::Choose("c".into()),
        Decision::Choose("A".into()),
        Decision::Choose(String::new()),
    ] {
        assert_eq!(
            table.consume(&link, "q1", &asked, wrong).unwrap_err(),
            OfferRefusal::NotOffered
        );
    }
    assert_eq!(
        table.open_for(&link),
        1,
        "a wrong answer does not use the offer up"
    );
    let chosen = table
        .consume(&link, "q1", &asked, Decision::Choose("b".into()))
        .unwrap();
    assert!(matches!(chosen.decision, Decision::Choose(ref id) if id == "b"));

    let called = table.offer(link, "r1", tool()).unwrap();
    assert_eq!(
        table
            .consume(&link, "r1", &called, Decision::Choose("a".into()))
            .unwrap_err(),
        OfferRefusal::NotOffered
    );
}

#[test]
fn a_request_is_offered_once_to_a_holder_and_a_holder_has_a_bound() {
    let (mut table, link, other) = (OfferTable::new(), LinkId::random(), LinkId::random());
    assert!(table.offer(link, "r1", tool()).is_some());
    assert!(table.offer(link, "r1", tool()).is_none(), "not twice");
    assert!(
        table.offer(other, "r1", tool()).is_some(),
        "but to each holder"
    );
    for n in 1..MAX_OPEN_PER_LINK {
        assert!(table.offer(link, &format!("x{n}"), tool()).is_some());
    }
    assert!(table.offer(link, "one-too-many", tool()).is_none());
    assert_eq!(
        table.open_for(&other),
        1,
        "another holder is not crowded out"
    );
}

#[test]
fn a_decided_request_closes_its_offers_and_a_grant_that_ends_fences_what_is_in_flight() {
    let (mut table, link, other) = (OfferTable::new(), LinkId::random(), LinkId::random());
    let a = table.offer(link, "r1", tool()).unwrap();
    let b = table.offer(other, "r1", tool()).unwrap();
    let kept = table.offer(link, "r2", tool()).unwrap();
    let mut closed = table.withdraw_request("r1");
    closed.sort_by_key(|(link, _)| *link);
    assert_eq!(closed.len(), 2);
    assert!(closed.contains(&(link, a.clone())) && closed.contains(&(other, b)));
    assert_eq!(
        table
            .consume(&link, "r1", &a, Decision::AllowOnce)
            .unwrap_err(),
        OfferRefusal::Unknown
    );

    // An answer taken just before the grant ended is fenced at its effect.
    let taken = table
        .consume(&link, "r2", &kept, Decision::AllowOnce)
        .unwrap();
    assert!(taken.fence_live());
    let again = table.offer(link, "r3", tool()).unwrap();
    table.close_link(&link);
    assert_eq!(
        table
            .consume(&link, "r3", &again, Decision::AllowOnce)
            .unwrap_err(),
        OfferRefusal::Unknown
    );
    assert_eq!(table.open_for(&link), 0);
}

#[test]
fn closing_a_link_clears_the_fence_of_an_answer_already_taken() {
    let (mut table, link) = (OfferTable::new(), LinkId::random());
    let offer = table.offer(link, "r1", tool()).unwrap();
    let kept = table.offer(link, "r2", tool()).unwrap();
    let taken = table
        .consume(&link, "r1", &offer, Decision::AllowOnce)
        .unwrap();
    assert!(taken.fence_live());
    // The answer is on its way to its effect when the grant ends: its fence is cleared too.
    table.close_link(&link);
    assert!(!taken.fence_live());
    assert_eq!(
        table
            .consume(&link, "r2", &kept, Decision::Deny)
            .unwrap_err(),
        OfferRefusal::Unknown
    );
}
