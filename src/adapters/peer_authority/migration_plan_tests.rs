//! Owner decision 46=A, batch 1: the witnesses of the read-only migration plan. Real files,
//! the real roster lock and a failure injected at the **actual** directory sync. Every case
//! that reads the plan also compares the bytes of every authority file before and after.

use std::path::PathBuf;

use super::round6_tests::{Fx, id, peer};
use crate::adapters::peer_authority::migration_plan::{
    MigrationStep, PinOwnership, PlanStatus, RosterAfter, RouteStanding, plan_migration,
};
use crate::adapters::peer_authority::p2p_config::dir_sync_fault;
use crate::adapters::peer_authority::pin_provenance;
use crate::domain::services::pairing::GrantState;

fn committed(fx: &Fx, n: u8, alias: &str, seed: u8) {
    fx.pending(n, alias, seed);
    assert_eq!(fx.journal.commit(&id(n)).unwrap(), GrantState::Committed);
}

fn files(fx: &Fx) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    [
        fx.journal.path.clone(),
        fx.config(),
        fx.reach(),
        pin_provenance::path_for(&fx.config()),
    ]
    .into_iter()
    .map(|path| {
        let bytes = std::fs::read(&path).ok();
        (path, bytes)
    })
    .collect()
}

fn the_one_pairing(
    plan: &crate::adapters::peer_authority::migration_plan::MigrationPlan,
) -> &crate::adapters::peer_authority::migration_plan::PlannedPairing {
    match plan.pairings.as_slice() {
        [only] => only,
        other => panic!("expected exactly one planned pairing: {other:?}"),
    }
}

/// A pairing only its ceremony claims is planned for the full migration: journal authority,
/// the exact route that is already there, then removal of exactly that alias and key. The
/// plan names the tuple and the key it expects, and no authority file changes by a byte.
#[test]
fn a_ceremony_only_pin_is_planned_for_conditional_removal_and_nothing_is_written() {
    let fx = Fx::new();
    committed(&fx, 1, "srv", 3);
    let before = files(&fx);
    let plan = plan_migration(fx.ws());
    assert_eq!(plan.status, PlanStatus::Confirmed);
    let pairing = the_one_pairing(&plan);
    let key = peer(3).as_str().to_owned();
    assert_eq!(pairing.tuple.alias, "srv");
    assert_eq!(pairing.tuple.peer, key);
    assert!(
        !pairing.tuple.route_rev.is_empty(),
        "the exact route revision"
    );
    assert_eq!(pairing.expected_roster_key, key);
    assert_eq!(pairing.ownership, PinOwnership::CeremonyOnly);
    assert_eq!(pairing.route, RouteStanding::Exact);
    assert_eq!(
        pairing.steps,
        vec![
            MigrationStep::EstablishJournalAuthority,
            MigrationStep::RouteAlreadyExact,
            MigrationStep::RemoveCeremonyOnlyPin {
                alias: "srv".to_owned(),
                key: key.clone(),
            },
        ]
    );
    assert_eq!(
        pairing.roster_after,
        RosterAfter::WithoutPin {
            alias: "srv".to_owned(),
            key,
        }
    );
    assert!(plan.is_decided() && !plan.is_empty());
    assert_eq!(files(&fx), before, "planning wrote an authority file");
}

/// A same-key pin the operator also owns is preserved, however many ceremonies claim it, and
/// an unrelated operator pin is only counted. Both ownerships are reported as they are.
#[test]
fn an_independent_same_key_pin_is_preserved_and_an_unrelated_pin_is_untouched() {
    let fx = Fx::new();
    fx.independent("srv", 3);
    fx.independent("mine", 4);
    committed(&fx, 1, "srv", 3);
    let before = files(&fx);
    let plan = plan_migration(fx.ws());
    let pairing = the_one_pairing(&plan);
    assert_eq!(
        pairing.ownership,
        PinOwnership::Operator {
            also_claimed_by_a_ceremony: true
        }
    );
    assert_eq!(pairing.roster_after, RosterAfter::Unchanged);
    assert!(matches!(
        pairing.steps.last(),
        Some(MigrationStep::PreserveOperatorPin { alias, .. }) if alias == "srv"
    ));
    assert!(
        !pairing
            .steps
            .iter()
            .any(|step| matches!(step, MigrationStep::RemoveCeremonyOnlyPin { .. })),
        "an operator-owned pin is never planned for removal: {:?}",
        pairing.steps
    );
    assert_eq!(plan.unrelated_roster_pins, 1);
    assert_eq!(files(&fx), before);
}

/// What the migration cannot prove it holds, and keeps: missing or unreadable old
/// provenance, an owner record for another key, and a pin that is gone. None is planned
/// for removal or for new authority, and the plan is not "decided".
#[test]
fn what_the_old_provenance_cannot_prove_is_held_and_never_planned_for_removal() {
    type Damage = fn(&Fx);
    let cases: [(&str, Damage, &str); 3] = [
        (
            "missing provenance",
            |fx| std::fs::remove_file(pin_provenance::path_for(&fx.config())).unwrap(),
            "ever recorded",
        ),
        (
            "unreadable provenance",
            |fx| std::fs::write(pin_provenance::path_for(&fx.config()), b"{not json").unwrap(),
            "unreadable",
        ),
        (
            "the roster pin is gone",
            |fx| {
                std::fs::write(fx.config(), br#"{"agents":{}}"#).unwrap();
            },
            "no longer pins",
        ),
    ];
    for (name, damage, expected) in cases {
        let fx = Fx::new();
        committed(&fx, 1, "srv", 3);
        damage(&fx);
        let before = files(&fx);
        let plan = plan_migration(fx.ws());
        assert_eq!(plan.status, PlanStatus::Confirmed, "{name}");
        let pairing = the_one_pairing(&plan);
        assert!(pairing.is_held(), "{name}: {:?}", pairing.steps);
        assert!(
            matches!(&pairing.ownership, PinOwnership::Undecidable(why) if why.contains(expected)),
            "{name}: {:?}",
            pairing.ownership
        );
        assert_eq!(pairing.roster_after, RosterAfter::Unchanged, "{name}");
        assert!(!plan.is_decided(), "{name}");
        assert_eq!(files(&fx), before, "{name}: planning wrote a file");
    }
}

/// A snapshot that cannot be confirmed is **unconfirmed**, never an empty plan: an unreadable
/// ledger or roster, and a directory sync that fails (kept active across the retry) each
/// give no entries and not `is_empty`; the healed retry reads the real pairing.
#[test]
fn an_unconfirmed_snapshot_is_never_an_empty_plan() {
    for damage in ["ledger", "roster"] {
        let fx = Fx::new();
        committed(&fx, 1, "srv", 3);
        let path = if damage == "ledger" {
            fx.journal.path.clone()
        } else {
            fx.config()
        };
        std::fs::write(&path, b"{not json").unwrap();
        let before = files(&fx);
        let plan = plan_migration(fx.ws());
        assert!(
            matches!(plan.status, PlanStatus::Unconfirmed(_)),
            "{damage}: {:?}",
            plan.status
        );
        assert!(plan.pairings.is_empty() && !plan.is_empty() && !plan.is_decided());
        assert_eq!(files(&fx), before, "{damage}");
    }

    let fx = Fx::new();
    committed(&fx, 1, "srv", 3);
    dir_sync_fault::inject(&fx.rustain(), None);
    for attempt in 0..2 {
        let plan = plan_migration(fx.ws());
        assert!(
            matches!(&plan.status, PlanStatus::Unconfirmed(why) if why.contains("durable")),
            "attempt {attempt}: visible bytes were read as confirmed: {:?}",
            plan.status
        );
        assert!(plan.pairings.is_empty() && !plan.is_empty());
    }
    dir_sync_fault::heal(&fx.rustain());
    let healed = plan_migration(fx.ws());
    assert_eq!(healed.status, PlanStatus::Confirmed);
    assert_eq!(
        healed.pairings.len(),
        1,
        "control: the healed retry plans it"
    );
}

/// A workspace that never paired is confirmed empty, whatever operator pins it holds.
#[test]
fn a_workspace_that_never_paired_is_confirmed_empty() {
    let fx = Fx::new();
    let plan = plan_migration(fx.ws());
    assert!(plan.is_empty(), "{plan:?}");

    fx.independent("mine", 4);
    let plan = plan_migration(fx.ws());
    assert!(plan.is_empty());
    assert_eq!(plan.unrelated_roster_pins, 1);
}
