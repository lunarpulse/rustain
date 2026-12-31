//! Tests of the approval rules of the fold (Story 28.5, unit F1): the permission of each
//! membership, the waits, and what the waiting host recorded about them. They drive `fold` over
//! entries signed by `sign_entry` at version 7; nothing here builds a projection by hand.

use serde_json::Value;

use super::authority_tests::Feed;
use super::fold::{EntryStatus, Projection, VerifiedSet, Void, VoidReason, fold};
use super::item_tests::{by_agent, by_operator};
use super::object::{
    Actor, EntryHash, GenesisBody, MemberDescriptor, UnsignedAcceptance, UnsignedEntry,
    VerifiedEntry, sign_acceptance, sign_entry, verify_entry,
};
use super::object_approval::{
    ApprovalClearBody, ApprovalWaitBody, FallbackAppliedBody, FallbackOutcome,
    FallbackPermissionBody, WaitClass,
};
use super::profile::{Kind, Profile};
use super::tests::{invite_body, join_body, signer, tokens};
use crate::adapters::rap::AgentSigner;
use crate::domain::models::PeerId;

pub(super) const V7: u16 = 7;

fn descriptor(operator: &str, domain: &str) -> MemberDescriptor {
    MemberDescriptor {
        agent_name: format!("{operator}-agent"),
        domain: domain.to_owned(),
        operator_label: operator.to_owned(),
        home_relay: None,
        own_limit: tokens(5_000),
        supported_versions: vec![1, 2, 3, 4, 5, 6, 7],
    }
}

/// A room of version 7. Kira (dev) creates it; Mina (test) and Joon (docs) are admitted.
pub(super) struct World7 {
    pub genesis: VerifiedEntry,
    pub kira: Feed,
    pub mina: Feed,
    pub joon: Feed,
    /// The invites and joins that admitted the two, in the order they were written.
    pub base: Vec<VerifiedEntry>,
}

impl World7 {
    pub(super) fn new() -> Self {
        Self::at(V7)
    }

    /// The same room at another version, for a rule that differs between them.
    pub(super) fn at(version: u16) -> Self {
        Self::named(version, "Mina")
    }

    /// A room of `version` whose second member declares `mina_label` as its operator label.
    pub(super) fn named(version: u16, mina_label: &str) -> Self {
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
                v: version,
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
                version,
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
        let mina = admit(signer(2), mina_label, "test");
        let joon = admit(signer(3), "Joon", "docs");
        Self {
            genesis,
            kira,
            mina,
            joon,
            base,
        }
    }

    pub(super) fn project(&self, entries: &[&VerifiedEntry]) -> Projection {
        let profile = Profile::for_genesis(V7).expect("version 7 is served for this test");
        let mut set = VerifiedSet::new(&self.genesis).expect("a genesis opens a set");
        for entry in self.base.iter().chain(entries.iter().copied()) {
            set.insert(entry.clone()).expect("same room");
        }
        fold(&set, profile)
    }

    /// The room as `Kira` reads it, over the same entries.
    fn view(&self, entries: &[&VerifiedEntry]) -> super::view::RoomView {
        let profile = Profile::for_genesis(V7).expect("version 7 is served for this test");
        let mut set = VerifiedSet::new(&self.genesis).expect("a genesis opens a set");
        for entry in self.base.iter().chain(entries.iter().copied()) {
            set.insert(entry.clone()).expect("same room");
        }
        super::view::RoomView::project(
            &set,
            &fold(&set, profile),
            super::view::ViewAudience::Writer,
            &self.kira.peer(),
        )
    }
}

pub(super) fn permission(feed: &mut Feed, on: bool) -> VerifiedEntry {
    by_operator(
        feed,
        &[],
        Kind::FallbackPermission,
        FallbackPermissionBody { on }.to_value().expect("encodes"),
    )
}

pub(super) fn wait(feed: &mut Feed, id: &str, class: WaitClass) -> VerifiedEntry {
    by_agent(
        feed,
        &[],
        Kind::ApprovalWait,
        ApprovalWaitBody {
            id: id.to_owned(),
            class,
        }
        .to_value()
        .expect("encodes"),
    )
}

pub(super) fn clear(
    feed: &mut Feed,
    deps: &[&VerifiedEntry],
    wait: &VerifiedEntry,
) -> VerifiedEntry {
    by_agent(
        feed,
        deps,
        Kind::ApprovalClear,
        ApprovalClearBody { wait: wait.hash() }
            .to_value()
            .expect("encodes"),
    )
}

fn applied_body(wait: &VerifiedEntry, creator: &PeerId, outcome: FallbackOutcome) -> Value {
    FallbackAppliedBody {
        wait: wait.hash(),
        creator: creator.clone(),
        outcome,
        authority: None,
    }
    .to_value()
    .expect("encodes")
}

fn applied(
    feed: &mut Feed,
    wait: &VerifiedEntry,
    creator: &PeerId,
    outcome: FallbackOutcome,
) -> VerifiedEntry {
    by_agent(
        feed,
        &[],
        Kind::FallbackApplied,
        applied_body(wait, creator, outcome),
    )
}

fn status(projection: &Projection, entry: &VerifiedEntry) -> Option<EntryStatus> {
    projection.status(&entry.hash())
}

fn voided(reason: VoidReason, by: &VerifiedEntry) -> Option<EntryStatus> {
    Some(EntryStatus::Void(Void {
        reason,
        by: Some(by.hash()),
    }))
}

#[test]
fn the_fallback_is_off_until_a_member_turns_it_on_and_only_for_that_member() {
    let mut w = World7::new();
    let mina = w.mina.peer();
    let joon = w.joon.peer();
    let kira = w.kira.peer();
    assert!(!w.project(&[]).fallback_allowed(&mina));

    let on = permission(&mut w.mina, true);
    let projection = w.project(&[&on]);
    assert_eq!(status(&projection, &on), Some(EntryStatus::Valid));
    assert!(projection.fallback_allowed(&mina));
    assert!(!projection.fallback_allowed(&joon), "Joon never wrote one");
    assert!(!projection.fallback_allowed(&kira), "nor did the creator");

    let off = permission(&mut w.mina, false);
    let projection = w.project(&[&on, &off]);
    assert!(
        !projection.fallback_allowed(&mina),
        "the latest setting stands"
    );
    assert_eq!(projection.fallback_settings().len(), 1);
    assert_eq!(projection.fallback_settings()[0].entry, off.hash());
}

#[test]
fn a_permission_of_someone_who_is_no_member_counts_for_nobody() {
    let mut w = World7::new();
    let stranger = signer(9).identity().peer_id.clone();
    let on = permission(&mut w.mina, true);
    let projection = w.project(&[&on]);
    assert!(projection.fallback_allowed(&w.mina.peer()));
    assert!(!projection.fallback_allowed(&stranger));
}

#[test]
fn a_wait_names_one_occurrence_and_a_clear_ends_only_its_own() {
    let mut w = World7::new();
    let first = wait(&mut w.mina, "req-1", WaitClass::Ordinary);
    let second = wait(&mut w.mina, "req-1", WaitClass::Ordinary);
    let other = wait(&mut w.mina, "req-2", WaitClass::Elevated);
    assert_ne!(first.hash(), second.hash(), "one ID, two occurrences");
    let done = clear(&mut w.mina, &[], &first);
    let projection = w.project(&[&first, &second, &other, &done]);
    assert_eq!(status(&projection, &done), Some(EntryStatus::Valid));
    let cleared: Vec<(EntryHash, bool)> = projection
        .approval_waits()
        .iter()
        .map(|held| (held.entry, held.cleared))
        .collect();
    assert_eq!(
        cleared,
        vec![
            (first.hash(), true),
            (second.hash(), false),
            (other.hash(), false)
        ]
    );
    assert_eq!(projection.approval_waits()[2].class, WaitClass::Elevated);
    assert_eq!(projection.approval_waits()[0].owner, w.mina.peer());
}

#[test]
fn a_clear_or_an_applied_record_of_another_feed_names_no_wait_of_its_author() {
    let mut w = World7::new();
    let wait_entry = wait(&mut w.mina, "req-1", WaitClass::Ordinary);
    // Joon has seen the wait (it is in his causal past) and still cannot clear or answer it.
    let foreign_clear = clear(&mut w.joon, &[&wait_entry], &wait_entry);
    let kira = w.kira.peer();
    let foreign_applied = by_agent(
        &mut w.joon,
        &[&wait_entry],
        Kind::FallbackApplied,
        applied_body(&wait_entry, &kira, FallbackOutcome::AllowOnce),
    );
    let projection = w.project(&[&wait_entry, &foreign_clear, &foreign_applied]);
    assert_eq!(
        status(&projection, &foreign_clear),
        voided(VoidReason::UnknownWait, &wait_entry)
    );
    assert_eq!(
        status(&projection, &foreign_applied),
        voided(VoidReason::UnknownWait, &wait_entry)
    );
    let held = &projection.approval_waits()[0];
    assert!(!held.cleared);
    assert!(held.applied.is_none());
}

#[test]
fn a_clear_of_a_wait_that_does_not_exist_is_void() {
    let mut w = World7::new();
    let real = wait(&mut w.mina, "req-1", WaitClass::Ordinary);
    let missing = EntryHash::from_hash(super::object::Hash32::of(b"no such wait"));
    let stray = by_agent(
        &mut w.mina,
        &[],
        Kind::ApprovalClear,
        ApprovalClearBody { wait: missing }
            .to_value()
            .expect("encodes"),
    );
    let projection = w.project(&[&real, &stray]);
    assert_eq!(
        projection.status(&stray.hash()),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::UnknownWait,
            by: Some(missing)
        }))
    );
}

#[test]
fn the_first_applied_record_stands_and_keeps_its_creator_after_a_succession() {
    let mut w = World7::new();
    let kira = w.kira.peer();
    let mina = w.mina.peer();
    let on = permission(&mut w.mina, true);
    let held = wait(&mut w.mina, "req-1", WaitClass::Ordinary);
    let first = applied(&mut w.mina, &held, &kira, FallbackOutcome::AllowOnce);
    // A second record, even one that names another outcome and creator, changes nothing.
    let second = applied(&mut w.mina, &held, &mina, FallbackOutcome::Deny);
    let projection = w.project(&[&on, &held, &first, &second]);
    assert_eq!(status(&projection, &first), Some(EntryStatus::Valid));
    assert_eq!(
        status(&projection, &second),
        voided(VoidReason::AlreadyApplied, &first)
    );
    let found = &projection.approval_waits()[0];
    assert_eq!(found.applied, Some((kira, FallbackOutcome::AllowOnce)));
    assert_eq!(found.applied_entry, Some(first.hash()));
    // Applying does not clear the wait: the host clears it when its own call ends.
    assert!(!found.cleared);
}

/// The record of an answer is its waiting host's word alone, so it may not name someone who never
/// held the creator's authority, nor an answer its owner never allowed.
#[test]
fn an_applied_record_naming_no_creator_or_made_without_the_owners_permission_is_void() {
    let mut w = World7::new();
    let kira = w.kira.peer();
    let joon = w.joon.peer();
    let held = wait(&mut w.mina, "req-1", WaitClass::Ordinary);
    // No permission was ever written: the owner never allowed an answer.
    let unallowed = applied(&mut w.mina, &held, &kira, FallbackOutcome::AllowOnce);
    let projection = w.project(&[&held, &unallowed]);
    assert_eq!(
        status(&projection, &unallowed),
        voided(VoidReason::NotAuthority, &held)
    );

    let mut w = World7::new();
    let on = permission(&mut w.mina, true);
    let held = wait(&mut w.mina, "req-1", WaitClass::Ordinary);
    let wrong = applied(&mut w.mina, &held, &joon, FallbackOutcome::AllowOnce);
    let right = applied(&mut w.mina, &held, &kira, FallbackOutcome::AllowOnce);
    let projection = w.project(&[&on, &held, &wrong, &right]);
    assert_eq!(
        status(&projection, &wrong),
        voided(VoidReason::NotAuthority, &held),
        "Joon never held the creator's authority"
    );
    assert_eq!(status(&projection, &right), Some(EntryStatus::Valid));
}

#[test]
fn nothing_is_applied_to_a_wait_that_only_its_own_host_may_resolve() {
    for class in [WaitClass::Elevated, WaitClass::Consent] {
        let mut w = World7::new();
        let kira = w.kira.peer();
        let on = permission(&mut w.mina, true);
        let held = wait(&mut w.mina, "req", class);
        let record = applied(&mut w.mina, &held, &kira, FallbackOutcome::Deny);
        let projection = w.project(&[&on, &held, &record]);
        assert_eq!(
            status(&projection, &record),
            voided(VoidReason::NotAnswerable, &held),
            "{class:?}"
        );
        assert!(projection.approval_waits()[0].applied.is_none());
    }
}

#[test]
fn replaying_the_same_entries_in_any_order_gives_the_same_projection() {
    let mut w = World7::new();
    let kira = w.kira.peer();
    let on = permission(&mut w.mina, true);
    let held = wait(&mut w.mina, "req-1", WaitClass::Ordinary);
    let record = applied(&mut w.mina, &held, &kira, FallbackOutcome::AllowOnce);
    let done = clear(&mut w.mina, &[], &held);
    let forward = w.project(&[&on, &held, &record, &done]);
    let backward = w.project(&[&done, &record, &held, &on]);
    assert_eq!(forward, backward);
    // Inserting an entry twice is a repeat and changes nothing.
    let twice = w.project(&[&on, &held, &held, &record, &done, &on]);
    assert_eq!(forward, twice);
    assert!(forward.fallback_allowed(&w.mina.peer()));
}

#[test]
fn a_member_who_forked_its_feed_loses_what_it_wrote_from_the_fork() {
    let mut w = World7::new();
    let mina = w.mina.peer();
    let on = permission(&mut w.mina, true);
    // Two different entries in the slot after `on`.
    let branch = |id: &str| {
        w.mina
            .try_build(
                &[],
                Actor::Agent,
                Kind::ApprovalWait,
                ApprovalWaitBody {
                    id: id.to_owned(),
                    class: WaitClass::Ordinary,
                }
                .to_value()
                .expect("encodes"),
            )
            .expect("entry signs")
    };
    let (a, b) = (branch("a"), branch("b"));
    let projection = w.project(&[&on, &a, &b]);
    assert!(
        projection.fallback_allowed(&mina),
        "before the fork it stands"
    );
    assert!(
        projection.approval_waits().is_empty(),
        "no wait counts from the fork on"
    );
}

#[test]
fn a_view_lists_a_bounded_number_of_waits_of_one_member() {
    use super::view_approval::{ApprovalsView, MAX_WAITS_PER_MEMBER};
    let mut w = World7::new();
    let held: Vec<VerifiedEntry> = (0..MAX_WAITS_PER_MEMBER + 5)
        .map(|n| wait(&mut w.mina, &format!("req-{n}"), WaitClass::Ordinary))
        .collect();
    let all: Vec<&VerifiedEntry> = held.iter().collect();
    let projection = w.project(&all);
    assert_eq!(
        projection.approval_waits().len(),
        held.len(),
        "the record keeps them"
    );
    let view = ApprovalsView::of(&projection);
    assert_eq!(view.waits.len(), MAX_WAITS_PER_MEMBER);
    assert_eq!(view.waits[0].id, "req-0", "the oldest are the ones listed");
}

/// The room shows the creator's answer by name: who answered, for whom and the outcome, once,
/// and it stays after the wait is cleared. Nothing of the call is in it.
#[test]
fn the_room_view_names_the_creators_answer_and_keeps_it_after_the_clear() {
    use super::view::PostKind;
    let mut w = World7::new();
    let kira = w.kira.peer();
    let mina = w.mina.peer();
    let on = permission(&mut w.mina, true);
    let first = wait(&mut w.mina, "req-1", WaitClass::Ordinary);
    let second = wait(&mut w.mina, "req-2", WaitClass::Ordinary);
    let protected = wait(&mut w.mina, "req-3", WaitClass::Elevated);
    let allowed = applied(&mut w.mina, &first, &kira, FallbackOutcome::AllowOnce);
    let denied = applied(&mut w.mina, &second, &kira, FallbackOutcome::Deny);
    // Void records name nobody: a second answer, a protected wait, a creator who never was.
    let twice = applied(&mut w.mina, &first, &kira, FallbackOutcome::Deny);
    let elevated = applied(&mut w.mina, &protected, &kira, FallbackOutcome::AllowOnce);
    let stranger = applied(&mut w.mina, &second, &mina, FallbackOutcome::AllowOnce);
    let cleared = clear(&mut w.mina, &[], &first);
    let view = w.view(&[
        &on, &first, &second, &protected, &allowed, &denied, &twice, &elevated, &stranger, &cleared,
    ]);
    let lines: Vec<(&str, &str)> = view
        .posts
        .iter()
        .filter(|post| post.kind == PostKind::Fallback)
        .map(|post| {
            (
                post.text.as_str(),
                post.operator_label.as_deref().unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        lines,
        [
            (
                "Kira (creator) answered Mina-agent's approval for Mina: allowed once.",
                "Mina"
            ),
            (
                "Kira (creator) answered Mina-agent's approval for Mina: denied.",
                "Mina"
            ),
        ],
        "each valid answer once, in causal order, after the first wait was cleared"
    );
    assert!(
        view.approvals.waits.iter().all(|wait| wait.id != "req-1"),
        "the cleared wait is gone while its answer stays on the record"
    );
}

/// A name another host declared cannot pose as a role in the host's wording.
#[test]
fn a_declared_label_cannot_forge_a_tag_in_the_named_answer() {
    use super::view::PostKind;
    let mut w = World7::named(V7, "Mina (creator)");
    let kira = w.kira.peer();
    let on = permission(&mut w.mina, true);
    let held = wait(&mut w.mina, "req-1", WaitClass::Ordinary);
    let done = applied(&mut w.mina, &held, &kira, FallbackOutcome::Deny);
    let view = w.view(&[&on, &held, &done]);
    let post = view
        .posts
        .iter()
        .find(|post| post.kind == PostKind::Fallback)
        .expect("the answer is on the record");
    assert_eq!(
        post.text,
        "Kira (creator) answered Mina [creator]-agent's approval for Mina [creator]: denied."
    );
}

/// The words come from the membership that waited, not from an earlier one of the same agent.
#[test]
fn the_named_answer_uses_the_labels_of_the_membership_that_waited() {
    use super::view::PostKind;
    let mut w = World7::new();
    let kira = w.kira.peer();
    let leave = w.mina.leave(&[]);
    let who = signer(2);
    let terms = w.project(&[]).terms().0.clone();
    let invite = w
        .kira
        .push(&[&leave], Kind::Invite, invite_body(&who, &terms));
    let accepted = sign_acceptance(
        &who,
        V7,
        UnsignedAcceptance {
            invite: invite.hash(),
            terms_digest: terms.digest(),
            descriptor: descriptor("Minna", "test"),
        },
    )
    .expect("acceptance signs");
    let join = w.kira.push(&[], Kind::Join, join_body(&accepted));
    let mut again = Feed::member(who, &join);
    let on = permission(&mut again, true);
    let held = wait(&mut again, "req-1", WaitClass::Ordinary);
    let done = applied(&mut again, &held, &kira, FallbackOutcome::AllowOnce);
    let view = w.view(&[&leave, &invite, &join, &on, &held, &done]);
    let texts: Vec<&str> = view
        .posts
        .iter()
        .filter(|post| post.kind == PostKind::Fallback)
        .map(|post| post.text.as_str())
        .collect();
    assert_eq!(
        texts,
        ["Kira (creator) answered Minna-agent's approval for Minna: allowed once."]
    );
}

/// An answer names the creator its entry had in its causal past: not a successor it never saw,
/// and not a founder who had handed the authority over.
#[test]
fn an_applied_record_names_only_the_creator_of_its_own_causal_past() {
    use super::authority_tests::succession_body;
    let mut w = World7::new();
    let (kira, joon) = (w.kira.peer(), w.joon.peer());
    let on = permission(&mut w.mina, true);
    let seen_wait = wait(&mut w.mina, "req-1", WaitClass::Ordinary);
    let unseen_wait = wait(&mut w.mina, "req-2", WaitClass::Ordinary);
    let handed = w.kira.push(&[], Kind::Succession, succession_body(&joon));
    let applied_by =
        |w: &mut World7, held: &VerifiedEntry, who: &PeerId, deps: &[&VerifiedEntry]| {
            by_agent(
                &mut w.mina,
                deps,
                Kind::FallbackApplied,
                applied_body(held, who, FallbackOutcome::AllowOnce),
            )
        };
    // Before the handover is seen the founder is the creator; after it the successor is.
    let early = applied_by(&mut w, &seen_wait, &kira, &[]);
    let late_old = applied_by(&mut w, &unseen_wait, &kira, &[&handed]);
    let projection = w.project(&[&on, &seen_wait, &unseen_wait, &handed, &early, &late_old]);
    assert_eq!(status(&projection, &early), Some(EntryStatus::Valid));
    assert_eq!(
        status(&projection, &late_old),
        voided(VoidReason::NotAuthority, &unseen_wait)
    );
    let mut w = World7::new();
    let on = permission(&mut w.mina, true);
    let held = wait(&mut w.mina, "req-1", WaitClass::Ordinary);
    let handed = w.kira.push(&[], Kind::Succession, succession_body(&joon));
    let late_new = applied_by(&mut w, &held, &joon, &[&handed]);
    let projection = w.project(&[&on, &held, &handed, &late_new]);
    assert_eq!(status(&projection, &late_new), Some(EntryStatus::Valid));
}

/// A handover that arrives between the host's acceptance and the record's writing does not void
/// an answer whose evidence shows the creator's authority at acceptance; evidence that shows
/// none (a member who never held it) still voids.
#[test]
fn an_answer_carries_the_authority_it_was_accepted_under() {
    use super::authority_tests::succession_body;
    let mut w = World7::new();
    let (kira, joon, mina) = (w.kira.peer(), w.joon.peer(), w.mina.peer());
    let on = permission(&mut w.mina, true);
    let held = wait(&mut w.mina, "req-1", WaitClass::Ordinary);
    let other = wait(&mut w.mina, "req-2", WaitClass::Ordinary);
    let handed = w.kira.push(&[], Kind::Succession, succession_body(&joon));
    let genesis = w.genesis.hash();
    let with = |w: &mut World7, held: &VerifiedEntry, who: &PeerId, shown: EntryHash| {
        let body = FallbackAppliedBody {
            wait: held.hash(),
            creator: who.clone(),
            outcome: FallbackOutcome::AllowOnce,
            authority: Some(shown),
        };
        by_agent(
            &mut w.mina,
            &[&handed],
            Kind::FallbackApplied,
            body.to_value().expect("encodes"),
        )
    };
    let late = with(&mut w, &held, &kira, genesis);
    let projection = w.project(&[&on, &held, &other, &handed, &late]);
    assert_eq!(
        status(&projection, &late),
        Some(EntryStatus::Valid),
        "the founder's authority at acceptance is shown by the genesis"
    );
    let stranger = with(&mut w, &other, &mina, genesis);
    let projection = w.project(&[&on, &held, &other, &handed, &late, &stranger]);
    assert_eq!(
        status(&projection, &stranger),
        voided(VoidReason::NotAuthority, &other),
        "a creator that never held authority shows none"
    );
}

/// An old answer keeps the creator's labels of its own causal point when that creator is invited
/// again under other labels.
#[test]
fn an_answer_line_keeps_the_creators_labels_after_a_rejoin() {
    use super::authority_tests::succession_body;
    use super::view::PostKind;
    let mut w = World7::new();
    let (kira, joon) = (w.kira.peer(), w.joon.peer());
    let on = permission(&mut w.mina, true);
    let held = wait(&mut w.mina, "req-1", WaitClass::Ordinary);
    let done = applied(&mut w.mina, &held, &kira, FallbackOutcome::AllowOnce);
    let handed = w
        .kira
        .push(&[&done], Kind::Succession, succession_body(&joon));
    let who = signer(1);
    let terms = w.project(&[]).terms().0.clone();
    let invite = w
        .joon
        .push(&[&handed], Kind::Invite, invite_body(&who, &terms));
    let accepted = sign_acceptance(
        &who,
        V7,
        UnsignedAcceptance {
            invite: invite.hash(),
            terms_digest: terms.digest(),
            descriptor: descriptor("Kirra", "dev"),
        },
    )
    .expect("acceptance signs");
    let join = w.joon.push(&[], Kind::Join, join_body(&accepted));
    let entries = [&on, &held, &done, &handed, &invite, &join];
    let projection = w.project(&entries);
    assert_eq!(
        status(&projection, &join),
        Some(EntryStatus::Valid),
        "the rejoin stands"
    );
    let view = w.view(&entries);
    let texts: Vec<&str> = view
        .posts
        .iter()
        .filter(|post| post.kind == PostKind::Fallback)
        .map(|post| post.text.as_str())
        .collect();
    assert_eq!(
        texts,
        ["Kira (creator) answered Mina-agent's approval for Mina: allowed once."]
    );
}
