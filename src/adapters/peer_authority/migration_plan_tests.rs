//! Owner decision 46=A: the witnesses of the migration plan. Real files, the real roster
//! lock and a failure injected at the **actual** directory sync. A shared-roster-era
//! workspace is built the way the earlier build left it (a ledger without its `format`, the
//! ceremony's pin on the roster, the provenance file), and every case that reads the plan
//! also compares the bytes of every authority file before and after.

use std::path::PathBuf;

use super::round6_tests::{Fx, id, peer, pinned};
use crate::adapters::peer_authority::legacy_provenance;
use crate::adapters::peer_authority::migration_plan::{
    MigrationStep, PinOwnership, PlanStatus, RosterAfter, RouteStanding, plan_migration,
};
use crate::adapters::peer_authority::p2p_config::{dir_sync_fault, pin_peer_in_workspace_config};
use crate::domain::services::pairing::GrantState;

/// Who the earlier build's provenance file records as owning a pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owner {
    /// Only the ceremony's claim.
    Ceremony,
    /// The operator also owns exactly this alias and key.
    OperatorToo,
}

/// Pair `alias` with seed `seed` and rewind the files to what the earlier build left.
pub(super) fn in_the_shared_roster_era(fx: &Fx, n: u8, alias: &str, seed: u8, owner: Owner) {
    in_the_shared_roster_era_all(fx, &[(n, alias, seed, owner)]);
}

/// Pair every `(ceremony, alias, seed, owner)` and rewind the files to what the earlier
/// build left: the ledger without its `format` (rewound once, after every pairing, so no
/// pairing runs against a ledger already in the old format), each ceremony's pin on the
/// roster, and the provenance entry for it (appended to what is there).
pub(super) fn in_the_shared_roster_era_all(fx: &Fx, pairings: &[(u8, &str, u8, Owner)]) {
    let mut tuples = Vec::new();
    for (n, alias, seed, _) in pairings {
        fx.pending(*n, alias, *seed);
        assert_eq!(fx.journal.commit(&id(*n)).unwrap(), GrantState::Committed);
        tuples.push(fx.journal.grant(&id(*n)).unwrap().unwrap().tuple());
    }
    for ((_, alias, seed, owner), tuple) in pairings.iter().zip(tuples) {
        pin_peer_in_workspace_config(&fx.config(), alias, &pinned(*seed)).unwrap();
        add_provenance(
            fx,
            serde_json::json!({
                "alias": alias,
                "peer": peer(*seed).as_str(),
                "operator": *owner == Owner::OperatorToo,
                "ceremonies": [serde_json::to_value(tuple).unwrap()],
            }),
        );
    }
    rewind_ledger(fx);
}

/// Remove the ledger's `format`: the file an earlier build wrote.
pub(super) fn rewind_ledger(fx: &Fx) {
    let text = std::fs::read_to_string(&fx.journal.path).unwrap();
    let mut ledger: serde_json::Value = serde_json::from_str(&text).unwrap();
    ledger.as_object_mut().unwrap().remove("format");
    std::fs::write(&fx.journal.path, ledger.to_string()).unwrap();
}

/// An operator pin the earlier build recorded as the operator's own.
pub(super) fn operator_owned(fx: &Fx, alias: &str, seed: u8) {
    pin_peer_in_workspace_config(&fx.config(), alias, &pinned(seed)).unwrap();
    add_provenance(
        fx,
        serde_json::json!({
            "alias": alias,
            "peer": peer(seed).as_str(),
            "operator": true,
            "ceremonies": [],
        }),
    );
}

fn add_provenance(fx: &Fx, entry: serde_json::Value) {
    let path = legacy_provenance::path_for(&fx.config());
    let mut doc: serde_json::Value = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap(),
        Err(_) => serde_json::json!({"version": 1, "initialized": true, "pins": []}),
    };
    doc["pins"].as_array_mut().unwrap().push(entry);
    std::fs::write(&path, doc.to_string()).unwrap();
}

fn files(fx: &Fx) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    [
        fx.journal.path.clone(),
        fx.config(),
        fx.reach(),
        legacy_provenance::path_for(&fx.config()),
        crate::adapters::peer_authority::migration::path_for(&fx.config()),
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

/// A pairing only its ceremony claims is planned for the full migration: journal authority
/// (its exact route is already there), then removal of exactly that alias and key. The plan
/// names the tuple and the key it expects, and no authority file changes by a byte.
#[test]
fn a_ceremony_only_pin_is_planned_for_conditional_removal_and_nothing_is_written() {
    let fx = Fx::new();
    in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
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
    assert!(!pairing.committing);
    assert_eq!(
        pairing.steps,
        vec![
            MigrationStep::EstablishJournalAuthority,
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
    operator_owned(&fx, "mine", 4);
    in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::OperatorToo);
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
/// provenance, an owner record for another key, a pin that is gone, a route that is not the
/// pairing's exact write, and a rival pairing. None is planned for removal or for new
/// authority, and the plan is not "decided".
#[test]
fn what_the_old_provenance_cannot_prove_is_held_and_never_planned_for_removal() {
    type Damage = fn(&Fx);
    let cases: [(&str, Damage, &str); 5] = [
        (
            "missing provenance",
            |fx| std::fs::remove_file(legacy_provenance::path_for(&fx.config())).unwrap(),
            "ever recorded",
        ),
        (
            "unreadable provenance",
            |fx| {
                std::fs::write(legacy_provenance::path_for(&fx.config()), b"{not json").unwrap();
            },
            "unreadable",
        ),
        (
            "the roster pin is gone",
            |fx| {
                std::fs::write(fx.config(), br#"{"agents":{}}"#).unwrap();
            },
            "no longer pins",
        ),
        (
            "the saved route is gone",
            |fx| std::fs::remove_file(fx.reach()).unwrap(),
            "not this pairing's exact write",
        ),
        (
            "a record for another key",
            |fx| {
                let path = legacy_provenance::path_for(&fx.config());
                let text = std::fs::read_to_string(&path).unwrap();
                std::fs::write(&path, text.replace(peer(3).as_str(), peer(8).as_str())).unwrap();
            },
            "no record of this alias and key",
        ),
    ];
    for (name, damage, expected) in cases {
        let fx = Fx::new();
        in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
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
        in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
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
    in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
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
