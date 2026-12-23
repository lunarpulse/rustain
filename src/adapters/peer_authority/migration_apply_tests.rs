//! Owner decision 46=A: the witnesses of the crash-safe application of the move to
//! journal-owned pairing authority (W2, W4). Real files, the real roster lock, a crash
//! injected between the migration's own steps, and a failure injected at the **actual**
//! parent-directory sync after the rename of each file it writes.

use super::migration_tests::{
    Owner, in_the_shared_roster_era, in_the_shared_roster_era_all, operator_owned, rewind_ledger,
};
use super::round6_tests::{Fx, id, peer, pinned};
use super::*;
use crate::adapters::peer_authority::legacy_provenance;
use crate::adapters::peer_authority::migration::{self, MigrationState, Phase, crash};
use crate::adapters::peer_authority::p2p_config::{
    dir_sync_fault, pin_peer_in_workspace_config, remove_peer_from_workspace_config,
};
use crate::adapters::peer_authority::{self as authority, Component, Standing};

fn roster_aliases(fx: &Fx) -> Vec<String> {
    match authority::roster(fx.ws()) {
        P2pConfigState::Present(peers) => peers.iter().map(|p| p.id.clone()).collect(),
        _ => Vec::new(),
    }
}

fn record(fx: &Fx) -> MigrationState {
    migration::load(&migration::path_for(&fx.config()))
}

fn format_of(fx: &Fx) -> u32 {
    match fx.journal.read_ledger() {
        LedgerState::Present(ledger) => ledger.format(),
        other => panic!("a ledger: {other:?}"),
    }
}

fn provenance(fx: &Fx) -> std::path::PathBuf {
    legacy_provenance::path_for(&fx.config())
}

fn all_bytes(fx: &Fx) -> Vec<Option<Vec<u8>>> {
    [
        fx.journal.path.clone(),
        fx.config(),
        fx.reach(),
        provenance(fx),
        migration::path_for(&fx.config()),
    ]
    .iter()
    .map(|path| std::fs::read(path).ok())
    .collect()
}

fn pairing_of(fx: &Fx, seed: u8) -> Option<crate::domain::services::pairing::AuthorityTuple> {
    match authority::standing(fx.ws(), &peer(seed)) {
        Standing::Pairing { tuple, .. } => Some(*tuple),
        _ => None,
    }
}

fn unknown_for(fx: &Fx, seed: u8) -> Option<Component> {
    match authority::standing(fx.ws(), &peer(seed)) {
        Standing::Unknown(why) => Some(why.component),
        _ => None,
    }
}

/// The whole migration in one run: a pin only its ceremony owned goes (and only that exact
/// alias and key), a pin the operator also owns stays as theirs, an unrelated pin is not
/// touched, the pairings stay authorised by the journal with their exact routes, the old
/// provenance goes once nothing is held, and a second run changes no byte.
#[test]
fn the_migration_moves_pairings_to_the_journal_and_removes_only_the_ceremonys_own_pin() {
    let fx = Fx::new();
    operator_owned(&fx, "mine", 4);
    in_the_shared_roster_era_all(
        &fx,
        &[
            (1, "srv", 3, Owner::Ceremony),
            (2, "both", 5, Owner::OperatorToo),
        ],
    );
    let tuples: Vec<_> = [1, 2]
        .iter()
        .map(|n| fx.journal.grant(&id(*n)).unwrap().unwrap().tuple())
        .collect();
    let route = std::fs::read(fx.reach()).unwrap();
    assert_eq!(format_of(&fx), 0, "premise: the earlier build's ledger");
    assert_eq!(roster_aliases(&fx), ["both", "mine", "srv"]);
    // Until the move is complete nothing a pairing named is decided, and an unrelated pin is
    // decided on its own.
    assert_eq!(unknown_for(&fx, 3), Some(Component::Migration));
    assert_eq!(unknown_for(&fx, 5), Some(Component::Migration));
    assert!(fx.admitted(4));

    fx.journal.recover().unwrap();

    assert_eq!(format_of(&fx), 1);
    assert_eq!(
        roster_aliases(&fx),
        ["both", "mine"],
        "the ceremony-only pin goes; the operator's, shared or not, stays"
    );
    let MigrationState::Present(done) = record(&fx) else {
        panic!("a migration record");
    };
    assert_eq!(done.phase, Phase::Complete);
    assert_eq!(done.pairings.len(), 2);
    assert!(done.held.is_empty());
    assert_eq!(
        done.pairings
            .iter()
            .map(|m| m.remove_pin)
            .collect::<Vec<_>>(),
        [false, true],
        "in alias order: `both` (the operator's too) keeps its pin, `srv` loses its own"
    );
    assert!(!provenance(&fx).exists(), "nothing is held: resolved");
    assert_eq!(
        std::fs::read(fx.reach()).unwrap(),
        route,
        "the saved routes are exactly what the pairings wrote"
    );
    assert_eq!(pairing_of(&fx, 3).as_ref(), Some(&tuples[0]));
    assert_eq!(pairing_of(&fx, 5).as_ref(), Some(&tuples[1]));
    assert!(fx.admitted(4));
    let map = authority::dial_map(fx.ws(), &super::round6_tests::configured());
    assert!(map.is_pairing_route(&peer(3)) && map.is_pairing_route(&peer(5)));
    assert!(!map.is_pairing_route(&peer(4)));

    let settled = all_bytes(&fx);
    fx.journal.recover().unwrap();
    assert_eq!(all_bytes(&fx), settled, "a second run wrote a byte");
}

/// W2: a crash at each step of the migration, and a second crash on the way back: nothing is
/// authorised from a half-migrated state, an unrelated operator pin keeps working, the replay
/// finishes exactly the recorded intent, and a pin another writer put in the roster
/// meanwhile is never removed by it.
#[test]
fn a_crash_at_every_step_and_a_second_crash_never_authorise_early_or_remove_a_successor() {
    for stops in [
        ["intent", "ledger"],
        ["ledger", "pin"],
        ["pin", "complete"],
        ["intent", "complete"],
    ] {
        let fx = Fx::new();
        operator_owned(&fx, "mine", 4);
        in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
        let tuple = fx.journal.grant(&id(1)).unwrap().unwrap().tuple();
        for stop in stops {
            crash::stop_after(&fx.config(), stop);
            let error = fx.journal.recover().unwrap_err();
            assert!(
                matches!(&error, JournalError::Write(why) if why.contains(stop)),
                "{stops:?} at {stop}: {error:?}"
            );
            if stop != "complete" {
                assert_eq!(
                    unknown_for(&fx, 3),
                    Some(Component::Migration),
                    "{stops:?} at {stop}: the half-migrated pairing was decided"
                );
                assert!(!fx.admitted(3));
            }
            assert!(fx.admitted(4), "{stops:?} at {stop}: control lost");
        }
        fx.journal.recover().unwrap();
        assert_eq!(pairing_of(&fx, 3).as_ref(), Some(&tuple), "{stops:?}");
        assert_eq!(roster_aliases(&fx), ["mine"], "{stops:?}");
        assert!(fx.admitted(4));
    }

    // A pin another writer put under the alias after the pin step's recorded expectation
    // (by hand, outside the lock) is not the one the intent names: the replay leaves it.
    let fx = Fx::new();
    in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
    crash::stop_after(&fx.config(), "ledger");
    assert!(fx.journal.recover().is_err());
    remove_peer_from_workspace_config(&fx.config(), "srv").unwrap();
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(9)).unwrap();
    fx.journal.recover().unwrap();
    assert_eq!(
        roster_aliases(&fx),
        ["srv"],
        "the successor's pin was removed by a replay"
    );
    assert!(
        authority::admission(fx.ws(), &peer(9))
            != crate::domain::services::peer_dial::PeerDialVerdict::Admit
    );
    assert_eq!(
        unknown_for(&fx, 9),
        Some(Component::Conflict),
        "the owners disagree about the alias and both fail closed"
    );
    assert_eq!(unknown_for(&fx, 3), Some(Component::Conflict));
}

/// What the old provenance cannot prove is held: no authority from the pairing, the roster
/// pin stays and answers *unknown* (never admitted, never guessed or deleted), a new
/// pairing or a `peer add` that names it is refused, the unreadable provenance stays exactly
/// as it was, and `peer revoke` (both owners) is the explicit resolution that releases it.
#[test]
fn a_held_pairing_grants_nothing_blocks_its_identity_and_is_resolved_only_by_a_revoke() {
    for (case, damage) in [
        ("missing", None),
        ("unreadable", Some(b"{not json".as_slice())),
    ] {
        let fx = Fx::new();
        operator_owned(&fx, "mine", 4);
        in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
        match damage {
            None => std::fs::remove_file(provenance(&fx)).unwrap(),
            Some(bytes) => {
                // The entry for `mine` is lost with the rest: its pin is not a pairing's, so
                // only the pairing is held.
                std::fs::write(provenance(&fx), bytes).unwrap();
            }
        }
        let damaged = std::fs::read(provenance(&fx)).ok();
        fx.journal.recover().unwrap();

        let MigrationState::Present(done) = record(&fx) else {
            panic!("{case}: a migration record");
        };
        assert_eq!(done.phase, Phase::Complete, "{case}");
        assert_eq!(done.held.len(), 1, "{case}");
        assert_eq!(done.held[0].alias, "srv");
        assert!(done.pairings.is_empty(), "{case}");
        assert_eq!(
            std::fs::read(provenance(&fx)).ok(),
            damaged,
            "{case}: the old provenance was changed or removed while something is held"
        );
        assert!(
            roster_aliases(&fx).contains(&"srv".to_owned()),
            "{case}: a held pin was deleted"
        );
        assert_eq!(unknown_for(&fx, 3), Some(Component::Migration), "{case}");
        assert!(!fx.admitted(3), "{case}");
        assert!(
            pairing_of(&fx, 3).is_none() && !fx.journal.any_paired(),
            "{case}"
        );
        assert_eq!(
            fx.journal.grant(&id(1)).unwrap().unwrap().state,
            GrantState::Cancelled,
            "{case}: the held grant carries authority"
        );
        // A ceremony or a manual pin naming it is refused.
        fx.pending(2, "srv", 3);
        assert_eq!(fx.journal.begin_proving(&id(2)).unwrap(), None, "{case}");
        assert!(matches!(
            fx.journal.pin_operator("srv", &pinned(3)),
            Err(JournalError::Conflict(_))
        ));
        assert!(
            fx.admitted(4),
            "{case}: an unrelated pin is decided on its own"
        );

        // The explicit resolution: revoke removes both owners and releases the hold.
        assert!(matches!(
            fx.journal.revoke("srv"),
            Ok(RevokeOutcome::Removed {
                operator_pin: true,
                ..
            })
        ));
        assert_eq!(roster_aliases(&fx), ["mine"], "{case}");
        let MigrationState::Present(after) = record(&fx) else {
            panic!("{case}: a migration record");
        };
        assert!(after.held.is_empty(), "{case}");
        assert!(
            !provenance(&fx).exists(),
            "{case}: resolved provenance was kept"
        );
        assert!(matches!(
            authority::standing(fx.ws(), &peer(3)),
            Standing::Absent(_)
        ));
    }
}

/// W4 at the **actual** parent-directory sync, at each file the migration writes (the
/// recorded intent, the journal, the removal's begun marker, the roster, its post-image
/// record, the complete marker, the removal of the old provenance): while the sync keeps failing, the pairing's peer is unknown and a retry
/// refuses at the barrier; an unrelated operator pin stays confirmed and admitted; the
/// healed retry finishes the migration and admits the pairing exactly.
#[test]
fn a_failed_directory_sync_at_each_migration_file_keeps_the_pairing_unknown_until_it_succeeds() {
    for (skip, file) in [
        (1, "the recorded intent"),
        (2, "the journal"),
        (3, "the removal's begun marker"),
        (4, "the roster"),
        (5, "the roster's post-image record"),
        (6, "the complete marker"),
        (7, "the provenance removal"),
    ] {
        let fx = Fx::new();
        operator_owned(&fx, "mine", 4);
        in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
        let tuple = fx.journal.grant(&id(1)).unwrap().unwrap().tuple();
        let rustain = fx.rustain();
        dir_sync_fault::inject_after(&rustain, skip, None);
        let error = fx.journal.recover().unwrap_err();
        assert!(
            matches!(
                error,
                JournalError::Write(_) | JournalError::DurabilityUnknown(_)
            ),
            "{file}: {error:?}"
        );
        // The fault stays active across the retry and across every decision.
        for attempt in 0..2 {
            assert!(
                matches!(
                    fx.journal.recover(),
                    Err(JournalError::DurabilityUnknown(_))
                ),
                "{file}, attempt {attempt}: a retry consumed what was not durable"
            );
            assert!(
                !fx.admitted(3)
                    && matches!(authority::standing(fx.ws(), &peer(3)), Standing::Unknown(_)),
                "{file}: the pairing's peer was admitted on undurable files"
            );
            assert!(
                !fx.admitted(4),
                "{file}: an independent pin was admitted over a failed barrier"
            );
        }
        dir_sync_fault::heal(&rustain);
        fx.journal.recover().unwrap();
        if skip == 3 {
            // The removal's begun marker reached the file and was not confirmed: the healed
            // retry cannot tell whether the removal was made, so it is not made, and the pin
            // is held for the operator's decision.
            assert_eq!(pairing_of(&fx, 3), None, "{file}");
            assert_eq!(unknown_for(&fx, 3), Some(Component::Migration), "{file}");
            assert_eq!(roster_aliases(&fx), ["mine", "srv"], "{file}");
        } else {
            assert_eq!(pairing_of(&fx, 3).as_ref(), Some(&tuple), "{file}");
            assert_eq!(roster_aliases(&fx), ["mine"], "{file}");
        }
        assert!(fx.admitted(4), "{file}");
    }
}

/// A migration record this build does not read (newer, unreadable), a journal a newer build
/// wrote, a complete record beside a journal an older build rewrote, and a journal deleted
/// mid-migration are refused: nothing is authorised from them and nothing is rewritten.
#[test]
fn a_newer_unreadable_or_inconsistent_migration_state_is_refused_never_reinterpreted() {
    // A record of a newer version, and one that is not JSON: unknown for everyone.
    for (case, body) in [
        (
            "newer",
            r#"{"version":3,"phase":"complete","pairings":[],"held":[]}"#,
        ),
        (
            "unreleased-intent",
            r#"{"version":1,"phase":"intent","pairings":[],"held":[]}"#,
        ),
        ("unreadable", "{not json"),
    ] {
        let fx = Fx::new();
        fx.independent("mine", 4);
        fx.pending(1, "srv", 3);
        std::fs::write(migration::path_for(&fx.config()), body).unwrap();
        let before = all_bytes(&fx);
        assert_eq!(unknown_for(&fx, 4), Some(Component::Migration), "{case}");
        assert!(!fx.admitted(4), "{case}");
        assert!(matches!(
            fx.journal.recover(),
            Err(JournalError::Unreadable(_))
        ));
        assert!(matches!(
            fx.journal.pin_operator("other", &pinned(6)),
            Err(JournalError::Unreadable(_))
        ));
        assert!(matches!(
            fx.journal.revoke("mine"),
            Err(JournalError::Unreadable(_))
        ));
        assert_eq!(all_bytes(&fx), before, "{case}: a refusal wrote");
    }

    // A journal a newer build wrote.
    let fx = Fx::new();
    fx.independent("mine", 4);
    fx.pending(1, "srv", 3);
    let text = std::fs::read_to_string(&fx.journal.path).unwrap();
    std::fs::write(
        &fx.journal.path,
        text.replace("\"format\": 1", "\"format\": 2"),
    )
    .unwrap();
    assert_eq!(unknown_for(&fx, 4), Some(Component::Ledger));
    assert!(matches!(
        fx.journal.recover(),
        Err(JournalError::Unreadable(why)) if why.contains("newer build")
    ));

    // A complete record beside a journal an older build rewrote in its own format.
    let fx = Fx::new();
    in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
    fx.journal.recover().unwrap();
    rewind_ledger(&fx);
    assert!(matches!(
        fx.journal.recover(),
        Err(JournalError::Unreadable(why)) if why.contains("older build rewrote")
    ));
    assert_eq!(unknown_for(&fx, 3), Some(Component::Migration));

    // A journal deleted while the migration was recorded but not complete.
    let fx = Fx::new();
    in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
    crash::stop_after(&fx.config(), "intent");
    assert!(fx.journal.recover().is_err());
    std::fs::remove_file(&fx.journal.path).unwrap();
    assert!(matches!(
        fx.journal.recover(),
        Err(JournalError::Unreadable(why)) if why.contains("journal is gone")
    ));
    assert!(!fx.admitted(3), "a pin whose journal is gone was admitted");
}

/// An owed revoke of the earlier build is settled **first** and by that build's rule (a pin
/// the operator owned stays), so the migration never crosses a fence: the revoked pairing
/// is not carried over.
#[test]
fn an_owed_revoke_of_the_earlier_build_is_settled_before_the_migration_by_its_own_rule() {
    let fx = Fx::new();
    operator_owned(&fx, "mine", 4);
    in_the_shared_roster_era_all(
        &fx,
        &[
            (1, "srv", 3, Owner::Ceremony),
            (2, "keep", 5, Owner::OperatorToo),
        ],
    );
    // Both aliases were revoked (their grants ended) and their removals are still owed.
    let mut ledger = fx.journal.load().unwrap();
    ledger.revoke(Some("srv"), Some(peer(3).as_str()));
    ledger.revoke(Some("keep"), Some(peer(5).as_str()));
    fx.journal.save(&ledger).unwrap();
    fx.journal.recover().unwrap();
    assert_eq!(
        roster_aliases(&fx),
        ["keep", "mine"],
        "the ceremony-only pin went with its revoke; the operator-owned one stayed"
    );
    assert!(!fx.journal.any_paired());
    let MigrationState::Present(done) = record(&fx) else {
        panic!("a migration record");
    };
    assert!(done.pairings.is_empty() && done.held.is_empty());
}

// ── U262-02: an owed revoke never deletes what the old record cannot prove ──────────────

/// An owed revoke of the earlier build covers a pin the operator also owns, and the record
/// that says so is missing or unreadable: nothing can tell the pairing's pin from the
/// operator's, so the pin is **held** (unknown until a `peer revoke`), never removed.
#[test]
fn an_owed_revoke_whose_provenance_is_missing_or_unreadable_holds_its_pin_and_deletes_nothing() {
    for damage in ["missing", "unreadable"] {
        let fx = Fx::new();
        operator_owned(&fx, "mine", 4);
        in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::OperatorToo);
        let mut ledger = fx.journal.load().unwrap();
        ledger.revoke(Some("srv"), Some(peer(3).as_str()));
        fx.journal.save(&ledger).unwrap();
        match damage {
            "missing" => std::fs::remove_file(provenance(&fx)).unwrap(),
            _ => std::fs::write(provenance(&fx), "{ not json").unwrap(),
        }
        fx.journal.recover().unwrap();
        assert_eq!(
            roster_aliases(&fx),
            ["mine", "srv"],
            "{damage}: a pin the old record could not classify was deleted"
        );
        assert!(
            !fx.admitted(3) && unknown_for(&fx, 3) == Some(Component::Migration),
            "{damage}: the held pin was decided"
        );
        assert!(fx.admitted(4), "{damage}: an unrelated pin was lost");
        let MigrationState::Present(done) = record(&fx) else {
            panic!("a migration record");
        };
        assert_eq!(done.held.len(), 1, "{damage}");
        assert!(done.held[0].ceremony.is_none());
        // `peer revoke` resolves it: both owners go.
        assert!(matches!(
            fx.journal.revoke("srv"),
            Ok(RevokeOutcome::Removed {
                operator_pin: true,
                ..
            })
        ));
        assert_eq!(roster_aliases(&fx), ["mine"], "{damage}");
        assert!(matches!(
            authority::standing(fx.ws(), &peer(3)),
            Standing::Absent(_)
        ));
    }
}

/// A crash between the roster removal and the end of the migration, and then a roster that
/// moved on (a successor wrote the same alias and key and something else changed): the
/// replay removes nothing on the old plan. Matching only the alias and key would remove the
/// successor's pin.
#[test]
fn a_replay_never_removes_a_successor_pin_from_a_roster_that_moved_on() {
    let fx = Fx::new();
    in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
    crash::stop_after(&fx.config(), "pin");
    assert!(fx.journal.recover().is_err());
    assert!(
        roster_aliases(&fx).is_empty(),
        "premise: the ceremony-only pin was removed before the crash"
    );
    // The operator pins the same alias and key again, and another peer.
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(3)).unwrap();
    pin_peer_in_workspace_config(&fx.config(), "later", &pinned(6)).unwrap();
    fx.journal.recover().unwrap();
    assert_eq!(
        roster_aliases(&fx),
        ["later", "srv"],
        "the replay removed a pin written after the plan"
    );
    assert!(matches!(record(&fx), MigrationState::Present(r) if r.phase == Phase::Complete));
    assert_eq!(
        unknown_for(&fx, 3),
        Some(Component::Migration),
        "a pin that could not be bound to the planned write was not held"
    );
}

/// What an owed revoke covers and the roster no longer matches the plan for (someone edited
/// it between the intent and its replay): the pin stays, and is held, not silently kept as
/// if the revoke were done.
#[test]
fn an_owed_removal_the_roster_moved_away_from_is_held_not_dropped() {
    let fx = Fx::new();
    in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
    let mut ledger = fx.journal.load().unwrap();
    ledger.revoke(Some("srv"), Some(peer(3).as_str()));
    fx.journal.save(&ledger).unwrap();
    crash::stop_after(&fx.config(), "ledger");
    assert!(fx.journal.recover().is_err());
    // The roster changes after the plan was made and before the removal.
    pin_peer_in_workspace_config(&fx.config(), "edited", &pinned(6)).unwrap();
    fx.journal.recover().unwrap();
    assert!(
        roster_aliases(&fx).contains(&"srv".to_owned()),
        "a pin was removed on a plan the roster had moved away from"
    );
    assert_eq!(unknown_for(&fx, 3), Some(Component::Migration));
}

// ── U262-02 (round 2): refuse or hold, never reconcile ─────────────────────────────────

/// An intent that wants a pin removed and carries no roster image (written before the image
/// existed) is refused, never committed with the removal skipped: the pairing stays unknown,
/// the roster is untouched, and no completion marker is written.
#[test]
fn an_intent_that_wants_a_pin_removed_but_has_no_roster_image_is_refused() {
    let fx = Fx::new();
    in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
    crash::stop_after(&fx.config(), "intent");
    assert!(fx.journal.recover().is_err());
    let path = migration::path_for(&fx.config());
    let mut doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(
        doc["pairings"][0]["remove_pin"].as_bool().unwrap(),
        "premise"
    );
    doc.as_object_mut().unwrap().remove("roster");
    std::fs::write(&path, doc.to_string()).unwrap();
    for _ in 0..2 {
        assert!(matches!(
            fx.journal.recover(),
            Err(JournalError::Unreadable(why)) if why.contains("no image of the roster")
        ));
    }
    assert_eq!(roster_aliases(&fx), ["srv"], "the roster was touched");
    assert!(matches!(record(&fx), MigrationState::Present(r) if r.phase == Phase::Intent));
    assert!(!fx.admitted(3));
}

/// A crash after the removal was begun, and before it was recorded as done: the replay finds
/// the pin still there and cannot tell never-removed from removed-and-put-back, so it
/// removes nothing and holds it. A roster that moved before the removal holds the retained
/// ceremony-only pin too.
#[test]
fn a_replay_that_cannot_bind_a_pin_to_the_original_write_holds_it_and_deletes_nothing() {
    let fx = Fx::new();
    in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
    crash::stop_after(&fx.config(), "applying");
    assert!(fx.journal.recover().is_err());
    assert_eq!(
        roster_aliases(&fx),
        ["srv"],
        "premise: crashed before the removal"
    );
    fx.journal.recover().unwrap();
    assert_eq!(
        roster_aliases(&fx),
        ["srv"],
        "a replay deleted a pin it could not bind"
    );
    assert_eq!(unknown_for(&fx, 3), Some(Component::Migration));
    assert!(matches!(
        fx.journal.revoke("srv"),
        Ok(RevokeOutcome::Removed {
            operator_pin: true,
            ..
        })
    ));
    assert!(roster_aliases(&fx).is_empty());

    // The roster moved between the intent and the removal: the retained pin is held.
    let fx = Fx::new();
    in_the_shared_roster_era(&fx, 1, "srv", 3, Owner::Ceremony);
    crash::stop_after(&fx.config(), "ledger");
    assert!(fx.journal.recover().is_err());
    pin_peer_in_workspace_config(&fx.config(), "edited", &pinned(6)).unwrap();
    fx.journal.recover().unwrap();
    assert_eq!(roster_aliases(&fx), ["edited", "srv"]);
    assert_eq!(
        unknown_for(&fx, 3),
        Some(Component::Migration),
        "a retained ceremony-only pin was left decided over a roster that moved"
    );
}
