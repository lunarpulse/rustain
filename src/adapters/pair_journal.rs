//! Durable pairing state (Story 26.2, ADR-26-2-01 §§3–5).
//!
//! Two stores, both private files written with the roster's own atomic
//! temp-fsync-rename-fsync routine and never read by the strict roster loader:
//!
//! * [`PairJournal`], an **endpoint's** grants and revoke fences
//!   (`.rustain/p2p-pairing.json`). Every transition runs under the same
//!   `p2p.json.lock` as manual `peer add` / `peer revoke`, so a finalizer and a
//!   revoke are ordered by one serialization. Recovery runs first in every
//!   transition: interrupted revokes complete before any finalizer, and an
//!   accepted decision whose pin was interrupted is completed idempotently or,
//!   if a revoke fenced it meanwhile, ended without a pin.
//! * [`RegistrarStore`], the registrar's [`Registry`] (mint budget, ceremonies).
//!
//! An unreadable state file fails closed: nothing commits and nothing is
//! forgotten.

use std::path::{Path, PathBuf};

use base64::Engine as _;

use crate::adapters::p2p_config::{
    P2pConfigWriteLock, load_workspace_p2p_config, pin_peer_locked, remove_peer_locked,
    write_config_atomically,
};
use crate::domain::models::{P2pConfigState, PinnedKey};
use crate::domain::services::pairing::{
    CeremonyId, EndpointLedger, Fence, Grant, GrantState, LedgerRefusal, PreviousState, PublicKey,
    Registry,
};
use crate::domain::services::peer_admission::{PeerImportVerdict, peer_import_verdict};
use crate::infrastructure::paths::workspace_p2p_pairing_path;

/// Why a journal transition did not happen.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JournalError {
    /// The state file or the roster cannot be read or parsed. Nothing was done.
    #[error("pairing state is unreadable: {0}")]
    Unreadable(String),
    /// The ledger refused the transition.
    #[error("pairing refused: {0:?}")]
    Ledger(LedgerRefusal),
    /// The state or the roster could not be written.
    #[error("pairing state could not be written: {0}")]
    Write(String),
}

/// One endpoint's pairing journal for a workspace.
#[derive(Debug, Clone)]
pub struct PairJournal {
    path: PathBuf,
    config_path: PathBuf,
}

impl PairJournal {
    /// The journal of `workspace`, beside its `p2p.json`.
    #[must_use]
    pub fn for_workspace(workspace: &Path) -> Self {
        Self {
            path: workspace_p2p_pairing_path(workspace),
            config_path: crate::infrastructure::paths::workspace_p2p_config_path(workspace),
        }
    }

    /// Whether any pairing state was ever recorded here. A workspace that never
    /// paired has nothing to fence and its revoke behaves exactly as before.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    fn load(&self) -> Result<EndpointLedger, JournalError> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|error| JournalError::Unreadable(error.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(EndpointLedger::default())
            }
            Err(error) => Err(JournalError::Unreadable(error.to_string())),
        }
    }

    /// One serialized transition: lock, load, recover (when `recover`), apply
    /// `step`, persist if anything changed.
    fn transact<R>(
        &self,
        recover: bool,
        step: impl FnOnce(&mut EndpointLedger) -> Result<R, JournalError>,
    ) -> Result<R, JournalError> {
        let lock = P2pConfigWriteLock::acquire(&self.config_path).map_err(JournalError::Write)?;
        let mut ledger = self.load()?;
        let before = ledger.clone();
        if recover {
            self.recover_locked(&mut ledger, &lock)?;
        }
        let result = step(&mut ledger);
        if ledger != before {
            let body = serde_json::to_string_pretty(&ledger)
                .map_err(|error| JournalError::Write(error.to_string()))?;
            write_config_atomically(&self.path, ".p2p-pairing-", &format!("{body}\n"))
                .map_err(JournalError::Write)?;
        }
        result
    }

    /// Interrupted revokes first, then interrupted pin staging.
    fn recover_locked(
        &self,
        ledger: &mut EndpointLedger,
        lock: &P2pConfigWriteLock,
    ) -> Result<(), JournalError> {
        for fence in ledger.revoking().to_vec() {
            self.remove_covered_pin(&fence, lock)?;
            ledger.revoke_done(fence.generation);
        }
        for grant in ledger.committing() {
            self.stage_pin(ledger, &grant, lock)?;
        }
        Ok(())
    }

    /// Remove the pin a revoke covers, if it is still there.
    fn remove_covered_pin(
        &self,
        fence: &Fence,
        lock: &P2pConfigWriteLock,
    ) -> Result<(), JournalError> {
        let peers = match load_workspace_p2p_config(&self.config_path) {
            P2pConfigState::Absent => return Ok(()),
            P2pConfigState::Malformed { reason } => return Err(JournalError::Unreadable(reason)),
            P2pConfigState::Present(peers) => peers,
        };
        let covered = peers.iter().find(|peer| {
            fence.alias.as_deref() == Some(peer.id.as_str())
                || peer
                    .pinned_identity()
                    .is_some_and(|id| fence.peer.as_deref() == Some(id.as_str()))
        });
        match covered {
            Some(peer) => {
                remove_peer_locked(&self.config_path, &peer.id, lock).map_err(JournalError::Write)
            }
            None => Ok(()),
        }
    }

    /// Pin an accepted grant (idempotent), or end it if the roster now refuses
    /// it. An I/O failure leaves it `Committing` for the next recovery.
    fn stage_pin(
        &self,
        ledger: &mut EndpointLedger,
        grant: &Grant,
        lock: &P2pConfigWriteLock,
    ) -> Result<(), JournalError> {
        let x = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(grant.key.0);
        let key = PinnedKey::parse("EdDSA", x, None)
            .map_err(|error| JournalError::Unreadable(error.to_string()))?;
        let config = load_workspace_p2p_config(&self.config_path);
        match peer_import_verdict(&grant.alias, &key, &config) {
            PeerImportVerdict::Pin | PeerImportVerdict::AlreadyPinned => {
                pin_peer_locked(&self.config_path, &grant.alias, &key, lock)
                    .map_err(JournalError::Write)?;
                ledger.finish_commit(&grant.ceremony);
            }
            PeerImportVerdict::RefuseUnreadable { reason } => {
                return Err(JournalError::Unreadable(reason));
            }
            // A different key under that alias, the key under another alias, or an
            // unusable alias: the roster says no, and a conflict never heals.
            _ => ledger.cancel(&grant.ceremony),
        }
        Ok(())
    }

    /// Record a pending grant **before** the local *yes* is sent.
    pub fn begin_pending(
        &self,
        ceremony: CeremonyId,
        alias: &str,
        remote: PublicKey,
    ) -> Result<(), JournalError> {
        self.transact(true, |ledger| {
            ledger
                .begin_pending(ceremony, alias, remote)
                .map_err(JournalError::Ledger)
        })
    }

    /// Accept the publisher's decision: durable intent to pin. Refused if a
    /// revoke fenced the grant, or the ID is unknown or ended.
    pub fn stage_commit(&self, ceremony: &CeremonyId) -> Result<Grant, JournalError> {
        // The ledger persists a refusal that ended the grant (a fenced one).
        self.transact(true, |ledger| {
            ledger.begin_commit(ceremony).map_err(JournalError::Ledger)
        })
    }

    /// Complete interrupted revokes and pin staging. Runs at startup and before
    /// any other transition.
    pub fn recover(&self) -> Result<(), JournalError> {
        self.transact(true, |_| Ok(()))
    }

    /// Accept a decision and pin: [`Self::stage_commit`] then [`Self::recover`].
    /// Returns where the grant ended up (`Committed`, or `Cancelled` if the roster
    /// refused the pin).
    pub fn commit(&self, ceremony: &CeremonyId) -> Result<GrantState, JournalError> {
        self.stage_commit(ceremony)?;
        self.recover()?;
        self.grant(ceremony)?
            .map(|grant| grant.state)
            .ok_or(JournalError::Ledger(LedgerRefusal::Unknown))
    }

    /// End a live grant without a pin. Never removes an existing pin.
    pub fn cancel(&self, ceremony: &CeremonyId) -> Result<(), JournalError> {
        self.transact(true, |ledger| {
            ledger.cancel(ceremony);
            Ok(())
        })
    }

    /// A revoke by `alias` and/or peer identity: advance the generation and end
    /// every covered live grant, **before** the pin is removed and whether or not
    /// one exists. `Ok(None)` and no file touched when this workspace never
    /// paired.
    pub fn fence_revoke(
        &self,
        alias: Option<&str>,
        peer: Option<&str>,
    ) -> Result<Option<u64>, JournalError> {
        if !self.exists() {
            return Ok(None);
        }
        self.transact(true, |ledger| Ok(Some(ledger.revoke(alias, peer))))
    }

    /// The requested pin is gone: the revoke is no longer owed. Does not run
    /// recovery, so it cannot remove anything itself.
    pub fn finish_revoke(&self, generation: u64) -> Result<(), JournalError> {
        self.transact(false, |ledger| {
            ledger.revoke_done(generation);
            Ok(())
        })
    }

    /// One grant, for status.
    pub fn grant(&self, ceremony: &CeremonyId) -> Result<Option<Grant>, JournalError> {
        Ok(self.load()?.grant(ceremony).cloned())
    }
}

/// The registrar's persisted [`Registry`].
#[derive(Debug, Clone)]
pub struct RegistrarStore {
    path: PathBuf,
}

impl RegistrarStore {
    /// A store at `path` (a file in the registrar's private state directory).
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// What the last run left: nothing, something unreadable, or its state.
    #[must_use]
    pub fn load(&self) -> PreviousState {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str::<Registry>(&text)
                .map_or(PreviousState::Unreadable, PreviousState::Loaded),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => PreviousState::Fresh,
            Err(_) => PreviousState::Unreadable,
        }
    }

    /// Persist durably (temp, fsync, rename, directory fsync).
    pub fn save(&self, registry: &Registry) -> Result<(), String> {
        let body = serde_json::to_string_pretty(registry).map_err(|error| error.to_string())?;
        write_config_atomically(&self.path, ".p2p-registrar-", &format!("{body}\n"))
    }
}

#[cfg(target_os = "linux")]
pub use boottime::BoottimeClock;

#[cfg(target_os = "linux")]
mod boottime {
    use crate::domain::services::pairing::{ClockReading, Hex, RegistrarClock};

    /// `CLOCK_BOOTTIME` (suspend-inclusive) with the kernel boot ID.
    #[derive(Debug, Clone, Copy)]
    pub struct BoottimeClock {
        boot: Hex<16>,
    }

    impl BoottimeClock {
        /// Read the boot ID once.
        pub fn new() -> Result<Self, String> {
            let text = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .map_err(|error| format!("reading the boot id: {error}"))?;
            let bytes = hex::decode(text.trim().replace('-', ""))
                .map_err(|error| format!("the boot id is not a UUID: {error}"))?;
            let boot = <[u8; 16]>::try_from(bytes).map_err(|_| "the boot id is not 16 bytes")?;
            Ok(Self { boot: Hex(boot) })
        }
    }

    impl RegistrarClock for BoottimeClock {
        fn now(&self) -> ClockReading {
            // SAFETY: an all-zero `timespec` is a valid out-parameter.
            let mut spec: libc::timespec = unsafe { std::mem::zeroed() };
            // SAFETY: valid pointer; `CLOCK_BOOTTIME` is always available on Linux.
            unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut spec) };
            let nanos = u64::try_from(spec.tv_sec)
                .unwrap_or(0)
                .saturating_mul(1_000_000_000)
                .saturating_add(u64::try_from(spec.tv_nsec).unwrap_or(0));
            ClockReading {
                boot: self.boot,
                nanos,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use ed25519_dalek::SigningKey;

    use super::*;
    use crate::adapters::p2p_config::pin_peer_in_workspace_config;
    use crate::domain::models::PeerId;
    use crate::domain::services::pairing::{ClockReading, Hex};

    fn key_bytes(seed: u8) -> PublicKey {
        Hex(SigningKey::from_bytes(&[seed; 32])
            .verifying_key()
            .to_bytes())
    }

    fn pinned(seed: u8) -> PinnedKey {
        let x = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key_bytes(seed).0);
        PinnedKey::parse("EdDSA", x, None).unwrap()
    }

    fn id(byte: u8) -> CeremonyId {
        Hex([byte; 16])
    }

    struct Workspace {
        dir: tempfile::TempDir,
        journal: PairJournal,
    }

    impl Workspace {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let journal = PairJournal::for_workspace(dir.path());
            Self { dir, journal }
        }

        /// A new process over the same files.
        fn restarted(&self) -> PairJournal {
            PairJournal::for_workspace(self.dir.path())
        }

        fn config(&self) -> PathBuf {
            crate::infrastructure::paths::workspace_p2p_config_path(self.dir.path())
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

    #[test]
    fn a_pending_grant_pins_only_when_committed_and_only_once() {
        let ws = Workspace::new();
        ws.journal
            .begin_pending(id(1), "srv", key_bytes(3))
            .unwrap();
        assert!(ws.pinned_aliases().is_empty(), "pending is not trust");
        assert_eq!(ws.journal.commit(&id(1)).unwrap(), GrantState::Committed);
        assert_eq!(ws.pinned_aliases(), ["srv"]);
        let identity = PeerId::from_public_key(&key_bytes(3).0).unwrap();
        assert_eq!(
            ws.journal.grant(&id(1)).unwrap().unwrap().remote,
            identity.as_str()
        );
        assert_eq!(
            ws.journal.commit(&id(1)),
            Err(JournalError::Ledger(LedgerRefusal::Terminal))
        );
        assert_eq!(
            ws.journal.commit(&id(9)),
            Err(JournalError::Ledger(LedgerRefusal::Unknown)),
            "an unknown ID never commits"
        );
    }

    /// Crash after the durable intent, before the pin: the next start finishes it.
    #[test]
    fn an_interrupted_commit_is_completed_exactly_once_on_recovery() {
        let ws = Workspace::new();
        ws.journal
            .begin_pending(id(1), "srv", key_bytes(3))
            .unwrap();
        ws.journal.stage_commit(&id(1)).unwrap();
        assert!(ws.pinned_aliases().is_empty(), "the crash left no pin");
        let restarted = ws.restarted();
        restarted.recover().unwrap();
        assert_eq!(ws.pinned_aliases(), ["srv"]);
        assert_eq!(
            restarted.grant(&id(1)).unwrap().unwrap().state,
            GrantState::Committed
        );
        restarted.recover().unwrap();
        assert_eq!(ws.pinned_aliases(), ["srv"], "idempotent");
    }

    /// AC8 `revoke_precedes_late_finalizer` (component form): the revoke names an
    /// alias that has no pin yet; after a restart the old commit gets nothing.
    /// Protects RR-262-4 (stale regrant).
    #[test]
    fn a_revoke_of_a_staged_but_unpinned_alias_beats_the_late_finalizer() {
        for target in [
            (Some("srv"), None),
            (
                None,
                Some(
                    PeerId::from_public_key(&key_bytes(3).0)
                        .unwrap()
                        .as_str()
                        .to_owned(),
                ),
            ),
        ] {
            let ws = Workspace::new();
            ws.journal
                .begin_pending(id(1), "srv", key_bytes(3))
                .unwrap();
            let generation = ws
                .journal
                .fence_revoke(target.0, target.1.as_deref())
                .unwrap()
                .unwrap();
            // The pin never existed, so removal has nothing to do.
            ws.restarted().finish_revoke(generation).unwrap();
            let late = ws.restarted().commit(&id(1));
            assert!(
                matches!(
                    late,
                    Err(JournalError::Ledger(
                        LedgerRefusal::Terminal | LedgerRefusal::Superseded
                    ))
                ),
                "{late:?}"
            );
            assert!(ws.pinned_aliases().is_empty(), "no pin and no route");
            // A ceremony that begins after the revoke is fresh and may pin.
            ws.restarted()
                .begin_pending(id(2), "srv", key_bytes(3))
                .unwrap();
            assert_eq!(
                ws.restarted().commit(&id(2)).unwrap(),
                GrantState::Committed
            );
        }
    }

    /// Crash between the fence and the removal: recovery removes the pin before
    /// anything else, and an unrelated pin survives. Protects RR-262-4.
    #[test]
    fn an_interrupted_revoke_is_finished_before_any_finalizer_and_spares_other_pins() {
        let ws = Workspace::new();
        pin_peer_in_workspace_config(&ws.config(), "srv", &pinned(3)).unwrap();
        pin_peer_in_workspace_config(&ws.config(), "keep", &pinned(4)).unwrap();
        ws.journal
            .begin_pending(id(1), "srv", key_bytes(3))
            .unwrap();
        ws.journal
            .begin_pending(id(2), "new", key_bytes(5))
            .unwrap();
        ws.journal.fence_revoke(Some("srv"), None).unwrap().unwrap();
        // Crash here: the pin is still in the roster, the removal is owed.
        assert_eq!(ws.pinned_aliases(), ["keep", "srv"]);
        let restarted = ws.restarted();
        // The first thing a restarted process does for another ceremony recovers.
        restarted.stage_commit(&id(2)).unwrap();
        assert_eq!(ws.pinned_aliases(), ["keep"], "the revoke completed first");
        restarted.recover().unwrap();
        assert_eq!(ws.pinned_aliases(), ["keep", "new"]);
        assert!(restarted.commit(&id(1)).is_err());
    }

    /// Aborting an attempt keeps an independent pre-existing pin; an explicit
    /// revoke removes it.
    #[test]
    fn aborting_keeps_an_existing_pin_and_only_revoke_removes_it() {
        let ws = Workspace::new();
        pin_peer_in_workspace_config(&ws.config(), "srv", &pinned(3)).unwrap();
        ws.journal
            .begin_pending(id(1), "srv", key_bytes(3))
            .unwrap();
        ws.journal.cancel(&id(1)).unwrap();
        assert_eq!(ws.pinned_aliases(), ["srv"]);
        let generation = ws.journal.fence_revoke(Some("srv"), None).unwrap().unwrap();
        ws.journal.recover().unwrap();
        ws.journal.finish_revoke(generation).unwrap();
        assert!(ws.pinned_aliases().is_empty());
    }

    /// A conflicting roster ends the grant instead of looping on recovery.
    #[test]
    fn a_roster_that_refuses_the_pin_ends_the_grant() {
        let ws = Workspace::new();
        pin_peer_in_workspace_config(&ws.config(), "srv", &pinned(9)).unwrap();
        ws.journal
            .begin_pending(id(1), "srv", key_bytes(3))
            .unwrap();
        assert_eq!(ws.journal.commit(&id(1)).unwrap(), GrantState::Cancelled);
        assert_eq!(ws.pinned_aliases(), ["srv"]);
        let identity = PeerId::from_public_key(&key_bytes(9).0).unwrap();
        let on_file = match load_workspace_p2p_config(&ws.config()) {
            P2pConfigState::Present(peers) => peers[0].pinned_identity(),
            other => panic!("{other:?}"),
        };
        assert_eq!(on_file, Some(identity), "the existing pin was not replaced");
    }

    /// Off check: a workspace that never paired is untouched by a revoke.
    #[test]
    fn a_revoke_in_a_workspace_that_never_paired_creates_nothing() {
        let ws = Workspace::new();
        assert_eq!(ws.journal.fence_revoke(Some("srv"), None), Ok(None));
        assert!(
            !ws.dir.path().join(".rustain").exists(),
            "no directory, no lock"
        );
    }

    #[test]
    fn an_unreadable_journal_fails_closed_and_is_never_overwritten() {
        let ws = Workspace::new();
        ws.journal
            .begin_pending(id(1), "srv", key_bytes(3))
            .unwrap();
        std::fs::write(&ws.journal.path, "{ not json").unwrap();
        assert!(matches!(
            ws.journal.commit(&id(1)),
            Err(JournalError::Unreadable(_))
        ));
        assert!(matches!(
            ws.journal.fence_revoke(Some("srv"), None),
            Err(JournalError::Unreadable(_))
        ));
        assert!(ws.pinned_aliases().is_empty());
        assert_eq!(
            std::fs::read_to_string(&ws.journal.path).unwrap(),
            "{ not json"
        );
    }

    /// A finalizer and a manual roster writer take one lock.
    #[test]
    fn the_finalizer_waits_for_a_manual_writer_holding_the_roster_lock() {
        let ws = Workspace::new();
        ws.journal
            .begin_pending(id(1), "srv", key_bytes(3))
            .unwrap();
        let guard = P2pConfigWriteLock::acquire(&ws.config()).unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let journal = ws.journal.clone();
        let finalizer = std::thread::spawn(move || {
            let outcome = journal.commit(&id(1));
            done_tx.send(()).unwrap();
            outcome
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the finalizer ran inside the manual writer's lock"
        );
        drop(guard);
        assert_eq!(finalizer.join().unwrap().unwrap(), GrantState::Committed);
    }

    #[test]
    fn the_registrar_store_round_trips_and_a_damaged_file_is_unreadable_not_fresh() {
        use crate::domain::services::pairing::{MINT_WINDOW, MintRefusal};
        let dir = tempfile::tempdir().unwrap();
        let store = RegistrarStore::new(dir.path().join("registrar.json"));
        assert!(matches!(store.load(), PreviousState::Fresh));
        let boot = Hex([4; 16]);
        let now = ClockReading {
            boot,
            nanos: 1_000_000_000,
        };
        let mut registry = Registry::default();
        registry
            .mint(id(1), "o".into(), key_bytes(1), &[1; 32], &now)
            .unwrap();
        store.save(&registry).unwrap();
        let PreviousState::Loaded(loaded) = store.load() else {
            panic!("saved state must load");
        };
        assert_eq!(loaded, registry);
        std::fs::write(dir.path().join("registrar.json"), "garbage").unwrap();
        let PreviousState::Unreadable = store.load() else {
            panic!("garbage is not a first start");
        };
        let mut recovered = Registry::recover(store.load(), &now);
        assert!(matches!(
            recovered.mint(id(2), "o".into(), key_bytes(1), &[2; 32], &now),
            Err(MintRefusal::Quiet { retry_after }) if retry_after == MINT_WINDOW
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_boottime_clock_is_monotonic_and_names_this_boot() {
        use crate::domain::services::pairing::RegistrarClock as _;
        let clock = BoottimeClock::new().unwrap();
        let (first, second) = (clock.now(), clock.now());
        assert!(first.nanos > 0 && second.nanos >= first.nanos);
        assert_eq!(first.boot, second.boot);
        assert_ne!(first.boot, Hex([0; 16]));
    }
}
