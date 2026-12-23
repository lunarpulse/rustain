//! Story 26.2, round 7 batch D (R8b, owner decisions 42=A and 43=A): the witnesses of durable
//! pin provenance. Real files, the real roster lock, failures injected at the **actual**
//! directory sync or by refusing the directory's writes, a second process creating the first
//! journal, and the operator surface (`peer reaffirm`) driven through its real transaction.
//!
//! A pin is judged by who owns it: the operator (an explicit `peer add`, a `reaffirm`, or a
//! pin stamped when provenance was first initialized in a workspace that never paired), a
//! pairing (an exact authority tuple), or nobody on record.

use super::round6_tests::{Fx, id, key_bytes, peer, pinned};
use super::round8_tests::run_scenario;
use super::*;
use crate::adapters::peer_authority::p2p_config::{dir_sync_fault, pin_peer_in_workspace_config};
use crate::adapters::peer_authority::{self as authority, Component, Standing, Unconfirmed, trace};
use crate::adapters::peer_authority::pin_provenance::{self, ProvenanceState};
use crate::domain::services::peer_dial::PeerDialVerdict;
use crate::infrastructure::runtime::peer_bridge::run_cli_reaffirm;

fn write_roster(fx: &Fx, pins: &[(&str, u8)]) {
    let agents: Vec<String> = pins
        .iter()
        .map(|(alias, seed)| {
            format!(
                r#""{alias}":{{"pinnedKey":{{"alg":"EdDSA","x":"{}"}}}}"#,
                pinned(*seed).x
            )
        })
        .collect();
    std::fs::create_dir_all(fx.rustain()).unwrap();
    std::fs::write(
        fx.config(),
        format!(r#"{{"agents":{{{}}}}}"#, agents.join(",")),
    )
    .unwrap();
}

/// A pin written by a writer that records no provenance (an older `peer add`).
fn older_writer_pin(fx: &Fx, alias: &str, seed: u8) {
    let lock = P2pConfigWriteLock::acquire(&fx.config()).unwrap();
    pin_peer_locked(&fx.config(), alias, &pinned(seed), &lock).unwrap();
}

fn store(fx: &Fx) -> ProvenanceState {
    pin_provenance::load(&pin_provenance::path_for(&fx.config()))
}

fn store_bytes(fx: &Fx) -> Option<Vec<u8>> {
    std::fs::read(pin_provenance::path_for(&fx.config())).ok()
}

/// `(operator, ceremony claims)` recorded for exactly this alias and key.
fn owners(fx: &Fx, alias: &str, seed: u8) -> Option<(bool, usize)> {
    store(fx)
        .owners(alias, peer(seed).as_str())
        .map(|owners| (owners.operator, owners.ceremonies.len()))
}

fn standing(fx: &Fx, seed: u8) -> Standing {
    authority::standing(fx.ws(), &peer(seed))
}

fn is_independent(fx: &Fx, seed: u8) -> bool {
    matches!(standing(fx, seed), Standing::Independent { .. })
}

fn is_pairing(fx: &Fx, seed: u8) -> bool {
    matches!(standing(fx, seed), Standing::Pairing { .. })
}

fn unknown_because(fx: &Fx, seed: u8) -> Option<Unconfirmed> {
    match standing(fx, seed) {
        Standing::Unknown(why) => Some(why),
        _ => None,
    }
}

fn pin_on_roster(fx: &Fx, alias: &str, seed: u8) -> bool {
    matches!(&authority::roster(fx.ws()), P2pConfigState::Present(peers)
        if peers.iter().any(|p| p.id == alias && p.pinned_identity() == Some(peer(seed))))
}

/// No revoke is owed any more.
fn nothing_owed(fx: &Fx) -> bool {
    match fx.journal.snapshot().unwrap().ledger {
        LedgerState::Present(ledger) => ledger.revoking().is_empty(),
        _ => false,
    }
}

fn a_committed_pairing(fx: &Fx, n: u8, alias: &str, seed: u8) {
    fx.pending(n, alias, seed);
    assert_eq!(fx.journal.commit(&id(n)).unwrap(), GrantState::Committed);
}

// ── 42=A: initialization and the one-time stamp ─────────────────────────────────────

/// A released-build workspace: pins on the roster, no journal, no provenance. The first
/// authority use stamps every existing alias/key operator-owned in one durable record, and
/// the stamp outlives the first journal: the pins stay the operator's through a pairing
/// and a restart, with nothing for the operator to do.
#[test]
fn a_populated_workspace_is_stamped_operator_owned_at_its_first_use_and_stays_so() {
    let fx = Fx::new();
    write_roster(&fx, &[("mine", 4), ("also", 5)]);
    assert!(matches!(store(&fx), ProvenanceState::Absent), "premise");
    assert!(
        fx.admitted(4),
        "no journal: the pin admits as the operator's"
    );
    assert_eq!(owners(&fx, "mine", 4), Some((true, 0)));
    assert_eq!(owners(&fx, "also", 5), Some((true, 0)));

    // The first journal ever, and a restart (a fresh journal object over the same files).
    a_committed_pairing(&fx, 1, "srv", 3);
    assert!(PairJournal::for_workspace(fx.ws()).exists());
    for seed in [4, 5] {
        assert!(
            is_independent(&fx, seed),
            "an existing pin is still the operator's beside a journal: {:?}",
            standing(&fx, seed)
        );
    }
    assert!(is_pairing(&fx, 3), "control: the pairing is a pairing");
}

/// The same upgrade where the first journal comes **before** any authority use: the first
/// journal's creation initializes the store from the pins that are there, under its lock.
#[test]
fn the_first_journal_stamps_the_existing_pins_before_it_exists() {
    let fx = Fx::new();
    write_roster(&fx, &[("mine", 4)]);
    assert!(store_bytes(&fx).is_none(), "premise: nothing initialized");
    fx.pending(1, "srv", 3);
    assert_eq!(owners(&fx, "mine", 4), Some((true, 0)));
    assert!(fx.admitted(4) && is_independent(&fx, 4));
}

/// An **empty** roster records that initialization ran: a pin that appears afterwards by
/// hand is not retroactively stamped when the first journal comes (no restamping), and it
/// is never deleted: it is unknown beside the journal.
#[test]
fn an_empty_workspace_records_that_initialization_ran_and_never_restamps() {
    let fx = Fx::new();
    write_roster(&fx, &[]);
    assert!(!fx.admitted(4), "an empty roster admits nobody");
    assert!(
        matches!(store(&fx), ProvenanceState::Present(_)),
        "the marker is durable even though there was nothing to stamp"
    );
    write_roster(&fx, &[("late", 4)]);
    assert!(
        fx.admitted(4),
        "no journal yet: an unrecorded pin is the operator's"
    );
    fx.pending(1, "srv", 3);
    assert!(
        pin_on_roster(&fx, "late", 4),
        "an ambiguous pin is never silently deleted"
    );
    assert!(!fx.admitted(4), "the marker prevented the stamp");
    assert!(owners(&fx, "late", 4).is_none());
}

/// Interrupted initialization, **after** the rename: the marker is visible and its
/// directory sync failed. That decision admits nothing; the retry confirms the same bytes
/// (it never rewrites them) and admits; a restart agrees.
#[test]
fn an_initialization_whose_directory_sync_fails_admits_nothing_until_it_is_durable() {
    let fx = Fx::new();
    write_roster(&fx, &[("mine", 4)]);
    dir_sync_fault::inject(&fx.rustain(), Some(1));
    let first = fx.verdict(4);
    assert!(
        matches!(first, PeerDialVerdict::Refuse(_)),
        "an undurable stamp admitted its pin: {first:?}"
    );
    let visible = store_bytes(&fx).expect("the marker was renamed into place");
    dir_sync_fault::heal(&fx.rustain());
    assert!(fx.admitted(4), "the retry admits");
    assert_eq!(
        store_bytes(&fx).as_deref(),
        Some(visible.as_slice()),
        "the retry is idempotent: it does not rewrite what is there"
    );
    let restarted = PairJournal::for_workspace(fx.ws());
    assert!(restarted.snapshot().is_ok());
    assert_eq!(
        authority::admission(fx.ws(), &peer(4)),
        PeerDialVerdict::Admit,
        "a restart agrees"
    );
}

/// Interrupted initialization **before** the rename: the directory refuses the write
/// altogether. Nothing is initialized and nothing is admitted on a guess; once the
/// directory takes writes again the retry stamps exactly once.
#[cfg(unix)]
#[test]
fn an_initialization_that_cannot_write_admits_nothing_and_the_retry_stamps_once() {
    use std::os::unix::fs::PermissionsExt as _;
    let fx = Fx::new();
    write_roster(&fx, &[("mine", 4)]);
    drop(P2pConfigWriteLock::acquire(&fx.config()).unwrap());
    let roster = std::fs::read(fx.config()).unwrap();
    let dir = fx.rustain();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let verdict = fx.verdict(4);
    let written = store_bytes(&fx);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        matches!(verdict, PeerDialVerdict::Refuse(_)),
        "a store that could not be written admitted its pin: {verdict:?}"
    );
    assert!(written.is_none(), "nothing was initialized");
    assert_eq!(
        std::fs::read(fx.config()).unwrap(),
        roster,
        "roster untouched"
    );
    assert!(fx.admitted(4));
    assert_eq!(owners(&fx, "mine", 4), Some((true, 0)));
}

/// An unreadable store is unknown until repaired, and **never overwritten**: no decision,
/// no operator pin, no journal write replaces it, and no pin is written beside it.
#[test]
fn an_unreadable_store_fails_closed_and_is_never_overwritten() {
    let fx = Fx::new();
    write_roster(&fx, &[("mine", 4)]);
    std::fs::write(pin_provenance::path_for(&fx.config()), "{ damaged").unwrap();
    assert!(!fx.admitted(4));
    assert_eq!(
        unknown_because(&fx, 4).map(|why| why.component),
        Some(Component::Provenance)
    );
    assert!(pin_peer_in_workspace_config(&fx.config(), "new", &pinned(6)).is_err());
    assert!(
        !pin_on_roster(&fx, "new", 6),
        "no pin beside an unreadable store"
    );
    assert!(
        fx.journal
            .begin_pending(id(1), "srv", key_bytes(3))
            .is_err()
    );
    assert_eq!(
        store_bytes(&fx).as_deref(),
        Some(b"{ damaged".as_slice()),
        "the damaged record is the evidence and is kept"
    );
}

/// The first journal is created by **another process** while a decision that began before
/// it is held at the point before its lock. The creation stamped the pin under the lock, so
/// the decision that follows finds the operator's pin owned (never unknown) and the
/// pairing a pairing.
#[test]
fn a_first_journal_created_while_a_decision_waits_leaves_the_operators_pin_owned() {
    let fx = Fx::new();
    write_roster(&fx, &[("mine", 4)]);
    let ws = fx.ws().to_path_buf();
    trace::before_lock(fx.ws(), move || run_scenario(&ws, "first-ceremony"));
    let judged = authority::standing(fx.ws(), &peer(4));
    assert!(
        matches!(judged, Standing::Independent { .. }),
        "the decision after the first journal judged the pin: {judged:?}"
    );
    assert!(fx.journal.exists(), "premise: the other process created it");
    assert!(is_pairing(&fx, 3));
    assert_eq!(owners(&fx, "mine", 4), Some((true, 0)));
}

// ── 43=A: judgement ─────────────────────────────────────────────────────────────────

/// A hand-edited pin and one an older `peer add` wrote are admitted while no journal has
/// ever existed (nothing could have claimed them) and are **unknown** beside one: kept,
/// not deleted, and the refusal names the command that settles it. A fully joined
/// committed tuple is a pairing.
#[test]
fn a_pin_without_an_owner_admits_with_no_journal_and_is_unknown_with_one() {
    let fx = Fx::new();
    write_roster(&fx, &[("seed", 7)]);
    assert!(fx.admitted(7), "initialize");
    write_roster(&fx, &[("seed", 7), ("hand", 5)]);
    older_writer_pin(&fx, "old", 6);
    assert!(fx.admitted(5), "hand-edited, no journal");
    assert!(fx.admitted(6), "older writer, no journal");

    a_committed_pairing(&fx, 1, "srv", 3);
    for (alias, seed) in [("hand", 5), ("old", 6)] {
        let why = unknown_because(&fx, seed).unwrap_or_else(|| {
            panic!("{alias} beside a journal: {:?}", standing(&fx, seed));
        });
        assert_eq!(why.component, Component::Provenance);
        assert!(
            why.reason
                .contains(&format!("rustain peer reaffirm {alias}")),
            "the refusal names the command: {}",
            why.reason
        );
        assert!(!fx.admitted(seed));
        assert!(pin_on_roster(&fx, alias, seed), "{alias} was deleted");
    }
    assert!(
        is_independent(&fx, 7),
        "the stamped pin is still the operator's"
    );
    assert!(
        is_pairing(&fx, 3),
        "a joined committed tuple establishes a pairing"
    );
}

/// A journal that already exists when provenance is first initialized is **not** stamped over:
/// the marker is recorded, every provenance-less pin stays unknown and is kept, a fully
/// joined committed tuple still establishes a pairing, and the operator's reaffirm is the
/// way out.
#[test]
fn a_journal_that_predates_provenance_is_never_stamped_over() {
    let fx = Fx::new();
    a_committed_pairing(&fx, 1, "srv", 3);
    older_writer_pin(&fx, "hand", 5);
    // The journal is older than the store: what an earlier build left behind.
    std::fs::remove_file(pin_provenance::path_for(&fx.config())).unwrap();
    assert!(matches!(store(&fx), ProvenanceState::Absent), "premise");
    assert!(!fx.admitted(5), "an unprovenanced pin beside a journal");
    assert!(
        matches!(store(&fx), ProvenanceState::Present(_)),
        "initialization is recorded"
    );
    assert!(owners(&fx, "hand", 5).is_none(), "the pin was stamped over");
    assert!(pin_on_roster(&fx, "hand", 5), "the pin was deleted");
    assert!(
        is_pairing(&fx, 3),
        "a current joined committed tuple establishes the pairing without an entry"
    );
    let (result, out) = reaffirm(&fx, "hand", true, "y\n");
    result.unwrap_or_else(|error| panic!("{error}: {out}"));
    assert!(is_independent(&fx, 5));
}

/// The pairing's claim is durable **before** its pin can appear: a claim whose write fails
/// at its directory sync leaves no pin, and the retry writes the claim and then the pin.
#[test]
fn a_ceremony_claim_that_cannot_be_made_durable_leaves_no_pin() {
    let fx = Fx::new();
    fx.pending(1, "srv", 3);
    fx.journal.stage_commit(&id(1)).unwrap();
    // Recovery's syncs: the barrier, the route, then the claim.
    dir_sync_fault::inject_after(&fx.rustain(), 2, Some(1));
    assert!(fx.journal.recover().is_err());
    dir_sync_fault::heal(&fx.rustain());
    assert!(
        !pin_on_roster(&fx, "srv", 3),
        "a pin appeared before its claim was durable"
    );
    assert!(!fx.admitted(3));
    fx.journal.recover().unwrap();
    assert!(pin_on_roster(&fx, "srv", 3));
    assert_eq!(owners(&fx, "srv", 3), Some((false, 1)));
    assert!(is_pairing(&fx, 3));
}

/// A ceremony claim whose journal was deleted stays non-independent, through a restart and
/// through the creation of a new journal (no restamping), while the operator's own pin of
/// the same key is unaffected by the loss.
#[test]
fn a_pairing_pin_whose_journal_was_deleted_is_never_independent() {
    let fx = Fx::new();
    fx.independent("mine", 4);
    a_committed_pairing(&fx, 1, "srv", 3);
    a_committed_pairing(&fx, 2, "own", 5);
    pin_peer_in_workspace_config(&fx.config(), "own", &pinned(5)).unwrap();
    assert!(is_pairing(&fx, 3));

    std::fs::remove_file(fx.rustain().join("p2p-pairing.json")).unwrap();
    for _ in 0..2 {
        // The second pass is "after a restart": nothing is cached.
        assert!(
            unknown_because(&fx, 3).is_some_and(|why| why.component == Component::Provenance),
            "{:?}",
            standing(&fx, 3)
        );
        assert!(!fx.admitted(3));
    }
    assert!(is_independent(&fx, 4), "the operator's own pin");
    assert!(
        is_independent(&fx, 5),
        "an independent owner survives the journal's loss"
    );

    // A journal created afterwards does not restamp the ceremony's pin.
    fx.pending(3, "third", 8);
    assert!(!fx.admitted(3), "restamped by the new journal");
    assert!(owners(&fx, "srv", 3).is_some_and(|(operator, _)| !operator));
}

/// A committed claim whose reach changed or cannot be read never becomes independent merely
/// because its join failed.
#[test]
fn a_pairing_pin_whose_route_changed_or_cannot_be_read_is_never_independent() {
    let fx = Fx::new();
    a_committed_pairing(&fx, 1, "srv", 3);
    assert!(is_pairing(&fx, 3));
    // Changed: a hand edit gives the saved route another revision (the address is the same).
    let mut routes: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fx.reach()).unwrap()).unwrap();
    fn change_revisions(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(map) => {
                if let Some(rev) = map.get_mut("rev") {
                    *rev = serde_json::json!("rev:edited-by-hand");
                }
                map.values_mut().for_each(change_revisions);
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(change_revisions),
            _ => {}
        }
    }
    change_revisions(&mut routes);
    std::fs::write(fx.reach(), serde_json::to_vec(&routes).unwrap()).unwrap();
    assert!(!is_pairing(&fx, 3));
    assert!(
        !is_independent(&fx, 3),
        "a changed route made the pairing's pin independent"
    );
    assert!(!fx.admitted(3));

    let fx = Fx::new();
    a_committed_pairing(&fx, 1, "srv", 3);
    std::fs::write(fx.reach(), "{ damaged").unwrap();
    assert!(
        !is_independent(&fx, 3),
        "an unreadable route made the pairing's pin independent"
    );
    assert!(!fx.admitted(3));
}

/// A pairing never takes over a pin that is already the operator's, and `Committing` does
/// not suppress an independent matching pin; the same ceremony over a pin nobody owns is
/// not admitted until its marker.
#[test]
fn committing_does_not_suppress_an_independent_matching_pin() {
    let fx = Fx::new();
    fx.independent("srv", 3);
    fx.independent("other", 4);
    // Crash image: the route and the pin written, the committed marker not.
    let crash_after_the_pin = |n: u8, alias: &str, seed: u8| {
        fx.pending(n, alias, seed);
        fx.journal.stage_commit(&id(n)).unwrap();
        fx.journal.fail_saves(0, false);
        assert!(matches!(fx.journal.recover(), Err(JournalError::Write(_))));
        fx.journal.heal_saves();
        assert_eq!(
            fx.journal.grant(&id(n)).unwrap().unwrap().state,
            GrantState::Committing
        );
    };
    crash_after_the_pin(1, "srv", 3);
    assert!(
        is_independent(&fx, 3),
        "the operator's pin was suppressed by a ceremony over it: {:?}",
        standing(&fx, 3)
    );
    fx.journal.recover().unwrap();
    assert!(
        is_pairing(&fx, 3),
        "joined: both owners, the pairing's tuple"
    );
    assert_eq!(owners(&fx, "srv", 3), Some((true, 1)));

    crash_after_the_pin(2, "fresh", 5);
    assert!(
        unknown_because(&fx, 5).is_some_and(|why| why.component == Component::Marker),
        "control: a ceremony's own pin waits for its marker: {:?}",
        standing(&fx, 5)
    );
    fx.journal.recover().unwrap();
    assert_eq!(owners(&fx, "fresh", 5), Some((false, 1)));
    assert!(is_pairing(&fx, 5));
}

/// An owed revoke of the **pairing alone** fences the ceremony owner before any removal and
/// never removes an independently owned same-key pin; an explicit operator revoke ends the
/// independent ownership with the pin.
#[test]
fn a_pairing_only_revoke_spares_an_independent_same_key_pin_and_an_operator_revoke_does_not() {
    let fx = Fx::new();
    fx.independent("srv", 3);
    a_committed_pairing(&fx, 1, "srv", 3);
    assert_eq!(owners(&fx, "srv", 3), Some((true, 1)));
    fx.journal.fence_ceremonies(Some("srv"), None).unwrap();
    assert!(
        is_independent(&fx, 3),
        "fenced: the pairing's owner is gone, the operator's is not: {:?}",
        standing(&fx, 3)
    );
    assert_eq!(
        authority::pairing_route_rev(fx.ws(), &peer(3)),
        None,
        "no pairing relay exception once the ceremony is fenced"
    );
    fx.journal.recover().unwrap();
    assert!(
        pin_on_roster(&fx, "srv", 3),
        "settlement removed the operator's pin"
    );
    assert_eq!(owners(&fx, "srv", 3), Some((true, 0)));
    assert!(nothing_owed(&fx));

    // Control: the operator's own revoke removes the pin and the ownership together.
    assert!(matches!(
        fx.journal.revoke("srv").unwrap(),
        RevokeOutcome::Removed { .. }
    ));
    assert!(!pin_on_roster(&fx, "srv", 3));
    assert!(owners(&fx, "srv", 3).is_none());
    assert!(!fx.admitted(3));
}

/// A pairing's pin whose revoke is owed is fenced **before** admission or removal: it is
/// denied at once, after a restart, and while the removal itself is interrupted; the claim
/// is kept until the removal is durable, and recovery then ends both.
#[test]
fn an_owed_revoke_denies_the_pairings_pin_and_keeps_its_claim_until_the_removal_is_durable() {
    let fx = Fx::new();
    a_committed_pairing(&fx, 1, "srv", 3);
    fx.independent("mine", 4);
    assert!(fx.admitted(3) && is_pairing(&fx, 3));
    assert_eq!(owners(&fx, "srv", 3), Some((false, 1)));

    // The operator's revoke recorded its fence and stopped before removing anything.
    fx.journal.fence_revoke(Some("srv"), None).unwrap().unwrap();
    assert!(pin_on_roster(&fx, "srv", 3), "premise: removal still owed");
    assert!(!fx.admitted(3), "an owed revoke admitted the pairing's pin");
    assert!(
        unknown_because(&fx, 3).is_some_and(|why| why.component == Component::Provenance),
        "{:?}",
        standing(&fx, 3)
    );
    // After a restart (fresh journal object, nothing remembered): still denied.
    let restarted = PairJournal::for_workspace(fx.ws());
    assert!(restarted.exists());
    assert!(!fx.admitted(3), "denied again after the restart");
    assert!(
        fx.admitted(4),
        "control: the operator's other pin is untouched"
    );

    // Recovery whose pin removal fails at its directory sync (the barrier is the first sync).
    dir_sync_fault::inject_after(&fx.rustain(), 1, Some(1));
    assert!(restarted.recover().is_err());
    dir_sync_fault::heal(&fx.rustain());
    assert_eq!(
        owners(&fx, "srv", 3),
        Some((false, 1)),
        "the claim was released before the removal was durable"
    );
    assert!(!fx.admitted(3));
    // The retry completes it: the pin, the claim and the owed revoke end together.
    restarted.recover().unwrap();
    assert!(!pin_on_roster(&fx, "srv", 3));
    assert!(owners(&fx, "srv", 3).is_none());
    assert!(nothing_owed(&fx));
    assert!(!fx.admitted(3));
    assert!(fx.admitted(4));
}

// ── 43=A: `peer reaffirm` ───────────────────────────────────────────────────────────

fn reaffirm(fx: &Fx, alias: &str, interactive: bool, answer: &str) -> (anyhow::Result<()>, String) {
    let mut out = Vec::new();
    let mut input = std::io::Cursor::new(answer.as_bytes().to_vec());
    let result = run_cli_reaffirm(
        fx.ws(),
        &fx.config(),
        alias,
        interactive,
        &mut input,
        &mut out,
    );
    (result, String::from_utf8(out).unwrap())
}

/// A BufRead whose first read edits the roster, as another writer would between the card
/// and the confirm.
struct ChangesTheRosterWhenAnswered {
    edit: Option<Box<dyn FnOnce()>>,
    rest: std::io::Cursor<Vec<u8>>,
}

impl std::io::Read for ChangesTheRosterWhenAnswered {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if let Some(edit) = self.edit.take() {
            edit();
        }
        std::io::Read::read(&mut self.rest, buf)
    }
}

impl std::io::BufRead for ChangesTheRosterWhenAnswered {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if let Some(edit) = self.edit.take() {
            edit();
        }
        std::io::BufRead::fill_buf(&mut self.rest)
    }

    fn consume(&mut self, amt: usize) {
        std::io::BufRead::consume(&mut self.rest, amt);
    }
}

fn an_unowned_pin_beside_a_journal(fx: &Fx) {
    write_roster(fx, &[("seed", 7)]);
    assert!(fx.admitted(7));
    write_roster(fx, &[("seed", 7), ("hand", 5)]);
    a_committed_pairing(fx, 1, "srv", 3);
    assert!(!fx.admitted(5), "premise: unknown beside the journal");
}

#[test]
fn reaffirm_shows_the_pinned_fingerprint_and_an_explicit_yes_records_ownership() {
    let fx = Fx::new();
    an_unowned_pin_beside_a_journal(&fx);
    let (result, out) = reaffirm(&fx, "hand", true, "y\n");
    result.unwrap_or_else(|error| panic!("{error}: {out}"));
    assert!(
        out.contains(&crate::domain::models::peer_fingerprint(&peer(5)))
            && out.contains("[y] Confirm"),
        "{out}"
    );
    assert_eq!(owners(&fx, "hand", 5), Some((true, 0)));
    assert!(is_independent(&fx, 5) && fx.admitted(5));
    assert!(pin_on_roster(&fx, "hand", 5));
}

/// Settlement: the pin has an owed revoke and no operator owner. Reaffirming it settles the
/// revoke under the lock (which removes the pin), then puts back **only** the key the
/// operator confirmed and records ownership; the owed revoke is gone, the pairing's route
/// and claim with it.
#[test]
fn reaffirm_settles_an_owed_revoke_and_restores_only_the_confirmed_key() {
    let fx = Fx::new();
    a_committed_pairing(&fx, 1, "srv", 3);
    fx.journal
        .fence_ceremonies(Some("srv"), None)
        .unwrap()
        .unwrap();
    assert!(pin_on_roster(&fx, "srv", 3) && !fx.admitted(3), "premise");
    let (result, out) = reaffirm(&fx, "srv", true, "y\n");
    result.unwrap_or_else(|error| panic!("{error}: {out}"));
    assert!(out.contains("pinned again"), "{out}");
    assert!(nothing_owed(&fx), "the owed revoke was not settled");
    assert!(pin_on_roster(&fx, "srv", 3));
    assert_eq!(owners(&fx, "srv", 3), Some((true, 0)));
    assert!(is_independent(&fx, 3));
    assert_eq!(authority::pairing_route_rev(fx.ws(), &peer(3)), None);
}

#[test]
fn reaffirm_declined_or_without_a_terminal_writes_nothing() {
    let fx = Fx::new();
    an_unowned_pin_beside_a_journal(&fx);
    let (roster, ownership) = (std::fs::read(fx.config()).unwrap(), store_bytes(&fx));
    for (interactive, answer, named) in [
        (true, "n\n", "Cancelled at the confirm"),
        (true, "", "Cancelled at the confirm"),
        (true, "\n", "Cancelled at the confirm"),
        // A terminal-less run must not proceed even when the stream would say yes.
        (false, "y\n", "interactive terminal"),
    ] {
        let (result, out) = reaffirm(&fx, "hand", interactive, answer);
        assert!(result.is_err(), "{answer:?} proceeded: {out}");
        assert!(out.contains(named), "{out}");
        assert_eq!(std::fs::read(fx.config()).unwrap(), roster);
        assert_eq!(store_bytes(&fx), ownership);
        assert!(!fx.admitted(5));
    }
}

/// The key changed between the card and the confirm: refused, nothing conferred on the key
/// that is pinned now, and the successor is not overwritten.
#[test]
fn reaffirm_refuses_a_key_that_changed_after_it_was_shown() {
    let fx = Fx::new();
    an_unowned_pin_beside_a_journal(&fx);
    let ownership = store_bytes(&fx);
    let config = fx.config();
    let mut input = ChangesTheRosterWhenAnswered {
        edit: Some(Box::new(move || {
            let lock = P2pConfigWriteLock::acquire(&config).unwrap();
            remove_peer_locked(&config, "hand", &lock).unwrap();
            pin_peer_locked(&config, "hand", &pinned(9), &lock).unwrap();
        })),
        rest: std::io::Cursor::new(b"y\n".to_vec()),
    };
    let mut out = Vec::new();
    let result = run_cli_reaffirm(fx.ws(), &fx.config(), "hand", true, &mut input, &mut out);
    let out = String::from_utf8(out).unwrap();
    assert!(result.is_err(), "{out}");
    assert!(
        out.contains("changed key is never treated as confirmed"),
        "{out}"
    );
    assert_eq!(store_bytes(&fx), ownership, "ownership was conferred");
    assert!(
        pin_on_roster(&fx, "hand", 9),
        "the successor was overwritten"
    );
    assert!(owners(&fx, "hand", 9).is_none() && owners(&fx, "hand", 5).is_none());
    assert!(!fx.admitted(9));
}

/// Reaffirm refuses, and writes nothing, when the state it must read is unreadable, and
/// for an alias that pins nothing.
#[test]
fn reaffirm_refuses_unreadable_state_and_an_unpinned_alias() {
    let fx = Fx::new();
    an_unowned_pin_beside_a_journal(&fx);
    let (result, out) = reaffirm(&fx, "nobody", true, "y\n");
    assert!(result.is_err() && out.contains("No pinned key"), "{out}");

    std::fs::write(pin_provenance::path_for(&fx.config()), "{ damaged").unwrap();
    let (result, out) = reaffirm(&fx, "hand", true, "y\n");
    assert!(
        result.is_err() && out.contains("could not be read"),
        "{out}"
    );
    assert_eq!(
        store_bytes(&fx).as_deref(),
        Some(b"{ damaged".as_slice()),
        "an unreadable store was overwritten"
    );
}

/// An explicit `peer add` of a new pin records the operator as owner before the pin
/// exists, so the pin is the operator's beside any journal.
#[test]
fn an_explicit_operator_pin_records_ownership_and_survives_the_first_pairing() {
    let fx = Fx::new();
    write_roster(&fx, &[]);
    assert!(!fx.admitted(4));
    pin_peer_in_workspace_config(&fx.config(), "added", &pinned(4)).unwrap();
    assert_eq!(owners(&fx, "added", 4), Some((true, 0)));
    a_committed_pairing(&fx, 1, "srv", 3);
    assert!(is_independent(&fx, 4));
}
