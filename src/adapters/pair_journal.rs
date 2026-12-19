//! Durable pairing state (Story 26.2, ADR-26-2-01 §§3–5).
//!
//! Two stores, both private files written with the roster's own atomic
//! temp-fsync-rename-fsync routine and never read by the strict roster loader:
//!
//! * [`PairJournal`], an **endpoint's** grants and revoke fences
//!   (`.rustain/p2p-pairing.json`). Every transition runs under the same
//!   `p2p.json.lock` as manual `peer add` / `peer revoke`, so a finalizer and a
//!   revoke are ordered by one serialization. Recovery runs first in every
//!   transition *except a revoke*, which fences first: interrupted revokes
//!   complete before any finalizer, and an accepted decision whose pin was
//!   interrupted is completed idempotently or, if a revoke fenced it meanwhile,
//!   ended without a pin. A revoke resolves its target, records its fence
//!   durably, then removes the pin **and** the pairing's persisted route, all
//!   under the one lock, so nothing can re-pin between the decision and the
//!   removal.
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
use crate::domain::models::PeerId;
use crate::domain::models::{P2pConfigState, PinnedKey};
use crate::domain::services::pairing::{
    CeremonyId, EndpointLedger, Fence, Grant, GrantState, LedgerRefusal, PreviousState, PublicKey,
    Registry,
};
use crate::domain::services::peer_admission::{PeerImportVerdict, peer_import_verdict};
use crate::domain::services::peer_admission::{PeerRevokeVerdict, peer_revoke_verdict};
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

/// What a revoke found and did under the roster lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevokeOutcome {
    /// A pin (and its paired route) was removed.
    Removed {
        /// The alias that was pinned.
        alias: String,
        /// Its identity, when the pin had one.
        peer: Option<PeerId>,
    },
    /// No pin matched at the moment of the fence; every matching grant is ended.
    NothingRecorded,
    /// The roster did not parse: nothing was fenced or removed.
    RosterUnreadable(String),
}

/// One endpoint's pairing journal for a workspace.
#[derive(Debug, Clone)]
pub struct PairJournal {
    path: PathBuf,
    config_path: PathBuf,
    reach_path: PathBuf,
}

impl PairJournal {
    /// The journal of `workspace`, beside its `p2p.json`.
    #[must_use]
    pub fn for_workspace(workspace: &Path) -> Self {
        Self {
            path: workspace_p2p_pairing_path(workspace),
            config_path: crate::infrastructure::paths::workspace_p2p_config_path(workspace),
            reach_path: crate::infrastructure::paths::workspace_p2p_reach_path(workspace),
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
            self.save(&ledger)?;
        }
        result
    }

    fn save(&self, ledger: &EndpointLedger) -> Result<(), JournalError> {
        let body = serde_json::to_string_pretty(ledger)
            .map_err(|error| JournalError::Write(error.to_string()))?;
        write_config_atomically(&self.path, ".p2p-pairing-", &format!("{body}\n"))
            .map_err(JournalError::Write)
    }

    /// Interrupted revokes first, then interrupted pin staging.
    fn recover_locked(
        &self,
        ledger: &mut EndpointLedger,
        lock: &P2pConfigWriteLock,
    ) -> Result<(), JournalError> {
        self.settle_revokes(ledger, lock)?;
        for grant in ledger.committing() {
            self.stage_pin(ledger, &grant, lock)?;
        }
        Ok(())
    }

    /// Finish every owed revoke, oldest first, saving after each so a crash
    /// between two never repeats or loses one.
    fn settle_revokes(
        &self,
        ledger: &mut EndpointLedger,
        lock: &P2pConfigWriteLock,
    ) -> Result<(), JournalError> {
        for fence in ledger.revoking().to_vec() {
            self.retire(&fence, lock)?;
            ledger.revoke_done(fence.generation);
            self.save(ledger)?;
        }
        Ok(())
    }

    /// Retire what a revoke covers: every pin it names (the pin first, so the
    /// route is inert the moment trust is gone) and then the route the pairing
    /// persisted for each of those aliases.
    fn retire(&self, fence: &Fence, lock: &P2pConfigWriteLock) -> Result<(), JournalError> {
        let peers = match load_workspace_p2p_config(&self.config_path) {
            P2pConfigState::Absent => Vec::new(),
            P2pConfigState::Malformed { reason } => return Err(JournalError::Unreadable(reason)),
            P2pConfigState::Present(peers) => peers,
        };
        let mut aliases: Vec<String> = peers
            .iter()
            .filter(|peer| {
                fence.alias.as_deref() == Some(peer.id.as_str())
                    || peer
                        .pinned_identity()
                        .is_some_and(|id| fence.peer.as_deref() == Some(id.as_str()))
            })
            .map(|peer| peer.id.clone())
            .collect();
        for alias in &aliases {
            remove_peer_locked(&self.config_path, alias, lock).map_err(JournalError::Write)?;
        }
        aliases.extend(fence.alias.clone());
        aliases.sort();
        aliases.dedup();
        let peer = fence.peer.as_deref().and_then(|id| PeerId::parse(id).ok());
        crate::adapters::p2p_reach::clear_paired_reach_locked(
            &self.reach_path,
            &aliases,
            peer.as_ref(),
            lock,
        )
        .map_err(JournalError::Write)?;
        Ok(())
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
                // The route goes first and is inert without its pin (the dial map
                // joins reach to a pin on the very endpoint the route names). The
                // pin, the step that admits the peer, is last: whatever is
                // interrupted before it leaves nobody admitted, and a grant is
                // `Committed` (paired and reachable) only when both are persisted.
                // The next recovery repeats both idempotently.
                self.stage_route(grant, lock)?;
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

    /// Persist the peer-scoped route a grant names, beside its pin. A grant that
    /// names no relay stages nothing.
    fn stage_route(&self, grant: &Grant, lock: &P2pConfigWriteLock) -> Result<(), JournalError> {
        #[cfg(feature = "p2p")]
        if let Some(relay) = &grant.relay {
            let address = crate::adapters::iroh::relay_only_address(&grant.key.0, relay)
                .map_err(|error| JournalError::Write(error.to_string()))?;
            crate::adapters::p2p_reach::stage_paired_reach_locked(
                &self.reach_path,
                &grant.alias,
                &address,
                chrono::Utc::now().timestamp(),
                lock,
            )
            .map_err(JournalError::Write)?;
        }
        #[cfg(not(feature = "p2p"))]
        let _ = (grant, lock);
        Ok(())
    }

    /// Record a pending grant **before** the local *yes* is sent.
    pub fn begin_pending(
        &self,
        ceremony: CeremonyId,
        alias: &str,
        remote: PublicKey,
    ) -> Result<(), JournalError> {
        self.begin_pending_routed(ceremony, alias, remote, None)
    }

    /// [`Self::begin_pending`] for a peer reached through `relay`: the route is
    /// staged with the pin when the decision commits.
    pub fn begin_pending_routed(
        &self,
        ceremony: CeremonyId,
        alias: &str,
        remote: PublicKey,
        relay: Option<String>,
    ) -> Result<(), JournalError> {
        self.transact(true, |ledger| {
            ledger
                .begin_pending_routed(ceremony, alias, remote, relay)
                .map_err(JournalError::Ledger)
        })
    }

    /// Whether `alias` is a confirmed pairing: a committed grant (pin and route
    /// both persisted) for it exists. A workspace that never paired is not asked
    /// anything and creates nothing.
    #[must_use]
    pub fn is_paired(&self, alias: &str) -> bool {
        self.exists() && self.load().is_ok_and(|ledger| ledger.is_paired(alias))
    }

    /// The confirmed pairing with `peer`, as `(alias, generation)`: the alias the
    /// local roster gives it and the generation this endpoint recorded it under.
    /// `None` for a peer that was only ever pinned by hand (a legacy peer), one
    /// still pending or revoked, and in a workspace that never paired.
    #[must_use]
    pub fn paired_with(&self, peer: &PeerId) -> Option<(String, u64)> {
        if !self.exists() {
            return None;
        }
        self.load().ok().and_then(|ledger| {
            ledger
                .committed_with(peer.as_str())
                .map(|(alias, generation)| (alias.to_owned(), generation))
        })
    }

    /// Whether any confirmed pairing exists here. A pending, cancelled or fenced
    /// journal is not one: it must not bring a transport up at start.
    #[must_use]
    pub fn any_paired(&self) -> bool {
        self.exists() && self.load().is_ok_and(|ledger| ledger.any_paired())
    }

    /// Whether `alias` is a confirmed pairing **and** its pin is in the roster now:
    /// the current paired route joined to its pin, which is what a transport may be
    /// composed for.
    #[must_use]
    pub fn paired_route_ready(&self, alias: &str) -> bool {
        self.is_paired(alias)
            && matches!(
                peer_revoke_verdict(alias, &load_workspace_p2p_config(&self.config_path)),
                PeerRevokeVerdict::Remove { .. }
            )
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
    /// every covered grant, **before** the pin is removed and whether or not one
    /// exists. Recovery does **not** run first: it would stage the very pin this
    /// fence exists to refuse. `Ok(None)` and no file touched when this workspace
    /// never paired.
    pub fn fence_revoke(
        &self,
        alias: Option<&str>,
        peer: Option<&str>,
    ) -> Result<Option<u64>, JournalError> {
        if !self.exists() {
            return Ok(None);
        }
        self.transact(false, |ledger| Ok(Some(ledger.revoke(alias, peer))))
    }

    /// A manual pin, under the roster lock, **after** every owed revoke is settled.
    /// An owed revoke removes by alias and key: one that is still owed when an
    /// operator re-admits the same peer would otherwise erase that later decision at
    /// its next recovery.
    pub fn pin_after_owed_revokes(&self, alias: &str, key: &PinnedKey) -> Result<(), JournalError> {
        let lock = P2pConfigWriteLock::acquire(&self.config_path).map_err(JournalError::Write)?;
        let mut ledger = self.load()?;
        self.settle_revokes(&mut ledger, &lock)?;
        pin_peer_locked(&self.config_path, alias, key, &lock).map_err(JournalError::Write)
    }

    /// The whole revoke of `target` (an alias or a peer identity) under one roster
    /// lock: resolve what is pinned **now**, record the fence durably before
    /// anything is removed (so no recorded grant can pin it afterwards), then
    /// remove the pin and the pairing's persisted route and mark the removal done.
    /// A crash anywhere leaves the removal owed and the fence in place; the next
    /// transition completes it before any finalizer.
    pub fn revoke(&self, target: &str) -> Result<RevokeOutcome, JournalError> {
        let lock = P2pConfigWriteLock::acquire(&self.config_path).map_err(JournalError::Write)?;
        let mut ledger = self.load()?;
        let (outcome, alias, peer) =
            match peer_revoke_verdict(target, &load_workspace_p2p_config(&self.config_path)) {
                PeerRevokeVerdict::Remove { alias, peer_id } => (
                    RevokeOutcome::Removed {
                        alias: alias.clone(),
                        peer: peer_id.clone(),
                    },
                    alias,
                    peer_id,
                ),
                PeerRevokeVerdict::NothingRecorded => (
                    RevokeOutcome::NothingRecorded,
                    target.to_owned(),
                    PeerId::parse(target).ok(),
                ),
                PeerRevokeVerdict::RefuseUnreadable { reason } => {
                    return Ok(RevokeOutcome::RosterUnreadable(reason));
                }
            };
        ledger.revoke(Some(&alias), peer.as_ref().map(PeerId::as_str));
        self.save(&ledger)?;
        self.settle_revokes(&mut ledger, &lock)?;
        Ok(outcome)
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

    /// CE-02 round 2: a revoke removed the pin and died before its bookkeeping; the
    /// operator then re-admits the same peer. The manual pin settles the owed revoke
    /// first, so the later decision is not erased by the older fence.
    #[test]
    fn a_manual_pin_after_an_interrupted_revoke_is_not_erased_by_its_recovery() {
        let ws = Workspace::new();
        pin_peer_in_workspace_config(&ws.config(), "srv", &pinned(3)).unwrap();
        ws.journal
            .begin_pending(id(1), "srv", key_bytes(3))
            .unwrap();
        ws.journal.fence_revoke(Some("srv"), None).unwrap().unwrap();
        crate::adapters::p2p_config::remove_peer_from_workspace_config(&ws.config(), "srv")
            .unwrap();
        // Crash here: the pin is gone, the revoke is still owed.
        ws.restarted()
            .pin_after_owed_revokes("srv", &pinned(3))
            .unwrap();
        ws.restarted().recover().unwrap();
        assert_eq!(
            ws.pinned_aliases(),
            ["srv"],
            "the older revoke erased the operator's later pin"
        );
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

    /// S5-B05: only a committed pairing whose pin is in the roster may bring a
    /// transport up; a pending or withdrawn journal never does.
    #[test]
    fn only_a_committed_pairing_joined_to_its_pin_is_a_route_to_compose() {
        let ws = Workspace::new();
        assert!(!ws.journal.any_paired() && !ws.journal.paired_route_ready("srv"));
        ws.journal
            .begin_pending_routed(
                id(1),
                "srv",
                key_bytes(7),
                Some("https://relay.example".into()),
            )
            .unwrap();
        assert!(
            !ws.journal.any_paired() && !ws.journal.paired_route_ready("srv"),
            "pending is not a pairing"
        );
        assert_eq!(ws.journal.commit(&id(1)).unwrap(), GrantState::Committed);
        assert!(ws.journal.any_paired() && ws.journal.paired_route_ready("srv"));
        assert!(
            !ws.journal.paired_route_ready("somebody-else"),
            "an unknown alias binds nothing"
        );
        ws.journal.revoke("srv").unwrap();
        assert!(!ws.journal.any_paired() && !ws.journal.paired_route_ready("srv"));
    }
}

/// Story 26.2 slice 4: a confirmed pairing stages its peer-scoped route **with** its
/// pin, and the two are the only thing "paired" means.
#[cfg(all(test, feature = "p2p"))]
mod route_tests {
    use ed25519_dalek::SigningKey;

    use super::*;
    use crate::adapters::p2p_config::remove_peer_from_workspace_config;
    use crate::adapters::p2p_reach::{
        load_workspace_p2p_reach, peer_dial_map_from_workspace, record_peer_reach,
    };
    use crate::domain::models::{PeerId, PeerReachState, RelaySet};
    use crate::domain::ports::PeerAddress;
    use crate::domain::services::pairing::Hex;

    const RELAY: &str = "https://relay.example/";

    fn key_bytes(seed: u8) -> PublicKey {
        Hex(SigningKey::from_bytes(&[seed; 32])
            .verifying_key()
            .to_bytes())
    }

    fn peer(seed: u8) -> PeerId {
        PeerId::from_public_key(&key_bytes(seed).0).unwrap()
    }

    fn id(byte: u8) -> CeremonyId {
        Hex([byte; 16])
    }

    struct Fixture {
        dir: tempfile::TempDir,
        journal: PairJournal,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let journal = PairJournal::for_workspace(dir.path());
            Self { dir, journal }
        }

        fn reach_path(&self) -> PathBuf {
            crate::infrastructure::paths::workspace_p2p_reach_path(self.dir.path())
        }

        fn config_path(&self) -> PathBuf {
            crate::infrastructure::paths::workspace_p2p_config_path(self.dir.path())
        }

        fn dialable(&self, seed: u8, relays: &RelaySet) -> bool {
            peer_dial_map_from_workspace(self.dir.path(), relays)
                .get(&peer(seed))
                .is_some()
        }
    }

    #[test]
    fn a_confirmed_pairing_persists_the_pin_and_a_relay_only_route_together() {
        let f = Fixture::new();
        f.journal
            .begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()))
            .unwrap();
        assert!(!f.journal.is_paired("srv"), "pending is not paired");
        assert_eq!(f.journal.commit(&id(1)).unwrap(), GrantState::Committed);
        assert!(f.journal.is_paired("srv"));
        let PeerReachState::Present(store) = load_workspace_p2p_reach(&f.reach_path()) else {
            panic!("the route was not persisted");
        };
        let reach = store.peer("srv").expect("route for srv");
        assert!(reach.paired);
        let text = String::from_utf8(reach.address.as_bytes().to_vec()).unwrap();
        assert!(
            text.contains(RELAY) && !text.contains("\"Ip\""),
            "relay only: {text}"
        );
        // Reachable through the relay the operator never configured, for this peer.
        assert!(f.dialable(3, &RelaySet::empty()));
    }

    #[test]
    fn a_pairing_that_names_no_relay_stages_no_route_and_is_still_a_pin() {
        let f = Fixture::new();
        f.journal.begin_pending(id(1), "srv", key_bytes(3)).unwrap();
        assert_eq!(f.journal.commit(&id(1)).unwrap(), GrantState::Committed);
        assert!(!f.reach_path().exists(), "no route, no reach file");
        assert!(!f.dialable(3, &RelaySet::empty()));
    }

    /// RR-262-7: the pin lands before the route can, so a route that cannot be
    /// written must leave the grant short of `Committed` rather than claim a pairing
    /// that is admitted but unreachable.
    #[test]
    fn a_route_that_cannot_be_staged_keeps_the_grant_uncommitted_until_repaired() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.reach_path().parent().unwrap()).unwrap();
        std::fs::write(f.reach_path(), "not json").unwrap();
        f.journal
            .begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()))
            .unwrap();
        assert!(f.journal.commit(&id(1)).is_err());
        assert_eq!(
            f.journal.grant(&id(1)).unwrap().unwrap().state,
            GrantState::Committing
        );
        assert!(
            !f.journal.is_paired("srv"),
            "not paired until both are persisted"
        );
        std::fs::remove_file(f.reach_path()).unwrap();
        f.journal.recover().unwrap();
        assert!(f.journal.is_paired("srv"));
        assert!(f.dialable(3, &RelaySet::empty()));
    }

    /// SEC-B-02: the route is staged before the pin can be visible. A route that
    /// cannot be written leaves nobody admitted (the roster has no pin), not an
    /// admitted peer with an unfinished pairing.
    #[test]
    fn a_route_that_cannot_be_staged_leaves_nobody_admitted() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.reach_path().parent().unwrap()).unwrap();
        std::fs::write(f.reach_path(), "not json").unwrap();
        f.journal
            .begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()))
            .unwrap();
        assert!(f.journal.commit(&id(1)).is_err());
        let admitted = match load_workspace_p2p_config(&f.config_path()) {
            P2pConfigState::Present(peers) => {
                peers.iter().any(|peer| peer.pinned_identity().is_some())
            }
            _ => false,
        };
        assert!(
            !admitted,
            "a peer was admitted while its pairing was unresolved"
        );
    }

    /// A route agreed for one key is not dialable for another key pinned later
    /// under the same alias (SEC-B-03 / CE-05).
    #[test]
    fn a_paired_route_is_not_dialable_for_another_key_under_the_same_alias() {
        let f = Fixture::new();
        f.journal
            .begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()))
            .unwrap();
        f.journal.commit(&id(1)).unwrap();
        remove_peer_from_workspace_config(&f.config_path(), "srv").unwrap();
        crate::adapters::p2p_config::pin_peer_in_workspace_config(
            &f.config_path(),
            "srv",
            &PinnedKey::parse(
                "EdDSA",
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key_bytes(5).0),
                None,
            )
            .unwrap(),
        )
        .unwrap();
        assert!(
            !f.dialable(5, &RelaySet::empty()),
            "another key inherited the route"
        );
        assert!(
            !f.dialable(3, &RelaySet::empty()),
            "no pin for the routed key"
        );
    }

    #[test]
    fn a_ticket_import_naming_the_same_relay_stays_outside_the_operators_set() {
        let f = Fixture::new();
        f.journal
            .begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()))
            .unwrap();
        f.journal.commit(&id(1)).unwrap();
        // Another peer, pinned and reached through the same relay, but by ticket.
        f.journal
            .begin_pending(id(2), "other", key_bytes(5))
            .unwrap();
        f.journal.commit(&id(2)).unwrap();
        let address = crate::adapters::iroh::relay_only_address(&key_bytes(5).0, RELAY).unwrap();
        record_peer_reach(
            &f.reach_path(),
            &f.config_path(),
            "other",
            &peer(5),
            &address,
            1,
        )
        .unwrap();
        assert!(
            f.dialable(3, &RelaySet::empty()),
            "the paired route is peer-scoped"
        );
        assert!(
            !f.dialable(5, &RelaySet::empty()),
            "an imported address is judged against the operator's relays, as before"
        );
        let configured: RelaySet = [RELAY.to_owned()].into_iter().collect();
        assert!(f.dialable(5, &configured));
        let _: &PeerAddress = &address;
    }

    #[test]
    fn revoking_a_paired_peer_ends_its_route_with_its_pin() {
        let f = Fixture::new();
        f.journal
            .begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()))
            .unwrap();
        f.journal.commit(&id(1)).unwrap();
        assert!(f.dialable(3, &RelaySet::empty()));
        remove_peer_from_workspace_config(&f.config_path(), "srv").unwrap();
        assert!(!f.dialable(3, &RelaySet::empty()), "no pin, no route");
    }

    #[test]
    fn a_workspace_that_never_paired_is_asked_nothing_and_creates_nothing() {
        let f = Fixture::new();
        assert!(!f.journal.is_paired("srv"));
        assert!(!f.journal.exists());
        assert!(!f.dir.path().join(".rustain").exists());
    }
}
