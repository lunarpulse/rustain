//! Story 26.2, round 6: the witnesses of the current-authority accessor (R8, R5-262-01)
//! at its shipped boundary: real files, real locks, a failure injected at the **actual**
//! parent-directory sync after a rename, and the accessor every consumer goes through.

use ed25519_dalek::SigningKey;

use super::*;
use crate::adapters::p2p_config::{
    atomic_trace, dir_sync_fault, pin_peer_in_workspace_config, remove_peer_from_workspace_config,
};
use crate::adapters::p2p_reach::record_peer_reach;
use crate::adapters::peer_authority::{self as authority, Component, Standing};
use crate::domain::models::RelaySet;
use crate::domain::ports::PeerAddress;
use crate::domain::services::peer_dial::PeerDialVerdict;

const RELAY: &str = "https://relay.example/";

fn key_bytes(seed: u8) -> PublicKey {
    Hex(SigningKey::from_bytes(&[seed; 32])
        .verifying_key()
        .to_bytes())
}

fn pinned(seed: u8) -> PinnedKey {
    let x = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key_bytes(seed).0);
    PinnedKey::parse("EdDSA", x, None).unwrap()
}

fn peer(seed: u8) -> PeerId {
    PeerId::from_public_key(&key_bytes(seed).0).unwrap()
}

fn id(byte: u8) -> CeremonyId {
    Hex([byte; 16])
}

fn relay_address(seed: u8, relay: &str) -> PeerAddress {
    crate::adapters::iroh::relay_only_address(&key_bytes(seed).0, relay).unwrap()
}

struct Fx {
    dir: tempfile::TempDir,
    journal: PairJournal,
}

impl Fx {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let journal = PairJournal::for_workspace(dir.path());
        Self { dir, journal }
    }

    fn ws(&self) -> &std::path::Path {
        self.dir.path()
    }

    fn config(&self) -> PathBuf {
        crate::infrastructure::paths::workspace_p2p_config_path(self.dir.path())
    }

    fn reach(&self) -> PathBuf {
        crate::infrastructure::paths::workspace_p2p_reach_path(self.dir.path())
    }

    fn rustain(&self) -> PathBuf {
        self.dir.path().join(".rustain")
    }

    fn pending(&self, n: u8, alias: &str, seed: u8) {
        self.journal
            .begin_pending_routed(id(n), alias, key_bytes(seed), Some(RELAY.to_owned()))
            .unwrap();
    }

    /// An operator-owned peer: a pin nobody's ceremony claims, and its ordinary route.
    fn independent(&self, alias: &str, seed: u8) {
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

    fn verdict(&self, seed: u8) -> PeerDialVerdict {
        authority::admission(self.ws(), &peer(seed))
    }

    fn admitted(&self, seed: u8) -> bool {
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

fn configured() -> RelaySet {
    [RELAY.to_owned()].into_iter().collect()
}

// ── R5-262-01: a ceremony's pin is not ordinary authority before its marker ──────────

/// The crash image after the route and the pin were written and before the committed
/// marker was: the pin is on the roster and the ledger still says `Committing`. Nothing
/// admits it, nothing dials it, and the accessor names the marker as what is missing.
/// The operator's own pin beside it is usable throughout. The exact join (the recovery
/// that records the marker) admits it, as the pairing, with its route revision.
#[test]
fn a_ceremony_pin_without_its_committed_marker_admits_no_frame_until_the_exact_join() {
    let fx = Fx::new();
    fx.independent("mine", 4);
    fx.pending(1, "srv", 3);
    let grant = fx.journal.stage_commit(&id(1)).unwrap();
    // The marker's write fails before anything reaches the disk: route and pin are in
    // place, the ledger on disk still says `Committing`.
    fx.journal.fail_saves(0, false);
    assert!(matches!(fx.journal.recover(), Err(JournalError::Write(_))));
    fx.journal.heal_saves();
    assert_eq!(
        fx.journal.grant(&id(1)).unwrap().unwrap().state,
        GrantState::Committing
    );
    assert!(
        matches!(&authority::roster(fx.ws()), P2pConfigState::Present(peers)
            if peers.iter().any(|p| p.id == "srv" && p.pinned_identity() == Some(peer(3)))),
        "premise: the ceremony's pin is visible"
    );

    // Receiver admission, the dial map, owner routing and the route's identity.
    assert!(
        matches!(&authority::standing(fx.ws(), &peer(3)),
            Standing::Unknown(why) if why.component == Component::Marker),
        "{:?}",
        authority::standing(fx.ws(), &peer(3))
    );
    assert!(
        !fx.admitted(3),
        "a pin with no committed marker admitted a frame"
    );
    let map = authority::dial_map(fx.ws(), &configured());
    assert!(
        map.get(&peer(3)).is_none(),
        "an uncommitted pin was dialable"
    );
    assert!(map.unconfirmed().is_some(), "and the map said why");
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
}

/// R2 / R5-262-01 at the **actual** directory sync, at each of the three writes: the
/// proving record, the intent and the committed marker. While the sync stays failed the
/// proof reader, the dial map, the manual pin and ordinary admission refuse anything the
/// unconfirmed write would have made true; an operator-owned pin stays admitted and an
/// explicit revoke stays possible; a successful real sync restores exactly the joined state.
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
        fx.journal.pin_after_owed_revokes("manual", &pinned(5)),
        Err(JournalError::DurabilityUnknown(_))
    ));
    // The operator's own pin and route, and an explicit revoke, keep working.
    assert!(
        fx.admitted(4),
        "an independent pin was lost with the barrier"
    );
    let map = authority::dial_map(fx.ws(), &configured());
    assert!(
        map.get(&peer(4)).is_some(),
        "an independent route was lost with the barrier"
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
    fx.journal
        .pin_after_owed_revokes("manual", &pinned(5))
        .unwrap();

    // ── Intent: visible `Committing`, no pin yet; nothing is admitted or dialed on it.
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
    assert!(fx.admitted(4));
    dir_sync_fault::heal(&rustain);
    fx.journal.recover().unwrap();
    assert!(fx.admitted(3) && fx.admitted(4));

    // ── Marker: the marker, the pin and the exact route are visible; none is durable.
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
        fx.admitted(4),
        "an independent pin was lost with the barrier"
    );
    assert!(map.get(&peer(4)).is_some());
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

// ── hot path: bounded, coherent, fail closed ─────────────────────────────────────

/// Past the racy window, lookups on unchanged files read nothing and sync nothing (one
/// fresh join, zero directory syncs); a restart starts empty; a writer that does not go
/// through the accessor (an in-place rewrite of the same length) is noticed by the file
/// identity the next lookup takes; a state that cannot be identified is not served from
/// the kept join.
#[test]
fn a_kept_join_serves_unchanged_files_without_io_and_never_a_stale_or_unidentifiable_one() {
    authority::forget_all();
    let fx = Fx::new();
    fx.independent("mine", 4);
    fx.pending(1, "srv", 3);
    std::thread::sleep(authority::RACY_WINDOW + std::time::Duration::from_millis(100));
    let rustain = fx.rustain();
    assert!(fx.admitted(4));
    let (fills, syncs) = (
        authority::fills(fx.ws()),
        dir_sync_fault::attempts(&rustain),
    );
    for _ in 0..200 {
        assert!(fx.admitted(4));
    }
    assert_eq!(
        authority::fills(fx.ws()),
        fills,
        "a lookup re-read unchanged files"
    );
    assert_eq!(
        dir_sync_fault::attempts(&rustain),
        syncs,
        "a lookup took the durability barrier per frame"
    );
    // A restart keeps nothing.
    authority::forget_all();
    assert!(fx.admitted(4));
    assert_eq!(authority::fills(fx.ws()), fills + 1);

    // An uncoordinated writer: the roster rewritten in place, same length, other key.
    let before = std::fs::read(fx.config()).unwrap();
    let (old_x, new_x) = (
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key_bytes(4).0),
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key_bytes(6).0),
    );
    assert_eq!(old_x.len(), new_x.len());
    let swapped = String::from_utf8(before.clone())
        .unwrap()
        .replace(&old_x, &new_x);
    std::fs::write(fx.config(), swapped).unwrap();
    assert!(
        !fx.admitted(4) && fx.admitted(6),
        "a same-length in-place rewrite was served from the kept join"
    );

    // A kept join is not served once its files cannot be identified.
    std::fs::write(fx.config(), before).unwrap();
    std::thread::sleep(authority::RACY_WINDOW + std::time::Duration::from_millis(100));
    assert!(fx.admitted(4));
    // SAFETY: a plain geteuid call.
    if unsafe { libc::geteuid() } != 0 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(fx.rustain(), std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = !fx.admitted(4);
        std::fs::set_permissions(fx.rustain(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            denied,
            "a join was served although its files could not be identified"
        );
        assert!(
            fx.admitted(4),
            "control: the same state, identifiable again"
        );
    }
}

// ── R2: metadata precedes the final file sync ────────────────────────────────────

/// One atomic replacement's steps in order: the content, then every metadata change, then
/// the final file sync, then the rename, and the directory sync last.
#[test]
fn a_replacement_changes_metadata_before_the_final_file_sync() {
    let fx = Fx::new();
    let _ = atomic_trace::take();
    pin_peer_in_workspace_config(&fx.config(), "mine", &pinned(4)).unwrap();
    let steps = atomic_trace::take();
    assert_eq!(
        steps,
        ["write", "metadata", "file-sync", "rename", "dir-sync"],
        "{steps:?}"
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
    remove_peer_from_workspace_config(&fx.config(), "srv").unwrap();
    assert!(
        !authority::is_current(fx.ws(), &second),
        "a removed pin kept its tuple current"
    );
    assert!(authority::pairing_route_rev(fx.ws(), &peer(3)).is_none());
}
