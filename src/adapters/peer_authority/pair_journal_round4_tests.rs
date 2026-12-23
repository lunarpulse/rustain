//! Story 26.2, round 4: the witnesses of the route-revision and handoff design
//! (R1–R3, R6) at the journal's shipped boundary: real files, real locks, and a
//! failure injected at the **actual** parent-directory sync after a rename.

use base64::Engine as _;
use ed25519_dalek::SigningKey;

use super::*;
use crate::adapters::peer_authority::p2p_config::{dir_sync_fault, pin_peer_in_workspace_config};
use crate::adapters::peer_authority::p2p_reach::{
    OwnerRouting, RouteClear, clear_peer_reach_if, edit_entry_keeping_revision,
    legacy_paired_entry, owner_routing, peer_dial_map_from_workspace, record_peer_reach,
    route_identity, stage_paired_reach_locked,
};
use crate::domain::models::{PeerReach, RelaySet};
use crate::domain::ports::PeerAddress;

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

    fn config(&self) -> PathBuf {
        crate::infrastructure::paths::workspace_p2p_config_path(self.dir.path())
    }

    fn reach(&self) -> PathBuf {
        crate::infrastructure::paths::workspace_p2p_reach_path(self.dir.path())
    }

    /// The directory every one of the three files lives in: the one whose sync is
    /// failed.
    fn rustain(&self) -> PathBuf {
        self.dir.path().join(".rustain")
    }

    fn pending(&self, n: u8, alias: &str, seed: u8) {
        self.journal
            .begin_pending_routed(id(n), alias, key_bytes(seed), Some(RELAY.to_owned()))
            .unwrap();
    }

    fn promoted(&self, n: u8, alias: &str, seed: u8) -> Grant {
        self.pending(n, alias, seed);
        assert_eq!(self.journal.commit(&id(n)).unwrap(), GrantState::Committed);
        self.journal.grant(&id(n)).unwrap().unwrap()
    }

    fn entry(&self, alias: &str) -> Option<PeerReach> {
        match load_workspace_p2p_reach(&self.reach()) {
            PeerReachState::Present(store) => store.peer(alias).cloned(),
            _ => None,
        }
    }

    fn state(&self, n: u8) -> GrantState {
        self.journal.grant(&id(n)).unwrap().unwrap().state
    }

    fn pinned_aliases(&self) -> Vec<String> {
        match load_workspace_p2p_config(&self.config()) {
            P2pConfigState::Present(peers) => peers
                .iter()
                .filter(|peer| peer.pinned_identity().is_some())
                .map(|peer| peer.id.clone())
                .collect(),
            _ => Vec::new(),
        }
    }
}

// ── W2: one write identity ──────────────────────────────────────────────────

/// R3-262-03 / R1: two writes of identical bytes in one second are two writes. A
/// promotion that began on the first is fenced by the second, which a digest of address,
/// whole-second stamp and flag could not tell apart.
#[test]
fn equal_bytes_rewritten_in_one_second_take_distinct_revisions_and_fence_a_stale_promotion() {
    let fx = Fx::new();
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(3)).unwrap();
    let address = relay_address(3, "https://ordinary.example/");
    record_peer_reach(&fx.reach(), &fx.config(), "srv", &peer(3), &address, 100).unwrap();
    let first = fx.entry("srv").unwrap();
    record_peer_reach(&fx.reach(), &fx.config(), "srv", &peer(3), &address, 100).unwrap();
    let second = fx.entry("srv").unwrap();
    assert_eq!(
        (&first.address, first.captured_at, first.paired),
        (&second.address, second.captured_at, second.paired),
        "premise: the two writes are byte for byte the same"
    );
    assert!(
        !first.rev.is_empty() && first.rev != second.rev,
        "two writes shared an identity: {first:?} {second:?}"
    );
    // Proving begins on the second write; a third, equal again, lands before promotion.
    fx.pending(1, "srv", 3);
    let grant = fx.journal.begin_proving(&id(1)).unwrap().unwrap();
    record_peer_reach(&fx.reach(), &fx.config(), "srv", &peer(3), &address, 100).unwrap();
    let third = fx.entry("srv").unwrap();
    assert_ne!(second.rev, third.rev);
    assert_eq!(
        fx.journal.promote(&PairJournal::proof_for(&grant)),
        Err(JournalError::Ledger(LedgerRefusal::RouteChanged)),
        "a stale promotion overwrote an equal-bytes rewrite"
    );
    assert_eq!(fx.entry("srv").unwrap().rev, third.rev, "left as written");
    assert_eq!(fx.state(1), GrantState::Cancelled);
    // Control: with nothing written in between, the same promotion goes through.
    let control = Fx::new();
    pin_peer_in_workspace_config(&control.config(), "srv", &pinned(3)).unwrap();
    record_peer_reach(
        &control.reach(),
        &control.config(),
        "srv",
        &peer(3),
        &address,
        100,
    )
    .unwrap();
    control.pending(1, "srv", 3);
    assert_eq!(
        control.journal.commit(&id(1)).unwrap(),
        GrantState::Committed
    );
    assert!(control.journal.is_paired("srv"));
}

/// R1: a clear is a write with an identity of its own. A pairing that began on an
/// absence is fenced by a write-then-clear that restores the absence, and one that began
/// on a clear is fenced by a second write.
#[test]
fn a_clear_leaves_a_revision_bearing_tombstone_that_fences_an_aba() {
    let fx = Fx::new();
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(3)).unwrap();
    let address = relay_address(3, "https://ordinary.example/");
    fx.pending(1, "srv", 3);
    let grant = fx.journal.begin_proving(&id(1)).unwrap().unwrap();
    assert_eq!(grant.route_base, "none", "proving began on nothing");
    // Absence, written and cleared again: the same absence to a reader of content.
    record_peer_reach(&fx.reach(), &fx.config(), "srv", &peer(3), &address, 1).unwrap();
    crate::adapters::peer_authority::p2p_reach::clear_peer_reach(&fx.reach(), &fx.config(), "srv")
        .unwrap();
    assert!(
        fx.entry("srv").is_none(),
        "premise: the entry is gone again"
    );
    assert_eq!(
        fx.journal.promote(&PairJournal::proof_for(&grant)),
        Err(JournalError::Ledger(LedgerRefusal::RouteChanged)),
        "an absence restored by a clear was taken for the absence proving began on"
    );
    let base = route_identity(&fx.reach(), "srv").unwrap();
    assert!(base.starts_with("tomb:"), "{base}");
}

/// R3-262-03 / R1: the read-side join is the grant's exact route: its revision, its key
/// and its agreed relay. A successor's route written before the successor commits, a
/// refresh and a same-key entry for another relay are not it.
#[test]
fn the_read_side_join_is_exact_about_revision_and_relay() {
    let fx = Fx::new();
    let grant = fx.promoted(1, "srv", 3);
    assert!(
        fx.journal.is_paired("srv"),
        "control: the pairing is joined"
    );
    let lock = P2pConfigWriteLock::acquire(&fx.config()).unwrap();
    stage_paired_reach_locked(
        &fx.reach(),
        "srv",
        &relay_address(3, RELAY),
        5,
        "successor-before-commit",
        &lock,
    )
    .unwrap();
    drop(lock);
    assert!(
        !fx.journal.is_paired("srv"),
        "an older committed pairing stood behind a successor's route"
    );
    assert!(fx.journal.promoted_aliases().is_empty());
    assert_eq!(
        owner_routing(fx.dir.path(), "srv"),
        OwnerRouting::Ordinary,
        "owner routing followed a route that is not the pairing's"
    );
    let map = peer_dial_map_from_workspace(fx.dir.path(), &RelaySet::empty());
    assert!(
        map.get(&peer(3)).is_none() && !map.is_pairing_route(&peer(3)),
        "the relay exception reached an entry that is not the pairing's"
    );
    // Control: the grant's own write restores it.
    let lock = P2pConfigWriteLock::acquire(&fx.config()).unwrap();
    stage_paired_reach_locked(
        &fx.reach(),
        "srv",
        &relay_address(3, RELAY),
        5,
        &grant.route_new,
        &lock,
    )
    .unwrap();
    drop(lock);
    assert!(fx.journal.is_paired("srv"), "control");
    // The same key under the same revision, but naming another relay.
    edit_entry_keeping_revision(&fx.reach(), "srv", |entry| {
        entry.address = relay_address(3, "https://other.example/");
    });
    assert!(
        !fx.journal.is_paired("srv"),
        "a same-key entry for another relay was accepted"
    );
}

/// R3-262-03: an empty ticket import judged an entry stale and clears it after pinning;
/// a replacement written in between (a pairing's, a refresh) survives, and an entry that
/// is still the one it judged goes.
#[test]
fn an_empty_import_clear_cannot_remove_a_replacement() {
    let fx = Fx::new();
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(3)).unwrap();
    let stale = relay_address(3, "https://stale.example/");
    record_peer_reach(&fx.reach(), &fx.config(), "srv", &peer(3), &stale, 1).unwrap();
    let judged = route_identity(&fx.reach(), "srv").unwrap();
    // The successor lands between the judgment and the clear.
    let lock = P2pConfigWriteLock::acquire(&fx.config()).unwrap();
    stage_paired_reach_locked(
        &fx.reach(),
        "srv",
        &relay_address(3, RELAY),
        2,
        "successor",
        &lock,
    )
    .unwrap();
    drop(lock);
    assert_eq!(
        clear_peer_reach_if(&fx.reach(), &fx.config(), "srv", &peer(3), &judged),
        Ok(RouteClear::RouteChanged)
    );
    let survivor = fx.entry("srv").expect("the successor was cleared");
    assert_eq!(survivor.rev, "successor");
    // U262-03: a pairing's route for exactly the key the import confirmed is that peer's
    // live route, not a stale one, even when it is the entry that was judged: a key-only
    // import (no address) leaves it.
    let judged = route_identity(&fx.reach(), "srv").unwrap();
    assert_eq!(
        clear_peer_reach_if(&fx.reach(), &fx.config(), "srv", &peer(3), &judged),
        Ok(RouteClear::PairingRoute)
    );
    assert_eq!(
        fx.entry("srv")
            .expect("the pairing's route was cleared")
            .rev,
        "successor"
    );
    // Control: a stale address recorded against an earlier ticket, still the one judged,
    // is cleared.
    crate::adapters::peer_authority::p2p_reach::clear_paired_reach(
        &fx.reach(),
        &fx.config(),
        &["srv".to_owned()],
        None,
    )
    .unwrap();
    record_peer_reach(&fx.reach(), &fx.config(), "srv", &peer(3), &stale, 3).unwrap();
    let judged = route_identity(&fx.reach(), "srv").unwrap();
    assert_eq!(
        clear_peer_reach_if(&fx.reach(), &fx.config(), "srv", &peer(3), &judged),
        Ok(RouteClear::Cleared)
    );
    assert!(fx.entry("srv").is_none());
}

/// The shapes a predecessor left an interrupted, proven `Committing` intent in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    /// An older build: no route base, no recorded write, no stamp.
    MissingAll,
    /// `da3677b1`: the base digest only.
    BaseOnly,
    /// `d7e9bda9`: the base digest, the digest of the recorded write and its stamp.
    Recorded,
}

/// What stands on the reach store for the alias when the predecessor's process died.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Standing {
    /// Nothing is saved.
    Empty,
    /// An independent entry that is exactly what proving began on.
    OnBase,
    /// The route the predecessor's own intent would have written is already there.
    OwnWrite,
    /// An independent entry that is not what proving began on.
    Foreign,
    /// A newer build's entry (it carries a revision) whose content equals the base.
    ModernEqual,
    /// A newer build cleared the entry: nothing is saved but a revision-bearing tombstone.
    Tombstoned,
}

/// Interrupted intent of `shape` over `standing`, as the predecessor left it. The
/// shape is applied to a ledger this build wrote, by removing and setting what that
/// build recorded (the fields have the names and meanings they had then).
fn interrupted(fx: &Fx, shape: Shape, standing: Standing) -> (Grant, Option<PeerReach>) {
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(3)).unwrap();
    let independent = relay_address(3, "https://independent.example/");
    let base_entry = || PeerReach {
        address: independent.clone(),
        captured_at: 10,
        paired: false,
        rev: String::new(),
    };
    // The entry proving began on, written the way that build wrote it.
    if matches!(
        standing,
        Standing::OnBase | Standing::Foreign | Standing::ModernEqual | Standing::Tombstoned
    ) {
        legacy_independent(fx, &independent, 10);
    }
    match standing {
        Standing::ModernEqual => edit_entry_keeping_revision(&fx.reach(), "srv", |entry| {
            entry.rev = "a-newer-builds-revision".to_owned();
        }),
        Standing::Tombstoned => {
            edit_entry_keeping_revision(&fx.reach(), "srv", |entry| {
                entry.rev = "a-newer-builds-revision".to_owned();
            });
            crate::adapters::peer_authority::p2p_reach::clear_peer_reach(
                &fx.reach(),
                &fx.config(),
                "srv",
            )
            .expect("clear");
        }
        _ => {}
    }
    fx.pending(1, "srv", 3);
    let grant = fx.journal.stage_commit(&id(1)).unwrap();
    let post = PeerReach {
        address: relay_address(3, RELAY),
        captured_at: 77,
        paired: true,
        rev: String::new(),
    };
    let base_digest = match standing {
        Standing::OnBase | Standing::Foreign | Standing::ModernEqual => {
            legacy_entry_digest(&base_entry())
        }
        Standing::Empty | Standing::OwnWrite | Standing::Tombstoned => "none".to_owned(),
    };
    match standing {
        Standing::OwnWrite => legacy_paired_entry(&fx.reach(), "srv", &post.address, 77),
        Standing::Foreign => {
            legacy_independent(fx, &relay_address(3, "https://moved.example/"), 11)
        }
        _ => {}
    }
    let text = std::fs::read_to_string(&fx.journal.path).unwrap();
    let mut ledger: serde_json::Value = serde_json::from_str(&text).unwrap();
    for grant in ledger["grants"].as_object_mut().unwrap().values_mut() {
        let grant = grant.as_object_mut().unwrap();
        for field in [
            "route_rev",
            "route_post",
            "route_stamp",
            "route_base",
            "route_new",
        ] {
            grant.remove(field);
        }
        if shape != Shape::MissingAll {
            grant.insert("route_rev".into(), base_digest.clone().into());
        }
        if shape == Shape::Recorded {
            grant.insert("route_post".into(), legacy_entry_digest(&post).into());
            grant.insert("route_stamp".into(), 77.into());
        }
    }
    std::fs::write(&fx.journal.path, ledger.to_string()).unwrap();
    (grant, fx.entry("srv"))
}

/// An independent (ticket-imported, unpaired) entry the way an earlier build wrote it,
/// with no identity.
fn legacy_independent(fx: &Fx, address: &PeerAddress, stamp: i64) {
    crate::adapters::peer_authority::p2p_reach::legacy_paired_entry(
        &fx.reach(),
        "srv",
        address,
        stamp,
    );
    edit_entry_keeping_revision(&fx.reach(), "srv", |entry| entry.paired = false);
}

/// R3-262-03 / R4-262-03, the upgrade: each shape of predecessor intent is completed
/// only where the entry is exactly what that intent recorded (the base it began on, or its
/// own write), and a changed or occupied entry is left untouched with the grant ended.
#[test]
fn a_predecessors_interrupted_intents_are_migrated_by_what_they_recorded() {
    use Shape::{BaseOnly, MissingAll, Recorded};
    use Standing::{Empty, Foreign, ModernEqual, OnBase, OwnWrite, Tombstoned};
    // (shape, standing, completed)
    let cases = [
        (MissingAll, Empty, true),
        (MissingAll, OnBase, false),
        (MissingAll, Foreign, false),
        (BaseOnly, Empty, true),
        (BaseOnly, OnBase, true),
        (BaseOnly, Foreign, false),
        (Recorded, Empty, true),
        (Recorded, OnBase, true),
        (Recorded, OwnWrite, true),
        (Recorded, Foreign, false),
        // R1a: a newer revision or tombstone is another intent's, however equal its
        // content to the recorded base (or empty in the legacy digest).
        (BaseOnly, ModernEqual, false),
        (Recorded, ModernEqual, false),
        (BaseOnly, Tombstoned, false),
        (Recorded, Tombstoned, false),
        (MissingAll, Tombstoned, false),
    ];
    for (shape, standing, completed) in cases {
        let label = format!("{shape:?} over {standing:?}");
        let fx = Fx::new();
        let (_, before) = interrupted(&fx, shape, standing);
        fx.journal
            .recover()
            .unwrap_or_else(|error| panic!("{label}: {error}"));
        let grant = fx.journal.grant(&id(1)).unwrap().unwrap();
        let after = fx.entry("srv");
        if completed {
            assert_eq!(grant.state, GrantState::Committed, "{label}");
            assert!(!grant.route_new.is_empty(), "{label}: no revision recorded");
            let written = after.unwrap_or_else(|| panic!("{label}: nothing written"));
            assert!(
                written.paired && written.rev == grant.route_new,
                "{label}: {written:?}"
            );
            assert!(fx.journal.is_paired("srv"), "{label}");
        } else {
            assert_eq!(grant.state, GrantState::Cancelled, "{label}");
            assert_eq!(
                after, before,
                "{label}: a foreign entry was overwritten or removed"
            );
            assert!(!fx.journal.is_paired("srv"), "{label}");
        }
    }
}

/// R3-262-03: the revision is allocated and recorded **durably before** the route is
/// written; an interruption before that leaves nothing written, one after it resumes with
/// the same revision and rewrites nothing, and a second interruption never overwrites a
/// route another writer put there meanwhile.
#[test]
fn a_migration_allocates_its_revision_durably_before_it_writes_and_survives_a_second_interruption()
{
    // Interrupted before the allocation is durable: nothing was written.
    let fx = Fx::new();
    interrupted(&fx, Shape::BaseOnly, Standing::Empty);
    fx.journal.fail_saves(0, false);
    assert!(fx.journal.recover().is_err());
    assert!(
        fx.entry("srv").is_none(),
        "a route was written before its revision was durable"
    );
    assert!(
        fx.journal
            .grant(&id(1))
            .unwrap()
            .unwrap()
            .route_new
            .is_empty()
    );
    fx.journal.heal_saves();
    fx.journal.recover().unwrap();
    assert!(
        fx.journal.is_paired("srv"),
        "control: it completes once writes work"
    );

    // Interrupted after the route and the pin, before the marker.
    let fx = Fx::new();
    interrupted(&fx, Shape::BaseOnly, Standing::Empty);
    fx.journal.fail_saves(1, false);
    assert!(fx.journal.recover().is_err());
    let recorded = fx.journal.grant(&id(1)).unwrap().unwrap();
    assert_eq!(recorded.state, GrantState::Committing);
    assert!(
        !recorded.route_new.is_empty(),
        "the revision was not durable"
    );
    let written = fx.entry("srv").expect("the route was written");
    assert_eq!(written.rev, recorded.route_new);
    assert!(fx.pinned_aliases().contains(&"srv".to_owned()));
    let bytes = std::fs::read(fx.reach()).unwrap();
    fx.journal.heal_saves();
    fx.journal.recover().unwrap();
    assert_eq!(fx.state(1), GrantState::Committed);
    assert_eq!(
        std::fs::read(fx.reach()).unwrap(),
        bytes,
        "the second recovery rewrote its own route"
    );
    assert!(fx.journal.is_paired("srv"));

    // The same interruption, and a foreign write before the second recovery.
    let fx = Fx::new();
    interrupted(&fx, Shape::BaseOnly, Standing::Empty);
    fx.journal.fail_saves(1, false);
    assert!(fx.journal.recover().is_err());
    record_peer_reach(
        &fx.reach(),
        &fx.config(),
        "srv",
        &peer(3),
        &relay_address(3, "https://foreign.example/"),
        500,
    )
    .unwrap();
    let foreign = std::fs::read(fx.reach()).unwrap();
    fx.journal.heal_saves();
    fx.journal.recover().unwrap();
    assert_eq!(fx.state(1), GrantState::Cancelled);
    assert_eq!(
        std::fs::read(fx.reach()).unwrap(),
        foreign,
        "a second recovery overwrote a foreign route"
    );
    assert!(!fx.journal.is_paired("srv"));
}

// ── W3: keep current authority ──────────────────────────────────────────────

/// R3-262-04: a current joined pairing is authority, not history. Past the terminal
/// history cap its owner routing, relay exception and start-up stand; a replacement
/// retires it, a revoke retires it, an unrelated ceremony cannot.
#[test]
fn current_authority_survives_terminal_history_pressure_and_is_retired_only_by_replacement_or_revoke()
 {
    use crate::domain::services::pairing::MAX_TERMINAL_KEPT;
    let fx = Fx::new();
    fx.promoted(1, "srv", 3);
    for n in 0..=u32::try_from(MAX_TERMINAL_KEPT).unwrap() + 4 {
        let mut ceremony = [0xAA_u8; 16];
        ceremony[..4].copy_from_slice(&n.to_be_bytes());
        fx.journal
            .begin_pending(Hex(ceremony), &format!("tmp{n}"), key_bytes(7))
            .unwrap();
        fx.journal.cancel(&Hex(ceremony)).unwrap();
    }
    assert_eq!(fx.state(1), GrantState::Committed, "the record was pruned");
    assert!(fx.journal.is_paired("srv"));
    assert_eq!(fx.journal.promoted_aliases().len(), 1);
    assert_eq!(owner_routing(fx.dir.path(), "srv"), OwnerRouting::Owner);
    let map = peer_dial_map_from_workspace(fx.dir.path(), &RelaySet::empty());
    assert!(
        map.get(&peer(3)).is_some() && map.is_pairing_route(&peer(3)),
        "the relay exception disappeared with the history"
    );
    assert!(
        fx.restarted().recover_at_start(),
        "start-up stopped the transport owner"
    );
    // A replacement retires exactly its predecessor.
    fx.pending(2, "srv", 3);
    assert_eq!(fx.journal.commit(&id(2)).unwrap(), GrantState::Committed);
    assert_eq!(fx.state(1), GrantState::Cancelled);
    assert_eq!(fx.state(2), GrantState::Committed);
    assert!(fx.journal.is_paired("srv"));
    // A revoke retires the current one.
    fx.journal.revoke("srv").unwrap();
    assert!(!fx.journal.is_paired("srv") && !fx.journal.any_paired());
}

impl Fx {
    fn restarted(&self) -> PairJournal {
        PairJournal::for_workspace(self.dir.path())
    }
}

/// R3-262-04: a route an earlier build left marked paired, with no promoted pairing
/// behind it, is refreshed by a ticket like any ordinary route (the raw bit is not
/// authority), keeps the independent pin beside it, and never held the pairing's relay
/// exception. A route a current pairing stands behind is not refreshed.
#[test]
fn a_legacy_paired_route_refreshes_without_losing_its_pin_or_gaining_the_exception() {
    let fx = Fx::new();
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(3)).unwrap();
    legacy_paired_entry(&fx.reach(), "srv", &relay_address(3, RELAY), 1);
    let denied = |fx: &Fx| {
        let map = peer_dial_map_from_workspace(fx.dir.path(), &RelaySet::empty());
        map.get(&peer(3)).is_none() && !map.is_pairing_route(&peer(3))
    };
    assert!(denied(&fx), "premise: the legacy route holds no exception");
    let refreshed = relay_address(3, "https://refreshed.example/");
    record_peer_reach(&fx.reach(), &fx.config(), "srv", &peer(3), &refreshed, 9).unwrap();
    let entry = fx.entry("srv").unwrap();
    assert_eq!(
        (entry.address.clone(), entry.paired),
        (refreshed.clone(), false),
        "the raw paired bit shielded a legacy route from refresh"
    );
    assert!(!entry.rev.is_empty());
    assert_eq!(fx.pinned_aliases(), ["srv"], "the independent pin stays");
    assert!(
        denied(&fx),
        "and the refreshed route has no exception either"
    );
    // The configured ordinary relay stays usable for a legacy route.
    let configured: RelaySet = [RELAY.to_owned()].into_iter().collect();
    legacy_paired_entry(&fx.reach(), "srv", &relay_address(3, RELAY), 1);
    let map = peer_dial_map_from_workspace(fx.dir.path(), &configured);
    assert!(map.get(&peer(3)).is_some() && !map.is_pairing_route(&peer(3)));
    // Control: a route a current pairing stands behind is the pairing's.
    let paired = Fx::new();
    let grant = paired.promoted(1, "srv", 3);
    pin_peer_in_workspace_config(&paired.config(), "srv", &pinned(3)).unwrap();
    record_peer_reach(
        &paired.reach(),
        &paired.config(),
        "srv",
        &peer(3),
        &refreshed,
        9,
    )
    .unwrap();
    assert_eq!(paired.entry("srv").unwrap().rev, grant.route_new);
    assert!(paired.journal.is_paired("srv"));
}

// ── W4: durability is not visibility ────────────────────────────────────────

fn ledger_bytes(fx: &Fx) -> Vec<u8> {
    std::fs::read(&fx.journal.path).unwrap()
}

/// R3-262-05 / R2: the rename of the **intent** succeeds and the directory sync after
/// it fails. The bytes read back, unchanged, and are not durable: recovery, a cancel, a
/// join and a snapshot all refuse to consume them (retrying the real sync each time and
/// failing the same way) until a real sync succeeds, and only then is the promotion
/// finished.
#[test]
fn a_failed_directory_sync_after_the_intent_blocks_every_consumer_until_the_real_sync_succeeds() {
    let fx = Fx::new();
    fx.pending(1, "srv", 3);
    let grant = fx.journal.begin_proving(&id(1)).unwrap().unwrap();
    let rustain = fx.rustain();
    // The barrier passes, the intent's own sync after its rename fails, and stays failed.
    dir_sync_fault::inject_after(&rustain, 1, None);
    let error = fx
        .journal
        .promote(&PairJournal::proof_for(&grant))
        .unwrap_err();
    assert!(matches!(error, JournalError::Write(_)), "{error:?}");
    assert_eq!(
        fx.state(1),
        GrantState::Committing,
        "premise: the intent is visible"
    );
    let visible = ledger_bytes(&fx);
    let before = dir_sync_fault::attempts(&rustain);
    // Every consumer refuses, on unchanged reads, and writes nothing.
    assert!(matches!(
        fx.journal.recover(),
        Err(JournalError::DurabilityUnknown(_))
    ));
    assert!(matches!(
        fx.journal.cancel(&id(1)),
        Err(JournalError::DurabilityUnknown(_))
    ));
    assert!(matches!(
        fx.journal.snapshot(),
        Err(JournalError::DurabilityUnknown(_))
    ));
    assert!(!fx.journal.is_paired("srv") && !fx.journal.any_paired());
    assert!(!fx.restarted().recover_at_start());
    let saved = fx.journal.saved(&grant);
    assert!(
        saved.unknown.is_some() && !saved.joined && saved.operator_pin == Known::Unknown,
        "{saved:?}"
    );
    assert_eq!(ledger_bytes(&fx), visible, "a blocked consumer wrote");
    assert!(
        dir_sync_fault::attempts(&rustain) > before,
        "the barrier did not retry the real sync"
    );
    assert!(fx.pinned_aliases().is_empty(), "nothing was activated");
    // The real barrier succeeds: only now is the proven promotion finished.
    dir_sync_fault::heal(&rustain);
    fx.journal.recover().unwrap();
    assert_eq!(fx.state(1), GrantState::Committed);
    assert!(fx.journal.is_paired("srv"));
}

/// R3-262-05 / R2: the **committed marker**'s rename succeeds and its directory sync
/// fails. The ledger reads `Committed`, the pin and the exact route are there, and still
/// nothing may call it durable: the join, the owner routing and start-up refuse until the
/// barrier succeeds, and then (only then) the same state is paired.
#[test]
fn a_failed_directory_sync_after_the_marker_is_never_a_durable_success() {
    // How many directory syncs a recovery of the intent makes, measured on a twin.
    let twin = Fx::new();
    twin.pending(1, "srv", 3);
    twin.journal.stage_commit(&id(1)).unwrap();
    let measured = dir_sync_fault::attempts(&twin.rustain());
    twin.journal.recover().unwrap();
    let syncs = dir_sync_fault::attempts(&twin.rustain()) - measured;
    assert!(
        syncs >= 3,
        "premise: barrier, route, pin and marker sync ({syncs})"
    );

    let fx = Fx::new();
    fx.pending(1, "srv", 3);
    let grant = fx.journal.stage_commit(&id(1)).unwrap();
    let rustain = fx.rustain();
    // Everything succeeds but the last sync of the recovery: the marker's.
    dir_sync_fault::inject_after(&rustain, syncs - 1, None);
    assert!(matches!(fx.journal.recover(), Err(JournalError::Write(_))));
    assert_eq!(
        fx.state(1),
        GrantState::Committed,
        "premise: the marker reads"
    );
    assert!(
        fx.pinned_aliases().is_empty(),
        "the pairing never wrote the operator roster"
    );
    assert!(
        fx.entry("srv")
            .is_some_and(|entry| entry.rev == grant.route_new)
    );
    assert!(
        !fx.journal.is_paired("srv"),
        "an undurable marker was joined"
    );
    assert!(!fx.journal.any_paired());
    assert_ne!(owner_routing(fx.dir.path(), "srv"), OwnerRouting::Owner);
    assert!(fx.journal.promoted_aliases().is_empty());
    assert!(fx.journal.saved(&grant).unknown.is_some());
    // The same bytes, once a real sync succeeds, are the pairing.
    dir_sync_fault::heal(&rustain);
    assert!(fx.journal.is_paired("srv"));
    assert!(fx.journal.saved(&grant).joined);
}

/// R3-262-05 / R2: a pin, a route or a ledger that cannot be read is **unknown**, never
/// absent, and each is judged on its own.
#[test]
fn unreadable_files_are_unknown_not_absent() {
    for damaged in ["pin", "route", "ledger"] {
        let fx = Fx::new();
        let grant = fx.promoted(1, "srv", 3);
        let path = match damaged {
            "pin" => fx.config(),
            "route" => fx.reach(),
            _ => fx.journal.path.clone(),
        };
        std::fs::write(&path, "{ not json").unwrap();
        let saved = fx.journal.saved(&grant);
        match damaged {
            "pin" => assert_eq!(saved.operator_pin, Known::Unknown, "{saved:?}"),
            "route" => assert_eq!(saved.route, Known::Unknown, "{saved:?}"),
            _ => assert_eq!(saved.state, None, "{saved:?}"),
        }
        assert!(!saved.joined, "{damaged}: a damaged file still joined");
        assert!(!fx.journal.is_paired("srv"), "{damaged}");
    }
}

// ── W6: notices ─────────────────────────────────────────────────────────────

/// A record an earlier build committed on the votes alone (committed, no evidence).
fn legacy_record(fx: &Fx, n: u8, alias: &str, seed: u8) {
    fx.pending(n, alias, seed);
    let text = std::fs::read_to_string(&fx.journal.path).unwrap();
    std::fs::write(
        &fx.journal.path,
        text.replace("\"Pending\"", "\"Committed\""),
    )
    .unwrap();
}

/// R3-262-09 / R6: the notice states what the roster holds for the old record (a
/// matching pin, none, another key, or an unreadable roster) and says only that the
/// pairing-specific relay exception is gone; an operator-configured relay still carries
/// ordinary traffic, and an exact current replacement silences it.
#[test]
fn legacy_notices_state_the_pin_the_roster_holds_and_only_the_exception_that_is_gone() {
    // A matching pin.
    let fx = Fx::new();
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(3)).unwrap();
    legacy_record(&fx, 1, "srv", 3);
    legacy_paired_entry(&fx.reach(), "srv", &relay_address(3, RELAY), 1);
    let notice = fx.restarted().legacy_notice().expect("unresolved");
    assert!(notice.contains("still pins that peer"), "{notice}");
    assert!(
        notice.contains("pairing-specific relay exception")
            && notice.contains("relay you configured yourself still carries ordinary traffic"),
        "{notice}"
    );
    assert!(
        !notice.contains("no longer carries")
            && !notice.contains("no longer admits")
            && !notice.contains("loses all"),
        "a categorical traffic claim: {notice}"
    );
    // The configured ordinary relay really does carry it.
    let configured: RelaySet = [RELAY.to_owned()].into_iter().collect();
    let map = peer_dial_map_from_workspace(fx.dir.path(), &configured);
    assert!(map.get(&peer(3)).is_some() && !map.is_pairing_route(&peer(3)));

    // No pin at all.
    let fx = Fx::new();
    legacy_record(&fx, 1, "srv", 3);
    let notice = fx.restarted().legacy_notice().expect("unresolved");
    assert!(
        notice.contains("no pin for that peer is on this machine's roster"),
        "{notice}"
    );

    // The alias now pins another key.
    let fx = Fx::new();
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(4)).unwrap();
    legacy_record(&fx, 1, "srv", 3);
    let notice = fx.restarted().legacy_notice().expect("unresolved");
    assert!(notice.contains("no longer pins that peer"), "{notice}");
    assert!(!notice.contains("still pins that peer"), "{notice}");

    // The roster cannot be read.
    let fx = Fx::new();
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(3)).unwrap();
    legacy_record(&fx, 1, "srv", 3);
    std::fs::write(fx.config(), "{ not json").unwrap();
    let notice = fx.restarted().legacy_notice().expect("unresolved");
    assert!(
        notice.contains("could not be read") && notice.contains("unknown"),
        "{notice}"
    );
    assert!(!notice.contains("still pins that peer"), "{notice}");

    // Repaired by an exact current replacement: nothing is left to report.
    let fx = Fx::new();
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(3)).unwrap();
    legacy_record(&fx, 1, "srv", 3);
    assert!(fx.restarted().legacy_notice().is_some());
    fx.pending(2, "srv", 3);
    assert_eq!(fx.journal.commit(&id(2)).unwrap(), GrantState::Committed);
    assert_eq!(fx.restarted().legacy_notice(), None);
}

/// R6-262-04: the empty-import clear is one transaction over the key **and** the route
/// identity. The alias now pinning another key (a revoke and a re-pin since the import
/// confirmed its own) leaves the entry in place, whatever the route identity says.
#[test]
fn an_empty_import_clear_refuses_when_the_alias_no_longer_pins_the_confirmed_key() {
    let fx = Fx::new();
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(3)).unwrap();
    let stale = relay_address(3, "https://stale.example/");
    record_peer_reach(&fx.reach(), &fx.config(), "srv", &peer(3), &stale, 1).unwrap();
    let judged = route_identity(&fx.reach(), "srv").unwrap();
    let rev = fx.entry("srv").expect("entry").rev;
    crate::adapters::peer_authority::p2p_config::remove_peer_from_workspace_config(
        &fx.config(),
        "srv",
    )
    .unwrap();
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(4)).unwrap();
    assert_eq!(
        clear_peer_reach_if(&fx.reach(), &fx.config(), "srv", &peer(3), &judged),
        Ok(RouteClear::KeyChanged),
        "the route identity alone cleared an entry of an alias that names another key"
    );
    assert_eq!(fx.entry("srv").expect("kept").rev, rev);
    // Control: the key the import confirmed, and the route as judged.
    assert_eq!(
        clear_peer_reach_if(&fx.reach(), &fx.config(), "srv", &peer(4), &judged),
        Ok(RouteClear::Cleared)
    );
}

/// R6-262-04: a refresh of a saved **paired** route is refused when the pairing state
/// cannot be established, even though the rest of the snapshot is readable. An
/// unreadable ledger is not "no pairing".
#[test]
fn a_paired_route_is_not_refreshed_while_its_ledger_is_unreadable() {
    let fx = Fx::new();
    let grant = fx.promoted(1, "srv", 3);
    let before = fx.entry("srv").expect("the pairing's route");
    assert!(before.paired && before.rev == grant.route_new);
    std::fs::write(&fx.journal.path, "{ not json").unwrap();
    let refreshed = relay_address(3, "https://refresh.example/");
    let result = record_peer_reach(&fx.reach(), &fx.config(), "srv", &peer(3), &refreshed, 9);
    assert!(
        result
            .as_ref()
            .is_err_and(|why| why.contains("cannot be established")),
        "{result:?}"
    );
    let after = fx.entry("srv").expect("still filed");
    assert_eq!(
        (after.rev, after.address),
        (before.rev, before.address),
        "an unreadable ledger was taken for no pairing and the route was overwritten"
    );
}

/// R6-262-04: an entry an earlier build wrote has no revision. Two different legacy
/// addresses under one alias never share a live identity, so a live route staged from
/// one is not reused for the other.
#[test]
fn revisionless_legacy_routes_never_share_a_live_identity() {
    let fx = Fx::new();
    pin_peer_in_workspace_config(&fx.config(), "srv", &pinned(3)).unwrap();
    std::fs::create_dir_all(fx.rustain()).unwrap();
    let rev_of = |fx: &Fx| {
        crate::adapters::peer_authority::current_route(fx.dir.path(), &peer(3))
            .expect("a current route")
            .rev
    };
    legacy_paired_entry(&fx.reach(), "srv", &relay_address(3, RELAY), 1);
    let first = rev_of(&fx);
    legacy_paired_entry(
        &fx.reach(),
        "srv",
        &relay_address(3, "https://other.example/"),
        1,
    );
    let second = rev_of(&fx);
    assert!(
        !first.is_empty() && !second.is_empty(),
        "an empty revision is no identity"
    );
    assert_ne!(
        first, second,
        "two legacy addresses shared one live identity"
    );
    // The same entry reads the same.
    assert_eq!(rev_of(&fx), second);
}
