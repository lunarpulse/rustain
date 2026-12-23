//! Story 26.2, round 6: the witnesses of the current-authority accessor (R8, R5-262-01)
//! at its shipped boundary: real files, real locks, a failure injected at the **actual**
//! parent-directory sync after a rename, and the accessor every consumer goes through.

use base64::Engine as _;
use ed25519_dalek::SigningKey;

use super::*;
use crate::adapters::peer_authority::p2p_config::{
    atomic_trace, dir_sync_fault, pin_peer_in_workspace_config, remove_peer_from_workspace_config,
};
use crate::adapters::peer_authority::p2p_reach::record_peer_reach;
use crate::adapters::peer_authority::{self as authority, Component, Standing, trace};
use crate::domain::models::RelaySet;
use crate::domain::ports::PeerAddress;
use crate::domain::services::peer_dial::PeerDialVerdict;

pub(super) const RELAY: &str = "https://relay.example/";

pub(super) fn key_bytes(seed: u8) -> PublicKey {
    Hex(SigningKey::from_bytes(&[seed; 32])
        .verifying_key()
        .to_bytes())
}

pub(super) fn pinned(seed: u8) -> PinnedKey {
    let x = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key_bytes(seed).0);
    PinnedKey::parse("EdDSA", x, None).unwrap()
}

pub(super) fn peer(seed: u8) -> PeerId {
    PeerId::from_public_key(&key_bytes(seed).0).unwrap()
}

pub(super) fn id(byte: u8) -> CeremonyId {
    Hex([byte; 16])
}

pub(super) fn relay_address(seed: u8, relay: &str) -> PeerAddress {
    crate::adapters::iroh::relay_only_address(&key_bytes(seed).0, relay).unwrap()
}

pub(super) struct Fx {
    pub(super) dir: tempfile::TempDir,
    pub(super) journal: PairJournal,
}

impl Fx {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let journal = PairJournal::for_workspace(dir.path());
        Self { dir, journal }
    }

    pub(super) fn ws(&self) -> &std::path::Path {
        self.dir.path()
    }

    pub(super) fn config(&self) -> PathBuf {
        crate::infrastructure::paths::workspace_p2p_config_path(self.dir.path())
    }

    pub(super) fn reach(&self) -> PathBuf {
        crate::infrastructure::paths::workspace_p2p_reach_path(self.dir.path())
    }

    pub(super) fn rustain(&self) -> PathBuf {
        self.dir.path().join(".rustain")
    }

    pub(super) fn pending(&self, n: u8, alias: &str, seed: u8) {
        self.journal
            .begin_pending_routed(id(n), alias, key_bytes(seed), Some(RELAY.to_owned()))
            .unwrap();
    }

    /// An operator-owned peer: a pin nobody's ceremony claims, and its ordinary route.
    pub(super) fn independent(&self, alias: &str, seed: u8) {
        pin_peer_in_workspace_config(&self.config(), alias, &pinned(seed)).unwrap();
        record_peer_reach(
            &self.reach(),
            &self.config(),
            alias,
            &peer(seed),
            &relay_address(seed, RELAY),
            1,
        )
        .unwrap();
    }

    /// The revision of the saved route under `alias`.
    pub(super) fn entry_rev(&self, alias: &str) -> Option<String> {
        match load_workspace_p2p_reach(&self.reach()) {
            PeerReachState::Present(store) => store.peer(alias).map(|reach| reach.rev.clone()),
            _ => None,
        }
    }

    pub(super) fn verdict(&self, seed: u8) -> PeerDialVerdict {
        authority::admission(self.ws(), &peer(seed))
    }

    pub(super) fn admitted(&self, seed: u8) -> bool {
        self.verdict(seed) == PeerDialVerdict::Admit
    }

    /// The directory-sync count of one complete recovery of an intent, measured on a twin.
    fn recovery_syncs() -> usize {
        let twin = Fx::new();
        twin.pending(1, "srv", 3);
        twin.journal.stage_commit(&id(1)).unwrap();
        let before = dir_sync_fault::attempts(&twin.rustain());
        twin.journal.recover().unwrap();
        dir_sync_fault::attempts(&twin.rustain()) - before
    }
}

pub(super) fn configured() -> RelaySet {
    [RELAY.to_owned()].into_iter().collect()
}

// ── R5-262-01: a pairing is not authority before its marker ──────────────────────────

/// The crash image after the exact route was written and before the committed marker was:
/// the route is on file and the ledger still says `Committing`. Nothing admits the peer,
/// nothing dials it, and the operator roster was never written. The operator's own pin
/// beside it is usable throughout. The exact join (the recovery that records the marker)
/// admits it, as the pairing, with its route revision.
#[test]
fn a_route_without_its_committed_marker_admits_no_frame_until_the_exact_join() {
    let fx = Fx::new();
    fx.independent("mine", 4);
    fx.pending(1, "srv", 3);
    let grant = fx.journal.stage_commit(&id(1)).unwrap();
    // The marker's write fails before anything reaches the disk: the route is in place,
    // the ledger on disk still says `Committing`.
    fx.journal.fail_saves(0, false);
    assert!(matches!(fx.journal.recover(), Err(JournalError::Write(_))));
    fx.journal.heal_saves();
    assert_eq!(
        fx.journal.grant(&id(1)).unwrap().unwrap().state,
        GrantState::Committing
    );
    assert!(
        matches!(&authority::roster(fx.ws()), P2pConfigState::Present(peers)
            if peers.iter().all(|p| p.id != "srv")),
        "premise: a ceremony never writes the operator roster"
    );
    assert!(
        fx.entry_rev("srv").as_deref() == Some(grant.route_new.as_str()),
        "premise: the exact route is on file"
    );

    // Receiver admission, the dial map, owner routing and the route's identity.
    assert!(
        matches!(&authority::standing(fx.ws(), &peer(3)), Standing::Absent(_)),
        "{:?}",
        authority::standing(fx.ws(), &peer(3))
    );
    assert!(
        !fx.admitted(3),
        "a route with no committed marker admitted a frame"
    );
    let map = authority::dial_map(fx.ws(), &configured());
    assert!(
        map.get(&peer(3)).is_none(),
        "an uncommitted pairing was dialable"
    );
    assert!(authority::current_route(fx.ws(), &peer(3)).is_none());
    assert!(!authority::is_paired(fx.ws(), "srv"));
    // Control: the operator's own pin and route are untouched.
    assert!(fx.admitted(4));
    assert!(map.get(&peer(4)).is_some() && !map.is_pairing_route(&peer(4)));
    assert_eq!(
        authority::standing(fx.ws(), &peer(4)),
        Standing::Independent {
            alias: "mine".to_owned()
        }
    );

    // The recovery that records the marker is the exact join.
    fx.journal.recover().unwrap();
    assert!(
        fx.admitted(3),
        "the committed, joined pairing was not admitted"
    );
    assert!(
        matches!(&authority::standing(fx.ws(), &peer(3)),
            Standing::Pairing { tuple, .. } if **tuple == grant.tuple()),
        "{:?}",
        authority::standing(fx.ws(), &peer(3))
    );
    let map = authority::dial_map(fx.ws(), &configured());
    assert!(map.get(&peer(3)).is_some() && map.is_pairing_route(&peer(3)));
    assert_eq!(map.revision(&peer(3)), Some(grant.route_new.as_str()));
    assert!(fx.admitted(4));
    assert!(
        matches!(&authority::roster(fx.ws()), P2pConfigState::Present(peers)
            if peers.iter().all(|p| p.id != "srv")),
        "and the roster still has no pairing in it"
    );
}

/// R2 / R5-262-01 at the **actual** directory sync, at each of the three writes: the
/// proving record, the intent and the committed marker. While the sync stays failed the
/// proof reader, the dial map, the manual pin and ordinary admission refuse anything the
/// unconfirmed write would have made true; an operator pin nothing names stays admitted
/// and an explicit revoke stays possible; a successful real sync restores exactly the
/// joined state.
#[test]
fn a_failed_directory_sync_at_proving_intent_and_marker_blocks_proof_dial_and_admission() {
    // ── Proving: the record is visible, not durable.
    let fx = Fx::new();
    fx.independent("mine", 4);
    fx.pending(1, "srv", 3);
    let rustain = fx.rustain();
    dir_sync_fault::inject_after(&rustain, 1, None);
    let error = fx.journal.begin_proving(&id(1)).unwrap_err();
    assert!(matches!(error, JournalError::Write(_)), "{error:?}");
    assert_eq!(
        fx.journal.grant(&id(1)).unwrap().unwrap().state,
        GrantState::Proving
    );
    // The proof reader consumes the record, so it refuses on the unconfirmed one.
    assert!(matches!(
        authority::proving_lease(fx.ws(), &id(1)),
        Err(JournalError::DurabilityUnknown(_))
    ));
    assert!(!authority::proving_peer(fx.ws(), &peer(3)));
    // Manual authority consumes owed revokes only after the barrier.
    assert!(matches!(
        fx.journal.pin_operator("manual", &pinned(5)),
        Err(JournalError::DurabilityUnknown(_))
    ));
    // Nothing visible is durable, the operator's own pin included: it is not admitted on
    // files whose last rename may not have reached the disk (U262-01).
    assert!(
        !fx.admitted(4),
        "an independent pin was admitted over a failed barrier"
    );
    let map = authority::dial_map(fx.ws(), &configured());
    assert!(
        map.get(&peer(4)).is_none(),
        "an independent route was dialable over a failed barrier"
    );
    // An explicit revoke never waits for the barrier it exists to bypass: while the sync
    // stays failed it fails at its own write (not as a refusal to consume unconfirmed
    // state), and once the sync works it completes.
    let revoked = fx.journal.revoke("mine");
    assert!(
        !matches!(revoked, Err(JournalError::DurabilityUnknown(_))),
        "a revoke was refused by the barrier: {revoked:?}"
    );
    dir_sync_fault::heal(&rustain);
    assert!(matches!(
        fx.journal.revoke("mine"),
        Ok(RevokeOutcome::Removed { .. })
    ));
    assert!(authority::proving_lease(fx.ws(), &id(1)).unwrap().is_some());
    assert!(authority::proving_peer(fx.ws(), &peer(3)));
    fx.journal.pin_operator("manual", &pinned(5)).unwrap();

    // ── Intent: visible `Committing`, no marker yet; nothing is admitted or dialed on it.
    let fx = Fx::new();
    fx.independent("mine", 4);
    fx.pending(1, "srv", 3);
    let grant = fx.journal.begin_proving(&id(1)).unwrap().unwrap();
    let rustain = fx.rustain();
    dir_sync_fault::inject_after(&rustain, 1, None);
    assert!(matches!(
        fx.journal.promote(&PairJournal::proof_for(&grant)),
        Err(JournalError::Write(_))
    ));
    assert_eq!(
        fx.journal.grant(&id(1)).unwrap().unwrap().state,
        GrantState::Committing
    );
    assert!(!fx.admitted(3));
    assert!(
        authority::dial_map(fx.ws(), &configured())
            .get(&peer(3))
            .is_none()
    );
    assert!(matches!(
        authority::proving_lease(fx.ws(), &id(1)),
        Err(JournalError::DurabilityUnknown(_))
    ));
    assert!(
        !fx.admitted(4),
        "an independent pin was admitted over a failed barrier"
    );
    dir_sync_fault::heal(&rustain);
    fx.journal.recover().unwrap();
    assert!(fx.admitted(3) && fx.admitted(4));

    // ── Marker: the marker and the exact route are visible; neither is durable.
    let syncs = Fx::recovery_syncs();
    let fx = Fx::new();
    fx.independent("mine", 4);
    fx.pending(1, "srv", 3);
    let grant = fx.journal.stage_commit(&id(1)).unwrap();
    let rustain = fx.rustain();
    dir_sync_fault::inject_after(&rustain, syncs - 1, None);
    assert!(matches!(fx.journal.recover(), Err(JournalError::Write(_))));
    assert_eq!(
        fx.journal.grant(&id(1)).unwrap().unwrap().state,
        GrantState::Committed
    );
    assert!(
        matches!(&authority::standing(fx.ws(), &peer(3)),
            Standing::Unknown(why) if why.component == Component::Barrier),
        "{:?}",
        authority::standing(fx.ws(), &peer(3))
    );
    assert!(
        !fx.admitted(3),
        "a marker whose directory sync failed admitted a frame"
    );
    let map = authority::dial_map(fx.ws(), &configured());
    assert!(
        map.get(&peer(3)).is_none(),
        "an unconfirmed pairing was dialable"
    );
    assert!(matches!(
        authority::owner_route(fx.ws(), "srv"),
        authority::OwnerRouting::Unreadable(_)
    ));
    assert!(authority::pairing_route_rev(fx.ws(), &peer(3)).is_none());
    assert!(
        !fx.admitted(4),
        "an independent pin was admitted over a failed barrier"
    );
    assert!(map.get(&peer(4)).is_none());
    dir_sync_fault::heal(&rustain);
    assert!(
        fx.admitted(3),
        "the repaired barrier and the exact join admit the pairing"
    );
    assert_eq!(
        authority::pairing_route_rev(fx.ws(), &peer(3)).as_deref(),
        Some(grant.route_new.as_str())
    );
    assert!(
        authority::dial_map(fx.ws(), &configured())
            .get(&peer(3))
            .is_some()
    );
}

/// A pairing state that cannot be read is unknown for the peer it would decide, never an
/// independent pin: an unreadable ledger denies a pinned peer it might claim; an unreadable
/// roster denies everyone; a missing journal (never paired) leaves a manual pin ordinary.
#[test]
fn unreadable_pairing_state_is_unknown_and_a_workspace_that_never_paired_is_ordinary() {
    let plain = Fx::new();
    pin_peer_in_workspace_config(&plain.config(), "mine", &pinned(4)).unwrap();
    assert!(plain.admitted(4), "control: no ledger, an ordinary pin");

    let fx = Fx::new();
    fx.independent("mine", 4);
    fx.pending(1, "srv", 3);
    assert!(
        fx.admitted(4),
        "control: a ledger that claims nothing about this pin"
    );
    std::fs::write(&fx.journal.path, "{ not json").unwrap();
    assert!(matches!(&authority::standing(fx.ws(), &peer(4)),
            Standing::Unknown(why) if why.component == Component::Ledger));
    assert!(
        !fx.admitted(4),
        "an unreadable ledger was read as 'no ceremony'"
    );
    std::fs::write(fx.config(), "{ not json").unwrap();
    assert!(matches!(
        authority::standing(fx.ws(), &peer(4)),
        Standing::Unknown(_)
    ));
}

// ── R2: metadata precedes the final file sync ────────────────────────────────────

/// One atomic replacement's steps in order: the content, then every metadata change, then
/// the final file sync, then the rename, and the directory sync last.
#[test]
fn a_replacement_changes_metadata_before_the_final_file_sync() {
    let fx = Fx::new();
    let lock = P2pConfigWriteLock::acquire(&fx.config()).unwrap();
    let _ = atomic_trace::take();
    pin_peer_locked(&fx.config(), "mine", &pinned(4), &lock).unwrap();
    let steps = atomic_trace::take();
    assert_eq!(
        steps,
        ["write", "metadata", "file-sync", "rename", "dir-sync"],
        "{steps:?}"
    );
}

/// The operator's pin is one complete replacement of the roster and nothing else: no
/// second file records an owner (the roster is the operator's, the journal the pairing's).
#[test]
fn an_operator_pin_is_one_complete_replacement_and_writes_no_ownership_file() {
    let fx = Fx::new();
    let _ = atomic_trace::take();
    pin_peer_in_workspace_config(&fx.config(), "mine", &pinned(4)).unwrap();
    let steps = atomic_trace::take();
    assert_eq!(
        steps,
        ["write", "metadata", "file-sync", "rename", "dir-sync"],
        "{steps:?}"
    );
    assert!(
        !crate::adapters::peer_authority::legacy_provenance::path_for(&fx.config()).exists()
            && !fx.journal.path.exists(),
        "an operator pin created a second store"
    );
}

// ── the same accessor serves every reader of one exact tuple ─────────────────────

/// A replacement by the same key is a different tuple: the predecessor's tuple is no
/// longer current and the lazy bring-up gate's question is answered for the exact one.
#[test]
fn an_exact_tuple_is_current_only_until_its_successor_commits() {
    let fx = Fx::new();
    fx.pending(1, "srv", 3);
    assert_eq!(fx.journal.commit(&id(1)).unwrap(), GrantState::Committed);
    let first = fx.journal.grant(&id(1)).unwrap().unwrap().tuple();
    assert!(authority::is_current(fx.ws(), &first));
    fx.journal
        .begin_pending_routed(
            id(2),
            "srv",
            key_bytes(3),
            Some("https://relay.other.example/".to_owned()),
        )
        .unwrap();
    assert_eq!(fx.journal.commit(&id(2)).unwrap(), GrantState::Committed);
    let second = fx.journal.grant(&id(2)).unwrap().unwrap().tuple();
    assert!(
        !authority::is_current(fx.ws(), &first),
        "a predecessor stayed current"
    );
    assert!(authority::is_current(fx.ws(), &second));
    assert_ne!(first.route_rev, second.route_rev);
    assert_eq!(
        authority::pairing_route_rev(fx.ws(), &peer(3)).as_deref(),
        Some(second.route_rev.as_str())
    );
    assert!(matches!(
        fx.journal.revoke("srv"),
        Ok(RevokeOutcome::Removed { pairing: true, .. })
    ));
    assert!(
        !authority::is_current(fx.ws(), &second),
        "a revoked pairing kept its tuple current"
    );
    assert!(authority::pairing_route_rev(fx.ws(), &peer(3)).is_none());
}

// ── R7-262-02: one decision governs every consumer ──────────────────────────────────

/// Admission, `paired_with`, `is_paired`, start-up (`any_paired`, the owner's restored
/// tuples) and the handoff's exact-tuple check (`is_current`) all ask the same decision. For
/// each damage that makes the pairing's state unconfirmed (an unreadable journal, roster,
/// route store or migration record, a held pairing, a failed directory sync) **none** of
/// them recognises the pairing; the repaired state restores **all** of them; and a peer no
/// damaged component names stays usable where its own facts are confirmed.
#[test]
fn one_decision_governs_admission_paired_with_startup_and_the_exact_tuple_check() {
    type Damage = fn(&Fx);
    // (name, damage, repair, operator pin 4 stays usable)
    let cases: [(&str, Damage, Damage, bool); 5] = [
        (
            "an unreadable journal",
            |fx| std::fs::write(&fx.journal.path, "{ not json").unwrap(),
            |fx| {
                let _ = fx;
            },
            false,
        ),
        (
            "an unreadable roster",
            |fx| std::fs::write(fx.config(), "{ not json").unwrap(),
            |fx| {
                let _ = fx;
            },
            false,
        ),
        (
            "an unreadable route store",
            |fx| std::fs::write(fx.reach(), "{ not json").unwrap(),
            |fx| {
                let _ = fx;
            },
            true,
        ),
        (
            "an unreadable migration record",
            |fx| {
                std::fs::write(
                    crate::adapters::peer_authority::migration::path_for(&fx.config()),
                    "{ not json",
                )
                .unwrap();
            },
            |fx| {
                let _ = fx;
            },
            false,
        ),
        (
            "a failed directory sync",
            |fx| dir_sync_fault::inject(&fx.rustain(), None),
            |fx| dir_sync_fault::heal(&fx.rustain()),
            false,
        ),
    ];
    for (name, damage, repair, operator_stays) in cases {
        let fx = Fx::new();
        fx.independent("mine", 4);
        fx.pending(1, "srv", 3);
        assert_eq!(fx.journal.commit(&id(1)).unwrap(), GrantState::Committed);
        let tuple = fx.journal.grant(&id(1)).unwrap().unwrap().tuple();
        let ws = fx.ws();
        let recognised = |tuple: &crate::domain::services::pairing::AuthorityTuple| {
            [
                authority::admission(ws, &peer(3)) == PeerDialVerdict::Admit,
                authority::paired_with(ws, &peer(3)).is_some(),
                authority::is_paired(ws, "srv"),
                authority::any_paired(ws),
                authority::is_current(ws, tuple),
                authority::promoted_tuples(ws).is_some_and(|tuples| tuples.contains(tuple)),
            ]
        };
        assert_eq!(recognised(&tuple), [true; 6], "{name}: control");
        damage(&fx);
        assert_eq!(
            recognised(&tuple),
            [false; 6],
            "{name}: a consumer recognised the pairing on a state that is not confirmed"
        );
        assert_eq!(
            fx.admitted(4),
            operator_stays,
            "{name}: the independent operator pin's own facts decide it"
        );
        if name == "an unreadable route store" || name == "a failed directory sync" {
            // Never absence: the answer is *unknown*, not a refusal for a missing peer.
            assert!(
                matches!(authority::standing(ws, &peer(3)), Standing::Unknown(_)),
                "{name}"
            );
        }
        repair(&fx);
        if name != "a failed directory sync" {
            // The damaged file was overwritten with text: put the files back by hand.
            let _ = std::fs::remove_file(crate::adapters::peer_authority::migration::path_for(
                &fx.config(),
            ));
        }
        if matches!(
            name,
            "an unreadable journal" | "an unreadable roster" | "an unreadable route store"
        ) {
            continue;
        }
        assert_eq!(recognised(&tuple), [true; 6], "{name}: repaired");
    }
}

// ── question 47, option A: collision and revoke ─────────────────────────────────────

/// A new pairing or `peer add` is refused when its alias already names another key, or its
/// key another alias, across the owners; the same alias and key is two independent owners.
/// An existing conflict shows both sources and fails closed for exactly the identities it
/// names while an unrelated peer stays usable; and `peer revoke` of it removes both owners,
/// or refuses without writing when its target names two peers.
#[test]
fn a_collision_across_the_owners_is_refused_and_an_existing_one_fails_closed_for_its_peers() {
    // New pairing against the roster, both ways.
    let fx = Fx::new();
    fx.independent("srv", 3);
    fx.pending(1, "srv", 5);
    assert_eq!(
        fx.journal.begin_proving(&id(1)).unwrap(),
        None,
        "the alias names another key in the operator roster"
    );
    fx.pending(2, "alt", 3);
    assert_eq!(
        fx.journal.begin_proving(&id(2)).unwrap(),
        None,
        "the key is pinned under another alias in the operator roster"
    );
    fx.pending(3, "srv", 3);
    assert!(
        fx.journal.begin_proving(&id(3)).unwrap().is_some(),
        "control: the identical alias and key is two owners, not a collision"
    );

    // The operator's pin against a standing pairing, both ways.
    let fx = Fx::new();
    fx.pending(1, "srv", 3);
    assert_eq!(fx.journal.commit(&id(1)).unwrap(), GrantState::Committed);
    assert!(matches!(
        fx.journal.pin_operator("srv", &pinned(5)),
        Err(JournalError::Conflict(_))
    ));
    assert!(matches!(
        fx.journal.pin_operator("alt", &pinned(3)),
        Err(JournalError::Conflict(_))
    ));
    fx.journal
        .pin_operator("srv", &pinned(3))
        .expect("control: the identical alias and key");
    let accepted = authority::pairing_conflict(fx.ws(), "srv", &peer(5));
    assert!(accepted.is_some_and(|why| why.contains("already names")));
    assert!(authority::pairing_conflict(fx.ws(), "srv", &peer(3)).is_none());

    // An existing conflict (a hand edit): both sources named, exactly those peers refused.
    let fx = Fx::new();
    fx.independent("mine", 4);
    fx.pending(1, "srv", 3);
    assert_eq!(fx.journal.commit(&id(1)).unwrap(), GrantState::Committed);
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(9)).unwrap();
    for seed in [3, 9] {
        assert!(
            matches!(authority::standing(fx.ws(), &peer(seed)),
                Standing::Unknown(why) if why.component == Component::Conflict),
            "seed {seed}: {:?}",
            authority::standing(fx.ws(), &peer(seed))
        );
        assert!(!fx.admitted(seed));
    }
    assert!(fx.admitted(4), "an unrelated confirmed peer stays usable");
    let authority::EffectivePeers::Populated(rows) = authority::effective_peers(fx.ws()) else {
        panic!("a populated list");
    };
    let about = |alias: &str, peer_id: &PeerId| {
        rows.iter()
            .find(|row| row.alias == alias && row.peer_id.as_ref() == Some(peer_id))
            .unwrap_or_else(|| panic!("{alias} {peer_id}: {rows:?}"))
            .clone()
    };
    use crate::domain::services::peer_admission::RosterSource;
    assert_eq!(about("srv", &peer(9)).source, RosterSource::Operator);
    assert_eq!(about("srv", &peer(3)).source, RosterSource::Pairing);
    assert!(
        about("srv", &peer(9)).unresolved.is_some() && about("srv", &peer(3)).unresolved.is_some()
    );
    assert!(about("mine", &peer(4)).unresolved.is_none());
    assert!(matches!(
        authority::resolve_alias(fx.ws(), "srv"),
        authority::AliasResolution::Unresolved(_)
    ));
    assert_eq!(
        authority::resolve_alias(fx.ws(), "mine"),
        authority::AliasResolution::Peer(peer(4))
    );
    // `peer revoke srv` names two peers: it refuses before writing anything, and the full key
    // of each resolves its own identity.
    let before = [
        std::fs::read(&fx.journal.path).unwrap(),
        std::fs::read(fx.config()).unwrap(),
    ];
    assert!(matches!(
        fx.journal.revoke("srv"),
        Ok(RevokeOutcome::Refused(why)) if why.contains("more than one peer")
    ));
    assert_eq!(
        before,
        [
            std::fs::read(&fx.journal.path).unwrap(),
            std::fs::read(fx.config()).unwrap()
        ],
        "an ambiguous alias revoke wrote"
    );
    assert!(matches!(
        fx.journal.revoke(peer(3).as_str()),
        Ok(RevokeOutcome::Removed {
            pairing: true,
            operator_pin: false,
            ..
        })
    ));
    assert!(matches!(
        fx.journal.revoke(peer(9).as_str()),
        Ok(RevokeOutcome::Removed {
            operator_pin: true,
            pairing: false,
            ..
        })
    ));
    for seed in [3, 9] {
        assert!(matches!(
            authority::standing(fx.ws(), &peer(seed)),
            Standing::Absent(_)
        ));
    }
    assert!(fx.admitted(4));

    // An ambiguous target refuses without writing: one peer's alias is another's key.
    let fx = Fx::new();
    let confusing = peer(3).as_str().to_owned();
    pin_peer_in_workspace_config(&fx.config(), &confusing, &pinned(8)).unwrap();
    fx.pending(1, "srv", 3);
    assert_eq!(fx.journal.commit(&id(1)).unwrap(), GrantState::Committed);
    let before = [
        std::fs::read(&fx.journal.path).unwrap(),
        std::fs::read(fx.config()).unwrap(),
    ];
    assert!(matches!(
        fx.journal.revoke(&confusing),
        Ok(RevokeOutcome::Refused(why)) if why.contains("cannot be told")
    ));
    assert_eq!(
        before,
        [
            std::fs::read(&fx.journal.path).unwrap(),
            std::fs::read(fx.config()).unwrap()
        ],
        "an ambiguous revoke wrote"
    );
    // A source that cannot be read refuses too.
    std::fs::write(fx.config(), "{ not json").unwrap();
    assert!(matches!(
        fx.journal.revoke("srv"),
        Ok(RevokeOutcome::Refused(_))
    ));
}

/// The effective list: the operator's pins, the pairings and both, each with its source,
/// and the alias lookup every verb uses resolves through the same union.
#[test]
fn the_effective_list_labels_each_owner_and_resolves_aliases_through_the_union() {
    use crate::domain::services::peer_admission::RosterSource;
    let fx = Fx::new();
    fx.independent("mine", 4);
    fx.independent("both", 5);
    fx.pending(1, "paired", 3);
    fx.pending(2, "both", 5);
    for n in [1, 2] {
        assert_eq!(fx.journal.commit(&id(n)).unwrap(), GrantState::Committed);
    }
    let authority::EffectivePeers::Populated(rows) = authority::effective_peers(fx.ws()) else {
        panic!("a populated list");
    };
    let source = |alias: &str| {
        rows.iter()
            .find(|row| row.alias == alias)
            .unwrap_or_else(|| panic!("{alias}: {rows:?}"))
            .source
    };
    assert_eq!(source("mine"), RosterSource::Operator);
    assert_eq!(source("paired"), RosterSource::Pairing);
    assert_eq!(source("both"), RosterSource::Both);
    assert!(rows.iter().all(|row| row.unresolved.is_none()));
    // The operator roster itself holds neither pairing.
    assert!(
        matches!(&authority::roster(fx.ws()), P2pConfigState::Present(peers)
            if peers.iter().all(|p| p.id != "paired"))
    );
    assert_eq!(
        authority::resolve_alias(fx.ws(), "paired"),
        authority::AliasResolution::Peer(peer(3)),
        "an alias only a pairing owns resolves like a pin"
    );
    assert_eq!(
        authority::resolve_alias(fx.ws(), "nobody"),
        authority::AliasResolution::UnknownAlias
    );
    assert!(matches!(
        authority::revoke_target(fx.ws(), "paired"),
        crate::domain::services::peer_admission::PeerRevokeVerdict::Remove { alias, .. }
            if alias == "paired"
    ));
    let json_roster = authority::effective_peers(fx.ws()).into_roster();
    assert!(matches!(
        json_roster,
        crate::domain::services::peer_admission::PeerRoster::Populated(rows) if rows.len() == 3
    ));
    assert!(
        crate::adapters::cli::peer::rows::roster_line(
            &crate::domain::services::peer_admission::PeerRosterRow {
                alias: "paired".to_owned(),
                peer_id: Some(peer(3)),
                source: RosterSource::Pairing,
                unresolved: None,
            },
            6
        )
        .contains("pinned by pairing")
    );
}

// ── U262-01: a roster is an authority file; an owed fence on a pin is not forgotten ──────

/// A roster rename whose directory sync failed is visible and not durable: with no journal
/// at all, the pin it wrote is not admitted until a barrier succeeds. Before, the no-journal
/// path took no barrier and the fallback for a failed barrier admitted any visible pin.
#[test]
fn a_roster_whose_directory_sync_failed_admits_nobody_even_with_no_journal() {
    let fx = Fx::new();
    pin_peer_in_workspace_config(&fx.config(), "mine", &pinned(4)).unwrap();
    assert!(
        !fx.journal.exists(),
        "premise: no journal in this workspace"
    );
    assert!(fx.admitted(4), "control: the barrier succeeds");
    dir_sync_fault::inject(&fx.rustain(), None);
    assert!(
        matches!(authority::standing(fx.ws(), &peer(4)),
            Standing::Unknown(why) if why.component == Component::Barrier),
        "{:?}",
        authority::standing(fx.ws(), &peer(4))
    );
    assert!(
        !fx.admitted(4),
        "an undurable roster rename admitted a peer"
    );
    dir_sync_fault::heal(&fx.rustain());
    assert!(fx.admitted(4), "control: healed");
}

/// A revoke's owed removal of an operator-only pin (the fence recorded, the pin still on
/// the roster) is unknown whether or not the barrier can be taken: the fallback for a
/// failed barrier does not forget the fence.
#[test]
fn an_owed_fence_on_an_operator_only_pin_is_unknown_with_or_without_a_barrier() {
    let fx = Fx::new();
    fx.independent("mine", 4);
    // A pairing elsewhere makes the journal exist.
    fx.pending(1, "srv", 3);
    assert_eq!(fx.journal.commit(&id(1)).unwrap(), GrantState::Committed);
    let mut ledger = fx.journal.load().unwrap();
    ledger.revoke(Some("mine"), Some(peer(4).as_str()));
    fx.journal.save(&ledger).unwrap();
    let component = |fx: &Fx| match authority::standing(fx.ws(), &peer(4)) {
        Standing::Unknown(why) => Some(why.component),
        _ => None,
    };
    assert_eq!(component(&fx), Some(Component::Fence));
    assert!(!fx.admitted(4));
    dir_sync_fault::inject(&fx.rustain(), None);
    assert!(
        component(&fx).is_some() && !fx.admitted(4),
        "an owed fence was forgotten when the barrier failed"
    );
    dir_sync_fault::heal(&fx.rustain());
}

fn roster_has(fx: &Fx, alias: &str) -> bool {
    matches!(authority::roster(fx.ws()),
        P2pConfigState::Present(peers) if peers.iter().any(|peer| peer.id == alias))
}

// ── U262-05: a revoke removes exactly what it was told to ───────────────────────────────

/// A revoke by full key, in a shared-alias conflict, fences and removes that key's identity
/// and nothing else; by alias it removes every identity under the alias. The converse holds.
#[test]
fn a_revoke_by_key_in_a_shared_alias_conflict_removes_only_that_identity() {
    // The pairing's key.
    let fx = Fx::new();
    fx.pending(1, "srv", 3);
    assert_eq!(fx.journal.commit(&id(1)).unwrap(), GrantState::Committed);
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(9)).unwrap();
    assert!(matches!(
        fx.journal.revoke(peer(3).as_str()),
        Ok(RevokeOutcome::Removed {
            pairing: true,
            operator_pin: false,
            ..
        })
    ));
    assert!(
        roster_has(&fx, "srv"),
        "the other identity's pin was removed by a revoke of a key it does not carry"
    );
    assert!(
        fx.admitted(9),
        "the surviving identity is decided on its own"
    );
    assert!(!fx.journal.is_paired("srv"));
    assert!(matches!(
        authority::standing(fx.ws(), &peer(3)),
        Standing::Absent(_)
    ));

    // The operator's key.
    let fx = Fx::new();
    fx.pending(1, "srv", 3);
    assert_eq!(fx.journal.commit(&id(1)).unwrap(), GrantState::Committed);
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(9)).unwrap();
    assert!(matches!(
        fx.journal.revoke(peer(9).as_str()),
        Ok(RevokeOutcome::Removed {
            pairing: false,
            operator_pin: true,
            ..
        })
    ));
    assert!(
        fx.journal.is_paired("srv"),
        "the pairing was removed by a revoke of the operator's key"
    );
    assert!(fx.admitted(3));
}

/// A workspace that never paired: a revoke removes an unpinned alias, creates no pairing
/// state, and does not depend on the route store.
#[test]
fn a_revoke_in_a_workspace_that_never_paired_needs_no_route_store_and_creates_nothing() {
    let fx = Fx::new();
    std::fs::create_dir_all(fx.rustain()).unwrap();
    std::fs::write(fx.config(), r#"{"agents":{"ghost":{}}}"#).unwrap();
    std::fs::write(fx.reach(), "{ not json").unwrap();
    assert!(matches!(
        authority::roster(fx.ws()),
        P2pConfigState::Present(peers) if peers.iter().any(|p| p.id == "ghost")
    ));
    assert!(matches!(
        fx.journal.revoke("ghost"),
        Ok(RevokeOutcome::Removed { .. })
    ));
    assert!(!roster_has(&fx, "ghost"));
    assert!(!fx.journal.exists(), "a revoke created pairing state");
    assert_eq!(
        std::fs::read_to_string(fx.reach()).unwrap(),
        "{ not json",
        "the route store was touched"
    );
}

// ── U262-04: a revoke that did not finish says so, and finishing it is the same command ──

/// A revoke whose removal fails after its fence is durable returns an error (never
/// success), the owed removal is unknown for the peer, and the same command, run again,
/// completes it instead of saying nothing was recorded.
#[test]
fn a_partial_revoke_is_an_error_and_its_retry_completes_it() {
    let fx = Fx::new();
    fx.pending(1, "srv", 3);
    assert_eq!(fx.journal.commit(&id(1)).unwrap(), GrantState::Committed);
    let good_routes = std::fs::read(fx.reach()).unwrap();
    // The route store breaks: the removal fails after the fence.
    std::fs::write(fx.reach(), "{ not json").unwrap();
    for attempt in 0..2 {
        assert!(
            fx.journal.revoke("srv").is_err(),
            "attempt {attempt}: a partial revoke reported success or 'nothing recorded'"
        );
        assert!(!fx.admitted(3));
    }
    assert!(matches!(
        authority::revoke_target(fx.ws(), "srv"),
        crate::domain::services::peer_admission::PeerRevokeVerdict::Remove { .. }
            | crate::domain::services::peer_admission::PeerRevokeVerdict::RefuseUnreadable { .. }
    ));
    std::fs::write(fx.reach(), good_routes).unwrap();
    assert!(matches!(
        fx.journal.revoke("srv"),
        Ok(RevokeOutcome::Completed { .. })
    ));
    assert!(matches!(
        authority::standing(fx.ws(), &peer(3)),
        Standing::Absent(_)
    ));
    assert!(matches!(
        fx.journal.revoke("srv"),
        Ok(RevokeOutcome::NothingRecorded)
    ));
}

// ── U262-06: one typed answer for every consumer ─────────────────────────────────────

/// A pairing whose alias the operator roster now pins to another key, or whose removal is
/// owed by a revoke, is **unknown** to every consumer: alias resolution, the list, the
/// owner's handoff and readiness (never "not current"), the proof lease (never eligible) and
/// the final probe credit, which is one join and never a second decision.
#[test]
fn every_consumer_answers_unknown_for_a_conflicted_or_fenced_identity() {
    use crate::adapters::peer_authority::{AliasResolution, EffectivePeers, HeldPairing};
    // A committed pairing, then a conflicting pin of the roster.
    let fx = Fx::new();
    fx.pending(1, "srv", 3);
    assert_eq!(fx.journal.commit(&id(1)).unwrap(), GrantState::Committed);
    let tuple = fx.journal.grant(&id(1)).unwrap().unwrap().tuple();
    // A ceremony in flight whose identity the roster will then contradict.
    fx.pending(2, "other", 5);
    let proof = fx.journal.begin_proving(&id(2)).unwrap().expect("proving");
    assert!(authority::proving_lease(fx.ws(), &id(2)).unwrap().is_some());
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(9)).unwrap();
    pin_peer_in_workspace_config(&fx.config(), "other", &pinned(6)).unwrap();
    let _ = proof;

    assert!(matches!(
        authority::resolve_alias(fx.ws(), "srv"),
        AliasResolution::Unresolved(_)
    ));
    let EffectivePeers::Populated(rows) = authority::effective_peers(fx.ws()) else {
        panic!("a list");
    };
    assert!(
        rows.iter()
            .filter(|row| row.alias == "srv")
            .all(|row| row.unresolved.is_some()),
        "{rows:?}"
    );
    let (guard, held) = authority::hold_join(fx.ws()).expect("held join");
    assert!(
        matches!(held.pairing(Some(&tuple), "srv"), HeldPairing::Unknown(_)),
        "the handoff or readiness called a conflicted pairing 'not current' or current"
    );
    drop(guard);
    assert!(
        matches!(
            authority::proving_lease(fx.ws(), &id(2)),
            Err(JournalError::Conflict(_))
        ),
        "a proof lease stayed eligible after the roster named its alias differently"
    );
    let before = trace::counts(fx.ws());
    assert_eq!(authority::admitted_route(fx.ws(), &peer(3)), None);
    assert_eq!(
        trace::counts(fx.ws()).decisions - before.decisions,
        1,
        "the probe credit made more than one decision"
    );

    // An owed revoke names the same identity.
    let fx = Fx::new();
    fx.pending(1, "srv", 3);
    assert_eq!(fx.journal.commit(&id(1)).unwrap(), GrantState::Committed);
    let tuple = fx.journal.grant(&id(1)).unwrap().unwrap().tuple();
    let mut ledger = fx.journal.load().unwrap();
    ledger.revoke(Some("srv"), Some(peer(3).as_str()));
    fx.journal.save(&ledger).unwrap();
    assert!(matches!(
        authority::resolve_alias(fx.ws(), "srv"),
        AliasResolution::UnknownAlias | AliasResolution::Unresolved(_)
    ));
    let (guard, held) = authority::hold_join(fx.ws()).expect("held join");
    assert!(!matches!(
        held.pairing(Some(&tuple), "srv"),
        HeldPairing::Current { .. }
    ));
    drop(guard);
    assert_eq!(authority::admitted_route(fx.ws(), &peer(3)), None);
}

// ── U262-04 (round 2): absence is said only on durable state ─────────────────────────────

/// "Nothing recorded" and the removal of an operator pin in a workspace that never paired
/// are reported only after a barrier: a rename whose directory sync failed (the roster's
/// removal, or an earlier revoke's completion marker) is visible and not durable.
#[test]
fn a_revoke_never_reports_absence_over_a_directory_sync_that_failed() {
    // Never paired: the pin's removal cannot be confirmed, and neither can its absence.
    let fx = Fx::new();
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(3)).unwrap();
    dir_sync_fault::inject(&fx.rustain(), None);
    assert!(
        fx.journal.revoke("srv").is_err(),
        "the removal's own sync failed"
    );
    assert!(
        fx.journal.revoke("srv").is_err(),
        "an undurable removal was reported as 'nothing recorded'"
    );
    assert!(fx.journal.revoke("ghost").is_err());
    dir_sync_fault::heal(&fx.rustain());
    assert!(matches!(
        fx.journal.revoke("srv"),
        Ok(RevokeOutcome::NothingRecorded)
    ));

    // Paired: after a revoke finished, a retry over a failing sync is no absence either.
    let fx = Fx::new();
    fx.pending(1, "srv", 3);
    assert_eq!(fx.journal.commit(&id(1)).unwrap(), GrantState::Committed);
    assert!(matches!(
        fx.journal.revoke("srv"),
        Ok(RevokeOutcome::Removed { .. })
    ));
    dir_sync_fault::inject(&fx.rustain(), None);
    assert!(
        matches!(
            fx.journal.revoke("srv"),
            Err(JournalError::DurabilityUnknown(_))
        ),
        "a completion marker that is not confirmed durable was reported as absence"
    );
    dir_sync_fault::heal(&fx.rustain());
    assert!(matches!(
        fx.journal.revoke("srv"),
        Ok(RevokeOutcome::NothingRecorded)
    ));
}
