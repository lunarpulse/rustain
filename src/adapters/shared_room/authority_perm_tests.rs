//! Tests of the authority walk's structure (Story 28.8, A3a): the chain of stratum-1 steps with
//! its two positions, and the guarantee that a room of version 1, which has one authority
//! holder, folds to one projection in every arrival order. `fold_tests` holds the rules of
//! version 1 themselves; they did not change.

use std::collections::BTreeMap;

use super::authority_tests::{Room3, V3, admit};
use super::fold_authority::walk;
use super::fold_graph::Graph;
use super::profile::Profile;
use super::tests::{Chain, Scene, permutations, remove_body, set_of, signer};
use super::*;

#[test]
fn every_arrival_order_of_a_version_one_room_folds_to_one_projection() {
    let mut scene = Scene::new();
    let mina_signer = signer(2);
    let (mina_invite, mina_join) = scene.admit(&mina_signer, "Mina");
    let mut mina = Chain::member(mina_signer, &mina_join);
    let hello = mina.say(&[], "hello");
    let (joon_invite, joon_join) = scene.admit(&signer(3), "Joon");
    let removal = scene
        .kira
        .push(&[&hello], Kind::Remove, remove_body(&mina.peer()));
    let late = mina.say(&[], "late, written without the removal");
    let entries = [
        &mina_invite,
        &mina_join,
        &hello,
        &joon_invite,
        &joon_join,
        &removal,
        &late,
    ];
    let profile = Profile::for_genesis(1).expect("version 1");
    let mut first: Option<Projection> = None;
    for order in permutations(&entries) {
        let mut set = set_of(&scene.genesis, &[]);
        for entry in order {
            set.insert(entry.clone()).expect("same room");
        }
        let projection = fold(&set, profile);
        match &first {
            None => first = Some(projection),
            Some(known) => assert_eq!(*known, projection),
        }
    }
    let projection = first.expect("at least one order");
    assert_eq!(
        projection.status(&late.hash()),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::Removed,
            by: Some(removal.hash())
        }))
    );
    assert_eq!(projection.status(&hello.hash()), Some(EntryStatus::Valid));
    assert_eq!(projection.phase(), Phase::Active);
    assert!(projection.restorations().is_empty());
    assert!(projection.role_changes().is_empty());
}

#[test]
fn the_chain_names_the_last_step_an_entry_saw_and_the_first_that_saw_it() {
    let mut room = Room3::new();
    let (mut mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let appoint = room.kira.appoint(&[], &mina.peer());
    let terms = room.terms.clone();
    let (invite, join) = admit(&terms, &mut mina, &[&appoint], &signer(5), "Pearl");
    let change = room.change_terms("another topic");
    let withdraw = room.kira.withdraw(&[&join], &mina.peer());
    let set = set_of(
        &room.genesis,
        &[
            &mina_invite,
            &mina_join,
            &appoint,
            &invite,
            &join,
            &change,
            &withdraw,
        ],
    );
    let profile = Profile::for_genesis(V3).expect("profile 3");
    let graph = Graph::build(&set, profile, true);
    let walked = walk(&set, &graph, profile, true, &BTreeMap::new());
    let chain = &walked.walk.chain;
    let node = |entry: &VerifiedEntry| graph.by_hash[&entry.hash()];

    let steps: Vec<usize> = chain.steps.iter().map(|step| step.node).collect();
    assert_eq!(steps, vec![node(&appoint), node(&change), node(&withdraw)]);

    // Mina's invite saw the appointment only; the terms change is concurrent with it, and the
    // withdrawal that cites her join is the first step to have seen it.
    assert_eq!(graph.chain_pos(chain, node(&invite)), Some(0));
    assert_eq!(graph.reach(chain, node(&invite)), Some(2));
    // The creator's own steps have themselves and every earlier step in their past.
    assert_eq!(graph.chain_pos(chain, node(&change)), Some(1));
    assert_eq!(graph.reach(chain, node(&change)), Some(1));
    assert_eq!(graph.chain_pos(chain, node(&withdraw)), Some(2));
    // Before any step: nothing seen, and the first step that sees the genesis is the first.
    assert_eq!(graph.chain_pos(chain, node(&room.genesis)), None);
    assert_eq!(graph.reach(chain, node(&room.genesis)), Some(0));
}

/// The authority walk reruns while an invalidator concurrent with a valid entry is found. This
/// set needs two reruns, one for each kind of invalidator (a withdrawal first, then a removal
/// of an author), so it exercises the loop's bound: every arrival order folds to one projection
/// at every bound, the reruns matter (a lower bound gives another result), and the projection
/// stops changing one walk below the number of walks it took (at the bound the fold voids what
/// the last walk still finds).
#[test]
fn a_set_that_forces_several_reruns_folds_alike_in_every_order_and_at_every_bound() {
    use super::fold::fold_with;

    let mut room = Room3::new();
    let (mut mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
    let (mut bo, bo_invite, bo_join) = room.admit(&signer(3), "Bo");
    let appoint_mina = room.kira.appoint(&[], &mina.peer());
    let appoint_bo = room.kira.appoint(&[], &bo.peer());
    let terms = room.terms.clone();
    let (bo_invite_zed, bo_join_zed) = admit(&terms, &mut bo, &[&appoint_bo], &signer(5), "Zed");
    let (mina_invite_pearl, mina_join_pearl) =
        admit(&terms, &mut mina, &[&appoint_mina], &signer(6), "Pearl");
    // Neither of the two invalidators has seen the invites it voids.
    let withdraw_bo = room.kira.withdraw(&[], &bo.peer());
    let remove_mina = room.kira.remove(&[], &mina.peer());

    let base = [
        &mina_invite,
        &mina_join,
        &bo_invite,
        &bo_join,
        &appoint_mina,
        &appoint_bo,
    ];
    let entries = [
        &bo_invite_zed,
        &bo_join_zed,
        &mina_invite_pearl,
        &mina_join_pearl,
        &withdraw_bo,
        &remove_mina,
    ];
    let profile = Profile::for_genesis(V3).expect("profile 3");
    let folded = |order: &[&VerifiedEntry], bound: usize| {
        let mut set = set_of(&room.genesis, &base);
        for entry in order {
            set.insert((*entry).clone()).expect("same room");
        }
        fold_with(&set, profile, bound)
    };

    let (settled, walks) = folded(&entries, 16);
    assert!(walks >= 3, "two reruns were forced, not {walks} walks");
    assert!(walks < 16, "the fixpoint is reached below the bound");
    assert_eq!(
        settled.status(&bo_invite_zed.hash()),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::CoopWithdrawn,
            by: Some(withdraw_bo.hash())
        }))
    );
    assert_eq!(
        settled.status(&mina_join_pearl.hash()),
        Some(EntryStatus::Void(Void {
            reason: VoidReason::Removed,
            by: Some(remove_mina.hash())
        }))
    );
    for bound in [1, 2, walks, 16] {
        let mut first: Option<Projection> = None;
        for order in permutations(&entries) {
            let (projection, _) = folded(&order, bound);
            match &first {
                None => first = Some(projection),
                Some(known) => assert_eq!(*known, projection, "bound {bound}"),
            }
        }
        let held = first.expect("at least one order");
        // At the bound the fold voids what its last walk still finds, so a bound one walk
        // short already settles.
        if bound + 1 >= walks {
            assert_eq!(held, settled, "the fold stops changing at {walks} walks");
        } else {
            assert_ne!(held, settled, "a bound of {bound} cuts the reruns short");
        }
    }
}
