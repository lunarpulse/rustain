//! Tests of the decision rules of the fold (Story 28.4, unit D3): bundles, conflicts,
//! disagreements and what the creator and the co-operators decide about them. They drive `fold`
//! over entries signed by `sign_entry` at version 6; nothing here builds a projection by hand.

use serde_json::Value;

use super::authority_tests::Feed;
use super::decide::Rank;
use super::fold::{
    BundleState, ConflictOutcome, ConflictState, DecisionView, EntryStatus, ItemState, Projection,
    VerifiedSet, Void, VoidReason, fold,
};
use super::item_tests::{
    by_agent, by_operator, chat5, contribution, contribution_body, item_body, take_body,
};
use super::object::{
    Actor, EntryHash, GenesisBody, MemberDescriptor, UnsignedAcceptance, UnsignedEntry,
    VerifiedEntry, sign_acceptance, sign_entry, verify_entry,
};
use super::object_decide::{
    BundleAcceptBody, BundleBody, BundleRef, DecisionBody, Outcome, SendBackBody, Target,
};
use super::product::Product;
use super::profile::{Kind, Profile};
use super::tests::{invite_body, join_body, permutations, signer, tokens};
use crate::adapters::rap::AgentSigner;

const V6: u16 = 6;

fn descriptor(operator: &str, domain: &str) -> MemberDescriptor {
    MemberDescriptor {
        agent_name: format!("{operator}-agent"),
        domain: domain.to_owned(),
        operator_label: operator.to_owned(),
        home_relay: None,
        own_limit: tokens(5_000),
        supported_versions: vec![1, 2, 3, 4, 5, 6],
    }
}

/// A room of version 6. Kira (dev) creates it; Mina (test), Joon (docs) and Lena (test) are
/// admitted.
struct World6 {
    genesis: VerifiedEntry,
    kira: Feed,
    mina: Feed,
    joon: Feed,
    lena: Feed,
    base: Vec<VerifiedEntry>,
}

impl World6 {
    fn new() -> Self {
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
                v: V6,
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
                V6,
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

    fn project(&self, entries: &[&VerifiedEntry]) -> Projection {
        let profile = Profile::for_genesis(V6).expect("version 6 is served for this test");
        let mut set = VerifiedSet::new(&self.genesis).expect("a genesis opens a set");
        for entry in self.base.iter().chain(entries.iter().copied()) {
            set.insert(entry.clone()).expect("same room");
        }
        fold(&set, profile)
    }
}

fn status(projection: &Projection, entry: &VerifiedEntry) -> Option<EntryStatus> {
    projection.status(&entry.hash())
}

fn valid() -> Option<EntryStatus> {
    Some(EntryStatus::Valid)
}

fn voided(reason: VoidReason, by: Option<&VerifiedEntry>) -> Option<EntryStatus> {
    Some(EntryStatus::Void(Void {
        reason,
        by: by.map(VerifiedEntry::hash),
    }))
}

// ── bodies ───────────────────────────────────────────────────────────────────────────────────

fn bundle_body(
    lineage: Option<&VerifiedEntry>,
    revision: u32,
    refs: &[(&VerifiedEntry, &VerifiedEntry)],
) -> Value {
    let mut refs: Vec<BundleRef> = refs
        .iter()
        .map(|(item, found)| BundleRef {
            item: item.hash(),
            contribution: found.hash(),
        })
        .collect();
    refs.sort_by_key(|line| line.item);
    BundleBody {
        lineage: lineage.map(VerifiedEntry::hash),
        revision,
        refs,
    }
    .to_value()
    .expect("bundle body encodes")
}

fn accept_body(bundle: &VerifiedEntry) -> Value {
    BundleAcceptBody {
        bundle: bundle.hash(),
    }
    .to_value()
    .expect("accept body encodes")
}

fn send_back_body(bundle: &VerifiedEntry, items: &[&VerifiedEntry]) -> Value {
    let mut items: Vec<EntryHash> = items.iter().map(|item| item.hash()).collect();
    items.sort();
    SendBackBody {
        bundle: bundle.hash(),
        items,
        reason: "the test misses the empty case".to_owned(),
    }
    .to_value()
    .expect("send back body encodes")
}

fn conflict_target(a: &VerifiedEntry, b: &VerifiedEntry) -> Target {
    let (a, b) = (a.hash(), b.hash());
    Target::Conflict {
        a: a.min(b),
        b: a.max(b),
    }
}

fn decision_body(target: Target, outcome: Outcome) -> Value {
    DecisionBody { target, outcome }
        .to_value()
        .expect("decision body encodes")
}

/// An operator entry of `feed` whose hash is above (`above`) or below `other`'s, found by
/// varying the author's clock: a rule that picked by hash would pick the wrong one.
fn hashed(
    feed: &mut Feed,
    deps: &[&VerifiedEntry],
    kind: Kind,
    body: &Value,
    other: &VerifiedEntry,
    above: bool,
) -> VerifiedEntry {
    for at_ms in 100..600 {
        let entry = feed.build_at(at_ms, deps, kind, body.clone());
        if (entry.hash() > other.hash()) == above {
            feed.adopt(&entry);
            return entry;
        }
    }
    panic!("no clock gives the wanted order of hashes");
}

// ── the scene ────────────────────────────────────────────────────────────────────────────────

/// Two items of the `test` domain, held by Mina and Lena, each with a contribution that touches
/// `src/lib.rs` of one repository: a conflict.
struct Scene {
    w: World6,
    x: VerifiedEntry,
    y: VerifiedEntry,
    take_x: VerifiedEntry,
    take_y: VerifiedEntry,
    cx: VerifiedEntry,
    cy: VerifiedEntry,
}

impl Scene {
    fn new() -> Self {
        let mut w = World6::new();
        let x = by_operator(&mut w.kira, &[], Kind::Item, item_body("test", "Parser"));
        let y = by_operator(&mut w.kira, &[], Kind::Item, item_body("test", "Lexer"));
        let take_x = by_agent(&mut w.mina, &[&x], Kind::Take, take_body(&x));
        let take_y = by_agent(&mut w.lena, &[&y], Kind::Take, take_body(&y));
        let cx = by_agent(
            &mut w.mina,
            &[],
            Kind::Contribution,
            contribution_body(&contribution(&x, Product::Patch, "parser patch", None)),
        );
        let cy = by_agent(
            &mut w.lena,
            &[],
            Kind::Contribution,
            contribution_body(&contribution(&y, Product::Patch, "lexer patch", None)),
        );
        Self {
            w,
            x,
            y,
            take_x,
            take_y,
            cx,
            cy,
        }
    }

    /// The entries every test needs.
    fn base(&self) -> Vec<&VerifiedEntry> {
        vec![
            &self.x,
            &self.y,
            &self.take_x,
            &self.take_y,
            &self.cx,
            &self.cy,
        ]
    }

    fn project_with(&self, more: &[&VerifiedEntry]) -> Projection {
        let mut all = self.base();
        all.extend_from_slice(more);
        self.w.project(&all)
    }

    /// Joon's agent posts a bundle of both contributions.
    fn bundle(&mut self) -> VerifiedEntry {
        by_agent(
            &mut self.w.joon,
            &[&self.cx, &self.cy],
            Kind::Bundle,
            bundle_body(None, 1, &[(&self.x, &self.cx), (&self.y, &self.cy)]),
        )
    }
}

// ── bundles ──────────────────────────────────────────────────────────────────────────────────

#[test]
fn a_bundle_lists_live_contributions_of_their_items() {
    let mut s = Scene::new();
    let good = s.bundle();
    // A ref to something that is no contribution, and one whose item is not the item named.
    let missing = by_agent(
        &mut s.w.lena,
        &[&good],
        Kind::Bundle,
        bundle_body(None, 1, &[(&s.x, &s.take_x)]),
    );
    let wrong_item = by_agent(
        &mut s.w.lena,
        &[&good],
        Kind::Bundle,
        bundle_body(None, 1, &[(&s.x, &s.cy)]),
    );
    let projection = s.project_with(&[&good, &missing, &wrong_item]);

    assert_eq!(status(&projection, &good), valid());
    assert_eq!(
        status(&projection, &missing),
        voided(VoidReason::NotBundleRef, Some(&s.take_x))
    );
    assert_eq!(
        status(&projection, &wrong_item),
        voided(VoidReason::NotBundleRef, Some(&s.cy))
    );
    let [bundle] = projection.bundles() else {
        panic!("one bundle, got {:?}", projection.bundles());
    };
    assert_eq!(bundle.entry, good.hash());
    assert_eq!(bundle.lineage, good.hash());
    assert_eq!(bundle.revision, 1);
    assert_eq!(bundle.author, s.w.joon.peer());
    assert_eq!(bundle.refs.len(), 2);
    assert_eq!(bundle.state, BundleState::Current);
}

#[test]
fn a_ref_to_a_contribution_that_was_already_superseded_is_not_live() {
    let mut s = Scene::new();
    let fix = by_agent(
        &mut s.w.mina,
        &[],
        Kind::Contribution,
        contribution_body(&contribution(&s.x, Product::Patch, "better", Some(&s.cx))),
    );
    let stale = by_agent(
        &mut s.w.joon,
        &[&fix, &s.cy],
        Kind::Bundle,
        bundle_body(None, 1, &[(&s.x, &s.cx), (&s.y, &s.cy)]),
    );
    let fresh = by_agent(
        &mut s.w.joon,
        &[&fix, &s.cy],
        Kind::Bundle,
        bundle_body(None, 1, &[(&s.x, &fix), (&s.y, &s.cy)]),
    );
    let projection = s.project_with(&[&fix, &stale, &fresh]);

    assert_eq!(
        status(&projection, &stale),
        voided(VoidReason::NotBundleRef, Some(&s.cx))
    );
    assert_eq!(status(&projection, &fresh), valid());
}

#[test]
fn a_later_revision_replaces_the_earlier_one_and_never_the_other_way() {
    let mut s = Scene::new();
    let first = s.bundle();
    let second = by_agent(
        &mut s.w.joon,
        &[],
        Kind::Bundle,
        bundle_body(Some(&first), 2, &[(&s.x, &s.cx), (&s.y, &s.cy)]),
    );
    // Revision 2 again, after seeing it: not above what its author saw.
    let again = by_agent(
        &mut s.w.lena,
        &[&second],
        Kind::Bundle,
        bundle_body(Some(&first), 2, &[(&s.x, &s.cx)]),
    );
    // A revision of a lineage that names no bundle.
    let orphan = by_agent(
        &mut s.w.lena,
        &[],
        Kind::Bundle,
        bundle_body(Some(&s.x), 2, &[(&s.x, &s.cx)]),
    );
    let projection = s.project_with(&[&first, &second, &again, &orphan]);

    assert_eq!(status(&projection, &second), valid());
    assert_eq!(
        status(&projection, &again),
        voided(VoidReason::Replaced { by: second.hash() }, Some(&second))
    );
    assert_eq!(
        status(&projection, &orphan),
        voided(VoidReason::UnknownTarget, Some(&s.x))
    );
    let states: Vec<_> = projection
        .bundles()
        .iter()
        .map(|bundle| {
            (
                bundle.entry,
                bundle.lineage,
                bundle.revision,
                bundle.state.clone(),
            )
        })
        .collect();
    assert_eq!(
        states,
        vec![
            (
                first.hash(),
                first.hash(),
                1,
                BundleState::Replaced { by: second.hash() }
            ),
            (second.hash(), first.hash(), 2, BundleState::Current),
        ]
    );
}

#[test]
fn only_the_creator_and_a_co_operator_accept_a_bundle() {
    let mut s = Scene::new();
    let joon = s.w.joon.peer();
    let bundle = s.bundle();
    let by_member = by_operator(
        &mut s.w.mina,
        &[&bundle],
        Kind::BundleAccept,
        accept_body(&bundle),
    );
    let projection = s.project_with(&[&bundle, &by_member]);
    assert_eq!(
        status(&projection, &by_member),
        voided(VoidReason::NotDecider, None)
    );
    assert_eq!(projection.bundles()[0].state, BundleState::Current);
    assert!(!projection.may_decide(&s.w.mina.peer()));
    assert!(projection.may_decide(&s.w.kira.peer()));

    let appoint = s.w.kira.appoint(&[], &joon);
    let by_coop = by_operator(
        &mut s.w.joon,
        &[&appoint],
        Kind::BundleAccept,
        accept_body(&bundle),
    );
    let projection = s.project_with(&[&bundle, &by_member, &appoint, &by_coop]);
    assert_eq!(status(&projection, &by_coop), valid());
    assert_eq!(
        projection.bundles()[0].state,
        BundleState::Accepted { by: by_coop.hash() }
    );
    assert!(projection.may_decide(&joon));
}

#[test]
fn a_co_operator_decides_only_while_its_role_stands_in_the_decisions_own_past() {
    let mut s = Scene::new();
    let joon = s.w.joon.peer();
    let bundle = s.bundle();
    let appoint = s.w.kira.appoint(&[], &joon);
    let before = by_operator(
        &mut s.w.joon,
        &[&appoint],
        Kind::BundleAccept,
        accept_body(&bundle),
    );
    // The withdrawal that sees the acceptance: the acceptance was made while the role stood.
    let withdraw = s.w.kira.withdraw(&[&before], &joon);
    let after = by_operator(
        &mut s.w.joon,
        &[&withdraw],
        Kind::SendBack,
        send_back_body(&bundle, &[&s.x]),
    );
    let projection = s.project_with(&[&bundle, &appoint, &before, &withdraw, &after]);

    assert_eq!(status(&projection, &before), valid());
    assert_eq!(
        status(&projection, &after),
        voided(VoidReason::NotDecider, None)
    );
    assert_eq!(
        projection.bundles()[0].state,
        BundleState::Accepted { by: before.hash() }
    );
    assert_eq!(projection.send_backs(), 0);
    assert!(!projection.may_decide(&joon));
}

/// A co-operator's decision that is concurrent with the withdrawal of its role is void, in every
/// arrival order (AD-2802); the creator's own decision beside the withdrawal is not touched.
#[test]
fn a_co_operators_decision_beside_its_own_withdrawal_is_void() {
    let mut s = Scene::new();
    let joon = s.w.joon.peer();
    let bundle = s.bundle();
    let appoint = s.w.kira.appoint(&[], &joon);
    let withdraw = s.w.kira.withdraw(&[&bundle], &joon);
    let blind = by_operator(
        &mut s.w.joon,
        &[&appoint],
        Kind::BundleAccept,
        accept_body(&bundle),
    );
    let entries = [
        bundle.clone(),
        appoint.clone(),
        withdraw.clone(),
        blind.clone(),
    ];
    let baseline = s.project_with(&[&bundle, &appoint, &withdraw, &blind]);
    assert_eq!(
        status(&baseline, &blind),
        voided(VoidReason::CoopWithdrawn, Some(&withdraw))
    );
    assert_eq!(baseline.bundles()[0].state, BundleState::Current);
    for order in permutations(&entries) {
        let refs: Vec<&VerifiedEntry> = order.iter().collect();
        assert_eq!(s.project_with(&refs), baseline);
    }
}

#[test]
fn an_acceptance_of_a_replaced_revision_is_void_but_a_concurrent_one_stands() {
    let mut s = Scene::new();
    let first = s.bundle();
    let second = by_agent(
        &mut s.w.joon,
        &[],
        Kind::Bundle,
        bundle_body(Some(&first), 2, &[(&s.x, &s.cx), (&s.y, &s.cy)]),
    );
    let blind = by_operator(
        &mut s.w.kira,
        &[&first],
        Kind::BundleAccept,
        accept_body(&first),
    );
    let late = by_operator(
        &mut s.w.kira,
        &[&second],
        Kind::BundleAccept,
        accept_body(&first),
    );
    let projection = s.project_with(&[&first, &second, &blind, &late]);

    assert_eq!(status(&projection, &blind), valid());
    assert_eq!(
        status(&projection, &late),
        voided(VoidReason::Replaced { by: second.hash() }, Some(&second))
    );
    // Judged in its own past, the first acceptance stands (O-2): the feature is done on r1.
    assert_eq!(
        projection.bundles()[0].state,
        BundleState::Accepted { by: blind.hash() }
    );
    assert_eq!(projection.bundles()[1].state, BundleState::Current);
}

// ── send-back ────────────────────────────────────────────────────────────────────────────────

#[test]
fn a_send_back_returns_exactly_its_items_to_their_holder_and_keeps_every_contribution() {
    let mut s = Scene::new();
    let (mina, lena) = (s.w.mina.peer(), s.w.lena.peer());
    let bundle = s.bundle();
    let sent = by_operator(
        &mut s.w.kira,
        &[&bundle],
        Kind::SendBack,
        send_back_body(&bundle, &[&s.x]),
    );
    let projection = s.project_with(&[&bundle, &sent]);

    assert_eq!(status(&projection, &sent), valid());
    assert_eq!(
        projection.bundles()[0].state,
        BundleState::SentBack {
            by: sent.hash(),
            items: vec![s.x.hash()]
        }
    );
    assert_eq!(projection.send_backs(), 1);
    assert_eq!(
        projection.item(&s.x.hash()).expect("item").state,
        ItemState::Taken {
            holder: mina,
            take: s.take_x.hash()
        }
    );
    assert_eq!(
        projection.item(&s.y.hash()).expect("item").state,
        ItemState::Contributed {
            holder: lena,
            contribution: s.cy.hash()
        }
    );
    assert_eq!(projection.contributions().len(), 2, "no marker is removed");
    assert!(projection.contributions().iter().all(|found| found.live));
}

#[test]
fn only_a_contribution_made_after_the_send_back_gives_the_item_again() {
    let mut s = Scene::new();
    let mina = s.w.mina.peer();
    let bundle = s.bundle();
    let sent = by_operator(
        &mut s.w.kira,
        &[&bundle],
        Kind::SendBack,
        send_back_body(&bundle, &[&s.x]),
    );
    let fix = by_agent(
        &mut s.w.mina,
        &[&sent],
        Kind::Contribution,
        contribution_body(&contribution(&s.x, Product::Patch, "the fix", Some(&s.cx))),
    );
    let projection = s.project_with(&[&bundle, &sent, &fix]);
    assert_eq!(
        projection.item(&s.x.hash()).expect("item").state,
        ItemState::Contributed {
            holder: mina.clone(),
            contribution: fix.hash()
        }
    );

    // One written without the send-back in its past was not answered by it.
    let mut s = Scene::new();
    let bundle = s.bundle();
    let sent = by_operator(
        &mut s.w.kira,
        &[&bundle],
        Kind::SendBack,
        send_back_body(&bundle, &[&s.x]),
    );
    let concurrent = by_agent(
        &mut s.w.mina,
        &[],
        Kind::Contribution,
        contribution_body(&contribution(
            &s.x,
            Product::Patch,
            "meanwhile",
            Some(&s.cx),
        )),
    );
    let projection = s.project_with(&[&bundle, &sent, &concurrent]);
    assert_eq!(
        projection.item(&s.x.hash()).expect("item").state,
        ItemState::Contributed {
            holder: mina,
            contribution: concurrent.hash()
        }
    );
}

#[test]
fn a_send_back_names_items_the_bundle_lists_and_nothing_else() {
    let mut s = Scene::new();
    let z = by_operator(&mut s.w.kira, &[], Kind::Item, item_body("docs", "Guide"));
    let bundle = by_agent(
        &mut s.w.joon,
        &[&s.cx],
        Kind::Bundle,
        bundle_body(None, 1, &[(&s.x, &s.cx)]),
    );
    let stray = by_operator(
        &mut s.w.kira,
        &[&bundle],
        Kind::SendBack,
        send_back_body(&bundle, &[&z]),
    );
    let projection = s.project_with(&[&z, &bundle, &stray]);
    assert_eq!(
        status(&projection, &stray),
        voided(VoidReason::NotBundleRef, Some(&z))
    );
    assert_eq!(projection.send_backs(), 0);
}

// ── conflicts ────────────────────────────────────────────────────────────────────────────────

#[test]
fn two_contributions_of_different_items_that_share_a_path_conflict_from_their_markers() {
    let s = Scene::new();
    let projection = s.project_with(&[]);
    let [pair] = projection.conflicts() else {
        panic!("one conflict, got {:?}", projection.conflicts());
    };
    assert_eq!(
        (pair.a, pair.b),
        (s.cx.hash().min(s.cy.hash()), s.cx.hash().max(s.cy.hash()))
    );
    assert_eq!(pair.state, ConflictState::Undecided);
}

#[test]
fn the_same_item_disjoint_paths_and_other_repos_make_no_conflict() {
    let mut w = World6::new();
    let x = by_operator(&mut w.kira, &[], Kind::Item, item_body("test", "Parser"));
    let y = by_operator(&mut w.kira, &[], Kind::Item, item_body("test", "Lexer"));
    let take_x = by_agent(&mut w.mina, &[&x], Kind::Take, take_body(&x));
    let take_y = by_agent(&mut w.lena, &[&y], Kind::Take, take_body(&y));
    // Mina's two contributions of one item share a path.
    let first = by_agent(
        &mut w.mina,
        &[],
        Kind::Contribution,
        contribution_body(&contribution(&x, Product::Patch, "one", None)),
    );
    let second = by_agent(
        &mut w.mina,
        &[],
        Kind::Contribution,
        contribution_body(&contribution(&x, Product::Patch, "two", None)),
    );
    // Lena's touch another repository, another file, or nothing.
    let mut elsewhere = contribution(&y, Product::Patch, "other repo", None);
    elsewhere.repo = "b".repeat(40);
    let other_repo = by_agent(
        &mut w.lena,
        &[],
        Kind::Contribution,
        contribution_body(&elsewhere),
    );
    let mut disjoint = contribution(&y, Product::Patch, "other file", None);
    disjoint.touches = vec!["src/other.rs".to_owned()];
    let other_file = by_agent(
        &mut w.lena,
        &[],
        Kind::Contribution,
        contribution_body(&disjoint),
    );
    let mut quiet = contribution(&y, Product::Patch, "nothing touched", None);
    quiet.touches = Vec::new();
    let nothing = by_agent(
        &mut w.lena,
        &[],
        Kind::Contribution,
        contribution_body(&quiet),
    );
    let quiet_set = [
        &x,
        &y,
        &take_x,
        &take_y,
        &first,
        &second,
        &other_repo,
        &other_file,
        &nothing,
    ];
    let projection = w.project(&quiet_set);
    assert_eq!(projection.contributions().len(), 5, "all of them are valid");
    assert!(
        projection.conflicts().is_empty(),
        "{:?}",
        projection.conflicts()
    );

    // Control: a contribution of the other item that does touch the shared path pairs with both
    // of Mina's, once each.
    let control = by_agent(
        &mut w.lena,
        &[],
        Kind::Contribution,
        contribution_body(&contribution(&y, Product::Patch, "same file", None)),
    );
    let mut with_control = quiet_set.to_vec();
    with_control.push(&control);
    let projection = w.project(&with_control);
    assert_eq!(projection.conflicts().len(), 2);
    assert!(
        projection
            .conflicts()
            .iter()
            .all(|pair| [pair.a, pair.b].contains(&control.hash()))
    );
}

#[test]
fn a_position_conflicts_with_nothing() {
    let mut s = Scene::new();
    let joon = s.w.joon.peer();
    let named = by_operator(
        &mut s.w.kira,
        &[],
        Kind::Chat,
        chat5("what do you think?", &[&joon], None, Some(&s.x)),
    );
    let position = by_agent(
        &mut s.w.joon,
        &[&named],
        Kind::Contribution,
        contribution_body(&contribution(&s.x, Product::Position, "no", None)),
    );
    let projection = s.project_with(&[&named, &position]);
    assert_eq!(status(&projection, &position), valid());
    assert_eq!(projection.conflicts().len(), 1, "only the two patches");
}

#[test]
fn a_candidate_that_names_the_pair_decides_nothing_and_keeps_both_live() {
    let mut s = Scene::new();
    let mut resolves = vec![s.cx.hash(), s.cy.hash()];
    resolves.sort();
    let mut marker = contribution(&s.x, Product::Patch, "merge", None);
    marker.touches = vec!["src/merged.rs".to_owned()];
    marker.resolves = resolves;
    let candidate = by_agent(
        &mut s.w.mina,
        &[&s.cy],
        Kind::Contribution,
        contribution_body(&marker),
    );
    let projection = s.project_with(&[&candidate]);
    assert_eq!(status(&projection, &candidate), valid());
    let [pair] = projection.conflicts() else {
        panic!("one conflict, got {:?}", projection.conflicts());
    };
    assert_eq!(
        pair.state,
        ConflictState::Candidate {
            resolution: candidate.hash()
        }
    );
    assert!(
        projection
            .contributions()
            .iter()
            .filter(|found| found.entry != candidate.hash())
            .all(|found| found.live)
    );
}

#[test]
fn a_contribution_that_replaces_a_member_of_the_pair_withdraws_it() {
    let mut s = Scene::new();
    let mut moved = contribution(&s.x, Product::Patch, "moved away", Some(&s.cx));
    moved.touches = vec!["src/else.rs".to_owned()];
    let fix = by_agent(
        &mut s.w.mina,
        &[],
        Kind::Contribution,
        contribution_body(&moved),
    );
    let projection = s.project_with(&[&fix]);
    let [pair] = projection.conflicts() else {
        panic!("one conflict, got {:?}", projection.conflicts());
    };
    assert_eq!(pair.state, ConflictState::Withdrawn { by: fix.hash() });
}

fn accepted(entry: &VerifiedEntry) -> Outcome {
    Outcome::Accept {
        resolution: entry.hash(),
    }
}

/// The scene plus a candidate that resolves the pair.
fn with_candidate() -> (Scene, VerifiedEntry) {
    let mut s = Scene::new();
    let mut resolves = vec![s.cx.hash(), s.cy.hash()];
    resolves.sort();
    let mut marker = contribution(&s.x, Product::Patch, "merge", None);
    marker.touches = vec!["src/merged.rs".to_owned()];
    marker.resolves = resolves;
    let candidate = by_agent(
        &mut s.w.mina,
        &[&s.cy],
        Kind::Contribution,
        contribution_body(&marker),
    );
    (s, candidate)
}

#[test]
fn accept_needs_a_candidate_and_keep_both_does_not() {
    let (mut s, candidate) = with_candidate();
    let target = conflict_target(&s.cx, &s.cy);
    let keep = by_operator(
        &mut s.w.kira,
        &[&s.cx, &s.cy],
        Kind::Decision,
        decision_body(target, Outcome::KeepBoth),
    );
    let projection = s.project_with(&[&candidate, &keep]);
    assert_eq!(status(&projection, &keep), valid());
    assert_eq!(
        projection.conflicts()[0].state,
        ConflictState::Resolved {
            decision: keep.hash(),
            outcome: ConflictOutcome::KeepBoth
        }
    );
    let [decision] = projection.decisions() else {
        panic!("one decision, got {:?}", projection.decisions());
    };
    assert_eq!(decision.entry, keep.hash());
    assert_eq!(decision.target, target);
    assert_eq!(decision.decider, s.w.kira.peer());
    assert_eq!(decision.rank, Rank::Creator);
    assert_eq!(decision.superseded_by, None);

    let (mut s, candidate) = with_candidate();
    let none = by_operator(
        &mut s.w.kira,
        &[&s.cx, &s.cy],
        Kind::Decision,
        decision_body(target, accepted(&s.cx)),
    );
    let good = by_operator(
        &mut s.w.kira,
        &[&candidate],
        Kind::Decision,
        decision_body(target, accepted(&candidate)),
    );
    let projection = s.project_with(&[&candidate, &none, &good]);
    assert_eq!(
        status(&projection, &none),
        voided(VoidReason::UnknownTarget, Some(&s.cx))
    );
    assert_eq!(status(&projection, &good), valid());
    assert_eq!(
        projection.conflicts()[0].state,
        ConflictState::Resolved {
            decision: good.hash(),
            outcome: ConflictOutcome::Accept {
                resolution: candidate.hash()
            }
        }
    );
}

#[test]
fn a_decision_about_two_contributions_that_do_not_conflict_is_void() {
    let mut s = Scene::new();
    let mut quiet = contribution(&s.y, Product::Patch, "elsewhere", Some(&s.cy));
    quiet.touches = vec!["src/other.rs".to_owned()];
    let moved = by_agent(
        &mut s.w.lena,
        &[],
        Kind::Contribution,
        contribution_body(&quiet),
    );
    let apart = by_operator(
        &mut s.w.kira,
        &[&s.cx, &moved],
        Kind::Decision,
        decision_body(conflict_target(&s.cx, &moved), Outcome::KeepBoth),
    );
    let unknown = by_operator(
        &mut s.w.kira,
        &[&s.cx],
        Kind::Decision,
        decision_body(conflict_target(&s.cx, &s.take_x), Outcome::KeepBoth),
    );
    let projection = s.project_with(&[&moved, &apart, &unknown]);
    assert_eq!(
        status(&projection, &apart),
        voided(
            VoidReason::NotConflicting,
            Some(&if s.cx.hash() < moved.hash() {
                s.cx.clone()
            } else {
                moved.clone()
            })
        )
    );
    assert_eq!(
        status(&projection, &unknown).map(|found| matches!(
            found,
            EntryStatus::Void(Void {
                reason: VoidReason::UnknownTarget,
                ..
            })
        )),
        Some(true)
    );
    assert!(projection.decisions().is_empty());
}

#[test]
fn a_member_cannot_decide_a_conflict() {
    let mut s = Scene::new();
    let by_member = by_operator(
        &mut s.w.joon,
        &[&s.cx, &s.cy],
        Kind::Decision,
        decision_body(conflict_target(&s.cx, &s.cy), Outcome::KeepBoth),
    );
    let projection = s.project_with(&[&by_member]);
    assert_eq!(
        status(&projection, &by_member),
        voided(VoidReason::NotDecider, None)
    );
    assert_eq!(projection.conflicts()[0].state, ConflictState::Undecided);
    assert!(projection.decisions().is_empty());
}

#[test]
fn a_decision_that_saw_another_is_void_whoever_wrote_it() {
    let mut s = Scene::new();
    let joon = s.w.joon.peer();
    let appoint = s.w.kira.appoint(&[], &joon);
    let target = conflict_target(&s.cx, &s.cy);
    let first = by_operator(
        &mut s.w.joon,
        &[&appoint, &s.cx, &s.cy],
        Kind::Decision,
        decision_body(target, Outcome::KeepBoth),
    );
    let creator = by_operator(
        &mut s.w.kira,
        &[&first],
        Kind::Decision,
        decision_body(target, Outcome::KeepBoth),
    );
    let projection = s.project_with(&[&appoint, &first, &creator]);
    assert_eq!(status(&projection, &first), valid());
    assert_eq!(
        status(&projection, &creator),
        voided(VoidReason::AlreadyDecided, Some(&first))
    );
    assert_eq!(
        projection.conflicts()[0].state,
        ConflictState::Resolved {
            decision: first.hash(),
            outcome: ConflictOutcome::KeepBoth
        }
    );
}

#[test]
fn concurrent_decisions_give_the_creator_then_the_lowest_hash_in_every_arrival_order() {
    // The creator against a co-operator, with the creator's hash the higher one.
    let mut s = Scene::new();
    let joon = s.w.joon.peer();
    let appoint = s.w.kira.appoint(&[], &joon);
    let target = conflict_target(&s.cx, &s.cy);
    let coop = by_operator(
        &mut s.w.joon,
        &[&appoint, &s.cx, &s.cy],
        Kind::Decision,
        decision_body(target, Outcome::KeepBoth),
    );
    let creator = hashed(
        &mut s.w.kira,
        &[&s.cx, &s.cy],
        Kind::Decision,
        &decision_body(target, Outcome::KeepBoth),
        &coop,
        true,
    );
    let entries = [appoint.clone(), coop.clone(), creator.clone()];
    let baseline = s.project_with(&[&appoint, &coop, &creator]);
    assert_eq!(status(&baseline, &creator), valid());
    assert_eq!(status(&baseline, &coop), valid());
    assert_eq!(
        baseline.conflicts()[0].state,
        ConflictState::Resolved {
            decision: creator.hash(),
            outcome: ConflictOutcome::KeepBoth
        }
    );
    let listed: Vec<_> = baseline
        .decisions()
        .iter()
        .map(|found| (found.entry, found.rank, found.superseded_by))
        .collect();
    assert!(listed.contains(&(creator.hash(), Rank::Creator, None)));
    assert!(listed.contains(&(coop.hash(), Rank::CoOperator, Some(creator.hash()))));
    for order in permutations(&entries) {
        let refs: Vec<&VerifiedEntry> = order.iter().collect();
        assert_eq!(s.project_with(&refs), baseline);
    }

    // Two co-operators: the lower hash wins.
    let mut s = Scene::new();
    let (mina, joon) = (s.w.mina.peer(), s.w.joon.peer());
    let one = s.w.kira.appoint(&[], &mina);
    let two = s.w.kira.appoint(&[], &joon);
    let by_mina = by_operator(
        &mut s.w.mina,
        &[&one, &s.cx, &s.cy],
        Kind::Decision,
        decision_body(target, Outcome::KeepBoth),
    );
    let by_joon = by_operator(
        &mut s.w.joon,
        &[&two, &s.cx, &s.cy],
        Kind::Decision,
        decision_body(target, Outcome::KeepBoth),
    );
    let lower = if by_mina.hash() < by_joon.hash() {
        &by_mina
    } else {
        &by_joon
    };
    let projection = s.project_with(&[&one, &two, &by_mina, &by_joon]);
    assert_eq!(
        projection.conflicts()[0].state,
        ConflictState::Resolved {
            decision: lower.hash(),
            outcome: ConflictOutcome::KeepBoth
        }
    );
}

#[test]
fn a_creator_acceptance_beats_a_concurrent_send_back_in_every_arrival_order() {
    let mut s = Scene::new();
    let joon = s.w.joon.peer();
    let bundle = s.bundle();
    let appoint = s.w.kira.appoint(&[], &joon);
    let sent = by_operator(
        &mut s.w.joon,
        &[&appoint],
        Kind::SendBack,
        send_back_body(&bundle, &[&s.x]),
    );
    let accept = hashed(
        &mut s.w.kira,
        &[&bundle],
        Kind::BundleAccept,
        &accept_body(&bundle),
        &sent,
        true,
    );
    let entries = [
        bundle.clone(),
        appoint.clone(),
        sent.clone(),
        accept.clone(),
    ];
    let baseline = s.project_with(&[&bundle, &appoint, &sent, &accept]);

    assert_eq!(status(&baseline, &sent), valid(), "a loser stays valid");
    assert_eq!(
        baseline.bundles()[0].state,
        BundleState::Accepted { by: accept.hash() }
    );
    assert_eq!(
        baseline.send_backs(),
        0,
        "a send-back that lost counts for nothing"
    );
    assert!(matches!(
        baseline.item(&s.x.hash()).expect("item").state,
        ItemState::Contributed { .. }
    ));
    for order in permutations(&entries) {
        let refs: Vec<&VerifiedEntry> = order.iter().collect();
        assert_eq!(s.project_with(&refs), baseline);
    }
}

#[test]
fn a_send_back_counts_once_and_a_withdrawn_pair_is_never_resolved() {
    let mut s = Scene::new();
    let bundle = s.bundle();
    let sent = by_operator(
        &mut s.w.kira,
        &[&bundle],
        Kind::SendBack,
        send_back_body(&bundle, &[&s.x, &s.y]),
    );
    let again = by_operator(
        &mut s.w.kira,
        &[],
        Kind::SendBack,
        send_back_body(&bundle, &[&s.x]),
    );
    let projection = s.project_with(&[&bundle, &sent, &again]);
    assert_eq!(projection.send_backs(), 1);
    assert_eq!(
        status(&projection, &again),
        voided(VoidReason::AlreadyDecided, Some(&sent))
    );

    // A decision, then a fix that moves one member of the pair away: the pair is withdrawn and
    // is not shown as resolved, though the decision stays on the record.
    let mut s = Scene::new();
    let keep = by_operator(
        &mut s.w.kira,
        &[&s.cx, &s.cy],
        Kind::Decision,
        decision_body(conflict_target(&s.cx, &s.cy), Outcome::KeepBoth),
    );
    let mut moved = contribution(&s.x, Product::Patch, "moved", Some(&s.cx));
    moved.touches = vec!["src/else.rs".to_owned()];
    let fix = by_agent(
        &mut s.w.mina,
        &[&keep],
        Kind::Contribution,
        contribution_body(&moved),
    );
    let projection = s.project_with(&[&keep, &fix]);
    assert_eq!(
        projection.conflicts()[0].state,
        ConflictState::Withdrawn { by: fix.hash() }
    );
    assert_eq!(projection.decisions().len(), 1);
}

// ── disagreements ────────────────────────────────────────────────────────────────────────────

/// Item X is held by Mina; Kira names Joon and Lena in its discussion; they give positions.
struct Talk {
    s: Scene,
    named: VerifiedEntry,
    joon_says: VerifiedEntry,
    lena_says: VerifiedEntry,
}

fn talk() -> Talk {
    let mut s = Scene::new();
    let (joon, lena) = (s.w.joon.peer(), s.w.lena.peer());
    let named = by_operator(
        &mut s.w.kira,
        &[],
        Kind::Chat,
        chat5("what do you think?", &[&joon, &lena], None, Some(&s.x)),
    );
    let mut opinion = contribution(&s.x, Product::Position, "split it", None);
    opinion.touches = Vec::new();
    let joon_says = by_agent(
        &mut s.w.joon,
        &[&named],
        Kind::Contribution,
        contribution_body(&opinion),
    );
    let mut other = contribution(&s.x, Product::Position, "keep it", None);
    other.touches = Vec::new();
    let lena_says = by_agent(
        &mut s.w.lena,
        &[&named],
        Kind::Contribution,
        contribution_body(&other),
    );
    Talk {
        s,
        named,
        joon_says,
        lena_says,
    }
}

#[test]
fn two_members_positions_on_one_item_are_a_disagreement_one_members_are_not() {
    let t = talk();
    let projection = t.s.project_with(&[&t.named, &t.joon_says, &t.lena_says]);
    let [found] = projection.disagreements() else {
        panic!("one disagreement, got {:?}", projection.disagreements());
    };
    assert_eq!(found.item, t.s.x.hash());
    assert_eq!(found.positions.len(), 2);
    assert!(found.positions.contains(&t.joon_says.hash()));
    assert!(found.positions.contains(&t.lena_says.hash()));
    assert_eq!(found.decision, None);

    // One member twice is one voice.
    let mut t = talk();
    let mut again = contribution(&t.s.x, Product::Position, "and again", Some(&t.joon_says));
    again.touches = Vec::new();
    let twice = by_agent(
        &mut t.s.w.joon,
        &[],
        Kind::Contribution,
        contribution_body(&again),
    );
    let projection = t.s.project_with(&[&t.named, &t.joon_says, &twice]);
    assert!(projection.disagreements().is_empty());
}

#[test]
fn a_disagreement_is_decided_by_a_pick_or_by_the_deciders_own_words_only() {
    let mut t = talk();
    let seen = [&t.named, &t.joon_says, &t.lena_says];
    let target = Target::Disagreement { item: t.s.x.hash() };
    let pick = by_operator(
        &mut t.s.w.kira,
        &[&t.joon_says, &t.lena_says],
        Kind::Decision,
        decision_body(
            target,
            Outcome::Pick {
                position: t.joon_says.hash(),
            },
        ),
    );
    let mut all = seen.to_vec();
    all.push(&pick);
    let projection = t.s.project_with(&all);
    assert_eq!(status(&projection, &pick), valid());
    assert_eq!(
        projection.disagreements()[0].decision,
        Some(DecisionView {
            entry: pick.hash(),
            outcome: Outcome::Pick {
                position: t.joon_says.hash()
            }
        })
    );

    let mut t = talk();
    let words = by_operator(
        &mut t.s.w.kira,
        &[&t.joon_says, &t.lena_says],
        Kind::Decision,
        decision_body(
            target,
            Outcome::OwnWords {
                text: "Split it, then keep the parts.".to_owned(),
            },
        ),
    );
    let stray = by_operator(
        &mut t.s.w.kira,
        &[&t.joon_says],
        Kind::Decision,
        decision_body(
            target,
            Outcome::Pick {
                position: t.lena_says.hash(),
            },
        ),
    );
    let projection =
        t.s.project_with(&[&t.named, &t.joon_says, &t.lena_says, &words, &stray]);
    assert_eq!(status(&projection, &words), valid());
    assert_eq!(
        status(&projection, &stray),
        voided(VoidReason::AlreadyDecided, Some(&words)),
        "a decision that saw the first one is void"
    );
    assert!(matches!(
        projection.disagreements()[0].decision,
        Some(DecisionView {
            outcome: Outcome::OwnWords { .. },
            ..
        })
    ));
}

#[test]
fn a_pick_names_a_position_and_a_decision_needs_two_voices_in_its_past() {
    let mut t = talk();
    let target = Target::Disagreement { item: t.s.x.hash() };
    let not_a_position = by_operator(
        &mut t.s.w.kira,
        &[&t.joon_says, &t.lena_says],
        Kind::Decision,
        decision_body(
            target,
            Outcome::Pick {
                position: t.s.cx.hash(),
            },
        ),
    );
    let projection =
        t.s.project_with(&[&t.named, &t.joon_says, &t.lena_says, &not_a_position]);
    assert_eq!(
        status(&projection, &not_a_position),
        voided(VoidReason::UnknownTarget, Some(&t.s.cx))
    );

    // Kira decides having heard one voice only.
    let mut t = talk();
    let one_voice = by_operator(
        &mut t.s.w.kira,
        &[&t.joon_says],
        Kind::Decision,
        decision_body(
            target,
            Outcome::OwnWords {
                text: "too early".to_owned(),
            },
        ),
    );
    let projection =
        t.s.project_with(&[&t.named, &t.joon_says, &t.lena_says, &one_voice]);
    assert_eq!(
        status(&projection, &one_voice),
        voided(VoidReason::NotDisagreement, Some(&t.s.x))
    );
}

/// A candidate that replaces an original and names the pair stays a candidate: the pair is not
/// withdrawn, it is not in conflict with the originals it resolves, and a decision about it
/// stands (AD-2806).
#[test]
fn a_candidate_that_replaces_an_original_and_names_the_pair_keeps_the_pair() {
    let mut s = Scene::new();
    let mut resolves = vec![s.cx.hash(), s.cy.hash()];
    resolves.sort();
    // The fix touches the same file, as a merged patch does.
    let mut marker = contribution(&s.x, Product::Patch, "merge", Some(&s.cx));
    marker.resolves = resolves;
    let candidate = by_agent(
        &mut s.w.mina,
        &[&s.cy],
        Kind::Contribution,
        contribution_body(&marker),
    );
    let target = conflict_target(&s.cx, &s.cy);
    let projection = s.project_with(&[&candidate]);
    let [pair] = projection.conflicts() else {
        panic!(
            "one pair and no pair against the resolution: {:?}",
            projection.conflicts()
        );
    };
    assert_eq!(
        pair.state,
        ConflictState::Candidate {
            resolution: candidate.hash()
        }
    );
    let keep = by_operator(
        &mut s.w.kira,
        &[&candidate],
        Kind::Decision,
        decision_body(target, Outcome::KeepBoth),
    );
    let projection = s.project_with(&[&candidate, &keep]);
    assert_eq!(status(&projection, &keep), valid());
    assert_eq!(
        projection.conflicts()[0].state,
        ConflictState::Resolved {
            decision: keep.hash(),
            outcome: ConflictOutcome::KeepBoth
        }
    );
    // The same candidate without `resolves` is a plain fix: the pair is withdrawn.
    let plain = contribution(&s.x, Product::Patch, "plain", Some(&s.cx));
    let mut other = Scene::new();
    let plain = by_agent(
        &mut other.w.mina,
        &[&other.cy],
        Kind::Contribution,
        contribution_body(&plain),
    );
    let projection = other.project_with(&[&plain]);
    assert!(matches!(
        projection.conflicts()[0].state,
        ConflictState::Withdrawn { .. }
    ));
}

/// Conflict pairs are bounded: the projection keeps the lowest `MAX_CONFLICTS`, counts the rest,
/// and says the same on every arrival order.
#[test]
fn conflicts_are_capped_with_a_counted_remainder() {
    let mut s = Scene::new();
    let mut more = Vec::new();
    for round in 0..12 {
        more.push(by_agent(
            &mut s.w.mina,
            &[],
            Kind::Contribution,
            contribution_body(&contribution(
                &s.x,
                Product::Patch,
                &format!("m{round}"),
                None,
            )),
        ));
        more.push(by_agent(
            &mut s.w.lena,
            &[],
            Kind::Contribution,
            contribution_body(&contribution(
                &s.y,
                Product::Patch,
                &format!("l{round}"),
                None,
            )),
        ));
    }
    let refs: Vec<&VerifiedEntry> = more.iter().collect();
    let projection = s.project_with(&refs);
    // 13 markers on each item, every one of Mina's against every one of Lena's.
    assert_eq!(projection.conflicts().len(), 100, "the bound is 100 pairs");
    assert_eq!(projection.conflicts_more(), 13 * 13 - 100);
    let mut reversed = refs.clone();
    reversed.reverse();
    let again = s.project_with(&reversed);
    assert_eq!(again.conflicts(), projection.conflicts());
    assert_eq!(again.conflicts_more(), projection.conflicts_more());
}

/// A decision is labelled with the authority it was made under, also after the room moved on.
#[test]
fn a_decision_keeps_the_rank_it_was_made_under() {
    let mut s = Scene::new();
    let joon = s.w.joon.peer();
    let bundle = s.bundle();
    let appoint = s.w.kira.appoint(&[], &joon);
    let accept = by_operator(
        &mut s.w.joon,
        &[&appoint],
        Kind::BundleAccept,
        accept_body(&bundle),
    );
    let projection = s.project_with(&[&bundle, &appoint, &accept]);
    assert_eq!(
        projection.decided_as(&accept.hash()),
        Some(Rank::CoOperator)
    );
    assert_eq!(projection.decided_as(&bundle.hash()), None);
}

/// Below profile 6 nobody can decide a conflict, so none is shown: the mark would never clear.
#[test]
fn a_room_below_profile_6_shows_no_conflict_and_no_disagreement() {
    let s = Scene::new();
    let projection = s.project_with(&[]);
    assert_eq!(projection.conflicts().len(), 1);
    let projection = projection.at_version(5);
    assert!(projection.conflicts().is_empty());
    assert!(projection.disagreements().is_empty());
    assert_eq!(projection.conflicts_more(), 0);
}

/// What the host writes into a fix: it replaces the author's own live contribution, and names a
/// pair only when the room shows that pair open and the item is one of its items.
#[test]
fn the_host_links_a_fix_to_the_authors_own_contribution_and_to_an_open_pair() {
    use super::act_items::links;
    let mut s = Scene::new();
    let mina = s.w.mina.peer();
    let (item, other) = (s.x.hash(), s.y.hash());
    let (a, b) = (s.cx.hash().min(s.cy.hash()), s.cx.hash().max(s.cy.hash()));
    let projection = s.project_with(&[]);

    let (supersedes, resolves) = links(&projection, &mina, &item, Product::Patch, Some((b, a)))
        .expect("an open pair of this item");
    assert_eq!(supersedes, None, "a candidate replaces nothing of its pair");
    assert_eq!(resolves, vec![a, b], "the pair is written lowest first");
    // Work replaces work, a position replaces no work.
    let (patch_after, _) = links(&projection, &mina, &item, Product::Patch, None).expect("a fix");
    assert_eq!(patch_after, Some(s.cx.hash()));
    let (position_after, _) =
        links(&projection, &mina, &item, Product::Position, None).expect("a position");
    assert_eq!(position_after, None, "a position never replaces her patch");
    let (supersedes, resolves) =
        links(&projection, &mina, &item, Product::Patch, None).expect("a plain fix");
    assert_eq!((supersedes, resolves), (Some(s.cx.hash()), Vec::new()));
    // Another member's contribution is never replaced.
    let (supersedes, _) =
        links(&projection, &mina, &other, Product::Patch, None).expect("no contribution of hers");
    assert_eq!(supersedes, None);
    // A pair the room does not show is unknown; an item of neither contribution is refused.
    assert_eq!(
        links(&projection, &mina, &item, Product::Patch, Some((a, a))),
        Err(super::RoomRefusal::UnknownEntry)
    );
    assert_eq!(
        links(
            &projection,
            &mina,
            &s.x.hash(),
            Product::Patch,
            Some((hash_of(0xaa), hash_of(0xbb)))
        ),
        Err(super::RoomRefusal::UnknownEntry)
    );
    // A pair that was decided takes no candidate.
    let keep = by_operator(
        &mut s.w.kira,
        &[&s.cx, &s.cy],
        Kind::Decision,
        decision_body(conflict_target(&s.cx, &s.cy), Outcome::KeepBoth),
    );
    let decided = s.project_with(&[&keep]);
    assert_eq!(
        links(&decided, &mina, &item, Product::Patch, Some((a, b))),
        Err(super::RoomRefusal::EntryRefused)
    );
}

fn hash_of(seed: u8) -> EntryHash {
    EntryHash::from_hash(super::Hash32::of(&[seed]))
}

/// Eleven fixes on each of two items leave 121 pairs ever and one open: the open pair is listed
/// and decidable in every arrival order, and nothing open is counted as left out.
#[test]
fn the_open_pair_is_kept_when_closed_ones_fill_the_bound() {
    let mut s = Scene::new();
    let (mut mina_last, mut lena_last) = (s.cx.clone(), s.cy.clone());
    let mut more = Vec::new();
    for round in 0..11 {
        let mut marker = contribution(&s.x, Product::Patch, &format!("m{round}"), Some(&mina_last));
        marker.touches = vec!["src/lib.rs".to_owned()];
        let next = by_agent(
            &mut s.w.mina,
            &[],
            Kind::Contribution,
            contribution_body(&marker),
        );
        mina_last = next.clone();
        more.push(next);
        let marker = contribution(&s.y, Product::Patch, &format!("l{round}"), Some(&lena_last));
        let next = by_agent(
            &mut s.w.lena,
            &[],
            Kind::Contribution,
            contribution_body(&marker),
        );
        lena_last = next.clone();
        more.push(next);
    }
    let refs: Vec<&VerifiedEntry> = more.iter().collect();
    let projection = s.project_with(&refs);
    let (low, high) = (
        mina_last.hash().min(lena_last.hash()),
        mina_last.hash().max(lena_last.hash()),
    );
    let open: Vec<_> = projection
        .conflicts()
        .iter()
        .filter(|found| found.state == ConflictState::Undecided)
        .collect();
    assert_eq!(open.len(), 1);
    assert_eq!((open[0].a, open[0].b), (low, high));
    assert_eq!(
        projection.conflicts().len(),
        100,
        "closed pairs fill the rest"
    );
    assert_eq!(
        projection.conflicts_more(),
        0,
        "only open pairs are counted as left out"
    );
    let mut reversed = refs.clone();
    reversed.reverse();
    assert_eq!(
        s.project_with(&reversed).conflicts(),
        projection.conflicts()
    );
    // The host takes the decision about it (the fold finds it).
    let keep = by_operator(
        &mut s.w.kira,
        &[&mina_last, &lena_last],
        Kind::Decision,
        decision_body(conflict_target(&mina_last, &lena_last), Outcome::KeepBoth),
    );
    let mut all = refs.clone();
    all.push(&keep);
    assert_eq!(status(&s.project_with(&all), &keep), valid());
}
