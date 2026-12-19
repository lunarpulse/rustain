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
//! # The probe-only pending state (RR-262-32)
//!
//! A grant moves `Pending` (before the local *yes*) → `Proving` (both signed votes
//! verified; a durable **probe-only** state with an expiry) → `Committing` →
//! `Committed`. Only the last two touch the roster, and `Committing` is reached
//! only by [`PairJournal::promote`] on evidence bound to the exact ceremony, peer,
//! relay and generation. While a grant is `Proving` the peer's key is in no pin
//! set: message admission, the saved paired route, conversation eligibility and
//! the relay reader's roster see nothing of it. The one reader of `Proving` is the
//! probe path ([`PairJournal::proving_peer`], [`PairJournal::proving_grant`]).
//! Recovery ends an expired `Proving` grant and any `Committing` grant that no
//! evidence promoted, so a crash anywhere in the window leaves no ordinary trust.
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
    CeremonyId, ClockReading, EndpointLedger, Fence, Grant, GrantState, Hex, LedgerRefusal,
    PreviousState, Proof, PublicKey, RegistrarClock as _, Registry,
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
    /// Seconds added to the monotonic clock, so a test can pass the expiry without
    /// sleeping.
    #[cfg(test)]
    skew: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// A boot id to read the clock under, so a test can be "after a reboot".
    #[cfg(test)]
    boot_override: std::sync::Arc<parking_lot::Mutex<Option<Hex<16>>>>,
}

impl PairJournal {
    /// The journal of `workspace`, beside its `p2p.json`.
    #[must_use]
    pub fn for_workspace(workspace: &Path) -> Self {
        Self {
            path: workspace_p2p_pairing_path(workspace),
            config_path: crate::infrastructure::paths::workspace_p2p_config_path(workspace),
            reach_path: crate::infrastructure::paths::workspace_p2p_reach_path(workspace),
            #[cfg(test)]
            skew: std::sync::Arc::default(),
            #[cfg(test)]
            boot_override: std::sync::Arc::default(),
        }
    }

    /// Now, on this host's suspend-inclusive monotonic clock with its boot: the clock
    /// grants expire on. A wall-clock step cannot move it, another boot cannot compare
    /// with it, and where it does not exist the reading carries no boot (nothing is
    /// ever answerable and no grant can start).
    fn now(&self) -> ClockReading {
        #[allow(unused_mut)]
        let mut reading = monotonic_reading();
        #[cfg(test)]
        {
            let skew = self.skew.load(std::sync::atomic::Ordering::SeqCst);
            reading.nanos = reading
                .nanos
                .saturating_add(skew.saturating_mul(1_000_000_000));
            if let Some(boot) = *self.boot_override.lock() {
                reading.boot = boot;
            }
        }
        reading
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
        // What ran out of time or was never proven ends here, before anything is
        // staged: recovery completes only a promotion that evidence started.
        ledger.expire(&self.now());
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
            PeerImportVerdict::Pin | PeerImportVerdict::AlreadyPinned
                if !self.route_fence_ok(grant) =>
            {
                // The saved route for this alias changed after proving began (a newer
                // independent route, e.g. an address refresh): this ceremony does not
                // overwrite it. The grant ends; nothing was written.
                ledger.cancel(&grant.ceremony);
            }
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

    /// A digest of the saved route entry for `alias` (what an address refresh or a
    /// ticket import would change). Absent and unreadable stores read the same:
    /// promotion cannot write through an unreadable store anyway.
    fn route_rev(&self, alias: &str) -> String {
        use sha2::{Digest as _, Sha256};
        match crate::adapters::p2p_reach::load_workspace_p2p_reach(&self.reach_path) {
            crate::domain::models::PeerReachState::Present(store) => store.peer(alias).map_or_else(
                || "none".to_owned(),
                |reach| {
                    let mut hash = Sha256::new();
                    hash.update(reach.address.as_bytes());
                    hash.update(reach.captured_at.to_le_bytes());
                    hash.update([u8::from(reach.paired)]);
                    hex::encode(hash.finalize())
                },
            ),
            _ => "none".to_owned(),
        }
    }

    /// Whether the saved route for the grant's alias is already **this grant's own**
    /// paired route (a promotion interrupted after it wrote the route).
    fn route_is_ours(&self, grant: &Grant) -> bool {
        let (Some(relay), Ok(remote)) = (grant.relay.as_deref(), PeerId::parse(&grant.remote))
        else {
            return false;
        };
        let Some(relay) = crate::domain::services::peer_reach_filter::canonical_relay_url(relay)
        else {
            return false;
        };
        match crate::adapters::p2p_reach::load_workspace_p2p_reach(&self.reach_path) {
            crate::domain::models::PeerReachState::Present(store) => {
                store.peer(&grant.alias).is_some_and(|reach| {
                    reach.paired
                        && crate::domain::services::peer_reach_filter::names_peer(
                            &reach.address,
                            &remote,
                        )
                        && crate::domain::services::peer_reach_filter::relay_urls_of(&reach.address)
                            == [relay]
                })
            }
            _ => false,
        }
    }

    /// Promotion may write this alias's route only if it is as it was when proving
    /// began, or is already this grant's own. A newer independent route wins.
    fn route_fence_ok(&self, grant: &Grant) -> bool {
        self.route_rev(&grant.alias) == grant.route_rev || self.route_is_ours(grant)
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

    /// Whether `grant`, a promoted one, still stands in the ordinary trust files: its
    /// pin is in the roster **now** under its alias and names the grant's key, and
    /// (when the pairing agreed a relay) the saved paired route for that alias names
    /// that same key. A grant whose pin was removed or replaced, or whose route is
    /// gone or belongs to another key, is no pairing.
    fn joined(&self, grant: &Grant) -> bool {
        let pinned = match load_workspace_p2p_config(&self.config_path) {
            P2pConfigState::Present(peers) => peers.iter().any(|peer| {
                peer.id == grant.alias
                    && peer
                        .pinned_identity()
                        .is_some_and(|id| id.as_str() == grant.remote)
            }),
            _ => false,
        };
        if !pinned {
            return false;
        }
        if !cfg!(feature = "p2p") || grant.relay.is_none() {
            return true;
        }
        let Ok(remote) = PeerId::parse(&grant.remote) else {
            return false;
        };
        match crate::adapters::p2p_reach::load_workspace_p2p_reach(&self.reach_path) {
            crate::domain::models::PeerReachState::Present(store) => {
                store.peer(&grant.alias).is_some_and(|reach| {
                    reach.paired
                        && crate::domain::services::peer_reach_filter::names_peer(
                            &reach.address,
                            &remote,
                        )
                })
            }
            _ => false,
        }
    }

    /// Whether `alias` is a **promoted** pairing: a committed grant (evidence-gated,
    /// pin and route both persisted) joined to the pin and the saved paired route as
    /// they are now. Never true for a pending or probe-only grant. A workspace that
    /// never paired is not asked anything and creates nothing.
    #[must_use]
    pub fn is_paired(&self, alias: &str) -> bool {
        self.exists()
            && self.load().is_ok_and(|ledger| {
                ledger
                    .committed()
                    .any(|grant| grant.alias == alias && self.joined(grant))
            })
    }

    /// The promoted pairing with `peer`, as `(alias, generation)`: the alias the
    /// local roster gives it and the generation this endpoint recorded it under.
    /// `None` for a peer that was only ever pinned by hand, one that is pending,
    /// probe-only, revoked or no longer joined to its pin and route, and in a
    /// workspace that never paired.
    #[must_use]
    pub fn paired_with(&self, peer: &PeerId) -> Option<(String, u64)> {
        if !self.exists() {
            return None;
        }
        let ledger = self.load().ok()?;
        ledger
            .committed()
            .filter(|grant| grant.remote == peer.as_str() && self.joined(grant))
            .max_by_key(|grant| grant.generation)
            .map(|grant| (grant.alias.clone(), grant.generation))
    }

    /// Whether any promoted pairing stands here (see [`Self::is_paired`]). A pending,
    /// probe-only, cancelled or fenced journal is not one: it must not bring a
    /// transport up at start.
    #[must_use]
    pub fn any_paired(&self) -> bool {
        self.exists()
            && self
                .load()
                .is_ok_and(|ledger| ledger.committed().any(|grant| self.joined(grant)))
    }

    /// Both operators decided and this side verified both signed votes: make the
    /// grant **probe-only** (durable, expiring, outside ordinary admission). `None`
    /// when the roster refuses this peer (the grant is ended: a conflict never
    /// heals); nothing is pinned or staged in either case.
    pub fn begin_proving(&self, ceremony: &CeremonyId) -> Result<Option<Grant>, JournalError> {
        let now = self.now();
        if now.boot == UNAVAILABLE.boot {
            return Err(JournalError::Write(
                "this platform has no suspend-inclusive monotonic clock, so no pending pairing \
                 can be timed"
                    .to_owned(),
            ));
        }
        self.transact(true, |ledger| {
            let alias = ledger
                .grant(ceremony)
                .map(|grant| grant.alias.clone())
                .ok_or(JournalError::Ledger(LedgerRefusal::Unknown))?;
            let grant = ledger
                .begin_proving(ceremony, &now, self.route_rev(&alias))
                .map_err(JournalError::Ledger)?;
            let x = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(grant.key.0);
            let key = PinnedKey::parse("EdDSA", x, None)
                .map_err(|error| JournalError::Unreadable(error.to_string()))?;
            match peer_import_verdict(
                &grant.alias,
                &key,
                &load_workspace_p2p_config(&self.config_path),
            ) {
                PeerImportVerdict::Pin | PeerImportVerdict::AlreadyPinned => Ok(Some(grant)),
                PeerImportVerdict::RefuseUnreadable { reason } => {
                    Err(JournalError::Unreadable(reason))
                }
                _ => {
                    ledger.cancel(ceremony);
                    Ok(None)
                }
            }
        })
    }

    /// The live probe-only grant of `ceremony`, if it is still answerable now. What
    /// the transport owner reads to know what it may probe, never the roster.
    pub fn proving_grant(&self, ceremony: &CeremonyId) -> Result<Option<Grant>, JournalError> {
        let now = self.now();
        Ok(self.load()?.proving_grant(ceremony, &now).cloned())
    }

    /// Whether a probe from `peer` may be answered because a live probe-only grant
    /// names it. The one question the pending state answers; it admits no frame.
    #[must_use]
    pub fn proving_peer(&self, peer: &PeerId) -> bool {
        let now = self.now();
        self.exists()
            && self
                .load()
                .is_ok_and(|ledger| ledger.proving_peer(peer.as_str(), &now))
    }

    /// Promote a probe-only grant to ordinary trust on `proof`, under the roster
    /// lock: the proof must match the stored grant exactly (ceremony, peer, relay,
    /// generation), inside its window and unfenced; then the paired route and the
    /// pin are written (recoverable: a crash after the evidence is recorded is
    /// finished by the next recovery, and one before it leaves nothing). Returns
    /// where the grant ended up: `Committed`, or `Cancelled` when the roster
    /// refused the pin or a revoke fenced the grant meanwhile.
    pub fn promote(&self, proof: &Proof) -> Result<GrantState, JournalError> {
        let now = self.now();
        self.transact(true, |ledger| {
            // A newer independent route for this alias is never overwritten: if the
            // saved route changed since proving began, the grant ends here.
            if let Some(grant) = ledger
                .grant(&proof.ceremony)
                .filter(|grant| grant.state == GrantState::Proving)
                && !self.route_fence_ok(grant)
            {
                ledger.cancel(&proof.ceremony);
                return Err(JournalError::Ledger(LedgerRefusal::RouteChanged));
            }
            ledger
                .begin_promote(proof, &now)
                .map(drop)
                .map_err(JournalError::Ledger)
        })?;
        self.recover()?;
        self.grant(&proof.ceremony)?
            .map(|grant| grant.state)
            .ok_or(JournalError::Ledger(LedgerRefusal::Unknown))
    }

    /// Complete interrupted revokes, end what expired or was never proven, and finish
    /// proven promotions. Runs at startup and before any other transition.
    pub fn recover(&self) -> Result<(), JournalError> {
        self.transact(true, |_| Ok(()))
    }

    /// Aliases whose committed record has no evidence behind it (a predecessor's
    /// pin-on-votes commit that survived a crash before its probe). They are not
    /// pairings: nothing here deletes their pin or route (those may be the operator's
    /// own); the operator is told to pair again.
    #[must_use]
    pub fn legacy_unproven_aliases(&self) -> Vec<String> {
        if !self.exists() {
            return Vec::new();
        }
        self.load().map_or_else(
            |_| Vec::new(),
            |ledger| {
                ledger
                    .legacy_unproven()
                    .map(|grant| grant.alias.clone())
                    .collect()
            },
        )
    }

    /// The one-line operator notice for [`Self::legacy_unproven_aliases`], if any.
    #[must_use]
    pub fn legacy_notice(&self) -> Option<String> {
        let aliases = self.legacy_unproven_aliases();
        (!aliases.is_empty()).then(|| {
            format!(
                "{} was paired by an earlier build without proof that the peer answered; it is \
                 not treated as paired. Pair again (`rustain pair`), or revoke it with `rustain \
                 peer revoke`.",
                aliases.join(", ")
            )
        })
    }

    /// Start-up: finish what is owed **first** (revokes, expiry, proven promotions),
    /// then say whether a promoted pairing stands. Asking in the other order leaves a
    /// proven promotion unfinished across a restart when `listen` is off.
    pub fn recover_at_start(&self) -> bool {
        if !self.exists() {
            return false;
        }
        if let Err(error) = self.recover() {
            tracing::warn!(
                %error,
                "pairing state could not be recovered; pairings still waiting stay refused \
                 until it is repaired"
            );
        }
        if let Some(notice) = self.legacy_notice() {
            tracing::warn!("{notice}");
        }
        self.any_paired()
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

/// The reading of a platform with no suspend-inclusive monotonic clock: no boot, so
/// nothing is ever answerable against it.
const UNAVAILABLE: ClockReading = ClockReading {
    boot: Hex([0; 16]),
    nanos: 0,
};

fn monotonic_reading() -> ClockReading {
    #[cfg(target_os = "linux")]
    {
        BoottimeClock::new().map_or(UNAVAILABLE, |clock| clock.now())
    }
    #[cfg(not(target_os = "linux"))]
    {
        UNAVAILABLE
    }
}

/// What the production finalizer does in two steps, as one call for the tests of the
/// journal's own rules: the evidence is exactly the grant's own.
#[cfg(test)]
impl PairJournal {
    /// The evidence a probe through the grant's agreed relay would produce.
    pub(crate) fn proof_for(grant: &Grant) -> Proof {
        Proof {
            ceremony: grant.ceremony,
            peer: grant.remote.clone(),
            relay: grant
                .relay
                .as_deref()
                .and_then(crate::domain::services::peer_reach_filter::canonical_relay_url)
                .unwrap_or_default(),
            generation: grant.generation,
        }
    }

    /// Probe-only, then promote on matching evidence. `Cancelled` when the roster
    /// refuses the peer.
    pub(crate) fn commit(&self, ceremony: &CeremonyId) -> Result<GrantState, JournalError> {
        match self.begin_proving(ceremony)? {
            Some(grant) => self.promote(&Self::proof_for(&grant)),
            None => Ok(GrantState::Cancelled),
        }
    }

    /// Probe-only, then record the evidence-backed intent to promote **without** the
    /// pin (the state a crash between the two leaves).
    pub(crate) fn stage_commit(&self, ceremony: &CeremonyId) -> Result<Grant, JournalError> {
        let grant = self
            .begin_proving(ceremony)?
            .ok_or(JournalError::Ledger(LedgerRefusal::Terminal))?;
        let proof = Self::proof_for(&grant);
        let now = self.now();
        self.transact(true, |ledger| {
            ledger
                .begin_promote(&proof, &now)
                .map_err(JournalError::Ledger)
        })
    }

    /// Read this journal's clock as if the host had rebooted since.
    pub(crate) fn simulate_reboot(&self) {
        *self.boot_override.lock() = Some(Hex([0xEE; 16]));
    }

    /// Move this journal's clock forward.
    pub(crate) fn advance_clock(&self, seconds: u64) {
        self.skew
            .fetch_add(seconds, std::sync::atomic::Ordering::SeqCst);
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
        assert!(!ws.journal.any_paired() && !ws.journal.is_paired("srv"));
        ws.journal
            .begin_pending_routed(
                id(1),
                "srv",
                key_bytes(7),
                Some("https://relay.example".into()),
            )
            .unwrap();
        assert!(
            !ws.journal.any_paired() && !ws.journal.is_paired("srv"),
            "pending is not a pairing"
        );
        ws.journal.begin_proving(&id(1)).unwrap().unwrap();
        assert!(
            !ws.journal.any_paired() && !ws.journal.is_paired("srv"),
            "a probe-only grant must not bring a transport up either"
        );
        assert_eq!(ws.journal.commit(&id(1)).unwrap(), GrantState::Committed);
        assert!(ws.journal.any_paired() && ws.journal.is_paired("srv"));
        assert!(
            !ws.journal.is_paired("somebody-else"),
            "an unknown alias binds nothing"
        );
        ws.journal.revoke("srv").unwrap();
        assert!(!ws.journal.any_paired() && !ws.journal.is_paired("srv"));
    }

    // ── RR-262-32..33, 37: the probe-only pending state ─────────────────────

    const RELAY_URL: &str = "https://relay.example/";

    fn routed(ws: &Workspace, ceremony: u8, alias: &str, seed: u8) {
        ws.journal
            .begin_pending_routed(id(ceremony), alias, key_bytes(seed), Some(RELAY_URL.into()))
            .unwrap();
    }

    fn peer_of(seed: u8) -> PeerId {
        PeerId::from_public_key(&key_bytes(seed).0).unwrap()
    }

    fn ordinarily_admitted(ws: &Workspace, seed: u8) -> bool {
        crate::adapters::p2p_config::peer_dial_verdict_from_workspace(ws.dir.path(), &peer_of(seed))
            == crate::domain::services::peer_dial::PeerDialVerdict::Admit
    }

    /// RR-262-32: after both votes the peer's key is in no ordinary trust file. Only
    /// the probe path reads the pending grant. (The old finalizer pinned here.)
    #[test]
    fn a_probe_only_grant_is_outside_ordinary_admission() {
        let ws = Workspace::new();
        routed(&ws, 1, "srv", 3);
        let grant = ws
            .journal
            .begin_proving(&id(1))
            .unwrap()
            .expect("probe-only");
        assert_eq!(grant.state, GrantState::Proving);
        assert!(ws.pinned_aliases().is_empty(), "no pin");
        assert!(
            !ordinarily_admitted(&ws, 3),
            "ordinary admission refuses it"
        );
        assert!(
            !crate::infrastructure::paths::workspace_p2p_reach_path(ws.dir.path()).exists(),
            "no paired route either"
        );
        assert!(
            !ws.journal.is_paired("srv")
                && !ws.journal.any_paired()
                && ws.journal.paired_with(&peer_of(3)).is_none(),
            "neither a pairing nor conversation-eligible"
        );
        assert!(
            ws.journal.proving_peer(&peer_of(3)),
            "the probe path may answer it"
        );
        assert!(!ws.journal.proving_peer(&peer_of(4)), "and only it");
        assert!(ws.journal.proving_grant(&id(1)).unwrap().is_some());
    }

    /// RR-262-32: a finalizer that dies anywhere in the window leaves no ordinary
    /// trust, a restart does not turn the grant into any, and it expires by itself.
    #[test]
    fn a_crash_in_the_window_leaves_no_ordinary_trust_and_the_grant_expires() {
        let ws = Workspace::new();
        routed(&ws, 1, "srv", 3);
        ws.journal.begin_proving(&id(1)).unwrap().unwrap();
        // The finalizer is gone. A restarted process recovers.
        let restarted = ws.restarted();
        restarted.recover().unwrap();
        assert!(ws.pinned_aliases().is_empty() && !ordinarily_admitted(&ws, 3));
        assert_eq!(
            restarted.grant(&id(1)).unwrap().unwrap().state,
            GrantState::Proving,
            "still inside its window: probe-only, nothing more"
        );
        assert!(restarted.proving_peer(&peer_of(3)));
        restarted.advance_clock(crate::domain::services::pairing::PROVING_WINDOW_SECS);
        assert!(
            !restarted.proving_peer(&peer_of(3)),
            "an expired grant answers nothing even before recovery runs"
        );
        restarted.recover().unwrap();
        assert_eq!(
            restarted.grant(&id(1)).unwrap().unwrap().state,
            GrantState::Cancelled,
            "recovery ends it; it never promotes it"
        );
        assert!(ws.pinned_aliases().is_empty() && !restarted.any_paired());
    }

    /// RR-262-32/34: only evidence for this very grant promotes it.
    #[test]
    fn promotion_requires_the_matching_evidence() {
        let ws = Workspace::new();
        routed(&ws, 1, "srv", 3);
        let grant = ws.journal.begin_proving(&id(1)).unwrap().unwrap();
        let right = PairJournal::proof_for(&grant);
        for wrong in [
            Proof {
                peer: peer_of(4).as_str().to_owned(),
                ..right.clone()
            },
            Proof {
                relay: "https://elsewhere.example/".into(),
                ..right.clone()
            },
            Proof {
                generation: right.generation + 1,
                ..right.clone()
            },
        ] {
            assert_eq!(
                ws.journal.promote(&wrong),
                Err(JournalError::Ledger(LedgerRefusal::ProofMismatch)),
                "{wrong:?}"
            );
            assert!(ws.pinned_aliases().is_empty(), "{wrong:?} pinned something");
        }
        assert!(
            ws.journal.proving_peer(&peer_of(3)),
            "a wrong proof ends nothing"
        );
        assert_eq!(ws.journal.promote(&right).unwrap(), GrantState::Committed);
        assert_eq!(
            ws.pinned_aliases(),
            ["srv"],
            "control: the exact evidence promotes"
        );
        assert!(ws.journal.is_paired("srv"));
        // Evidence that arrives after the window promotes nothing.
        let late = Workspace::new();
        routed(&late, 2, "srv", 3);
        let grant = late.journal.begin_proving(&id(2)).unwrap().unwrap();
        late.journal
            .advance_clock(crate::domain::services::pairing::PROVING_WINDOW_SECS);
        assert!(
            late.journal
                .promote(&PairJournal::proof_for(&grant))
                .is_err()
        );
        assert!(late.pinned_aliases().is_empty());
    }

    /// RR-262-33: ending a probe-only grant never removes trust it did not write: an
    /// independent pin of the same key, and a pin that replaced it meanwhile.
    #[test]
    fn rollback_never_removes_independent_trust() {
        // A key the operator already pinned by hand (AlreadyPinned), then a failed proof.
        let ws = Workspace::new();
        pin_peer_in_workspace_config(&ws.config(), "srv", &pinned(3)).unwrap();
        routed(&ws, 1, "srv", 3);
        ws.journal.begin_proving(&id(1)).unwrap().unwrap();
        ws.journal.cancel(&id(1)).unwrap();
        assert_eq!(ws.pinned_aliases(), ["srv"], "the operator's own pin stays");
        assert!(ordinarily_admitted(&ws, 3));
        assert_eq!(
            ws.journal.grant(&id(1)).unwrap().unwrap().state,
            GrantState::Cancelled
        );
        // The operator replaces the pin while a grant is probe-only: the promotion is
        // refused and the replacement is not touched.
        let ws = Workspace::new();
        routed(&ws, 2, "srv", 3);
        let grant = ws.journal.begin_proving(&id(2)).unwrap().unwrap();
        pin_peer_in_workspace_config(&ws.config(), "srv", &pinned(9)).unwrap();
        assert_eq!(
            ws.journal.promote(&PairJournal::proof_for(&grant)).unwrap(),
            GrantState::Cancelled
        );
        assert_eq!(ws.pinned_aliases(), ["srv"]);
        assert!(ordinarily_admitted(&ws, 9), "the replacement stays");
        assert!(!ordinarily_admitted(&ws, 3));
    }

    /// RR-262-37: "paired" is the promoted grant **joined** to a matching pin (and, when
    /// a relay was agreed, the saved paired route). A pin replaced under the alias, or
    /// removed, is not a pairing.
    #[test]
    fn a_promoted_grant_is_paired_only_while_joined_to_its_pin() {
        let ws = Workspace::new();
        routed(&ws, 1, "srv", 3);
        ws.journal.commit(&id(1)).unwrap();
        assert!(ws.journal.is_paired("srv") && ws.journal.any_paired());
        let (alias, _generation) = ws.journal.paired_with(&peer_of(3)).expect("paired");
        assert_eq!(alias, "srv");
        // Replaced under the same alias by another key.
        crate::adapters::p2p_config::remove_peer_from_workspace_config(&ws.config(), "srv")
            .unwrap();
        pin_peer_in_workspace_config(&ws.config(), "srv", &pinned(9)).unwrap();
        assert!(
            !ws.journal.is_paired("srv")
                && !ws.journal.any_paired()
                && ws.journal.paired_with(&peer_of(3)).is_none()
                && ws.journal.paired_with(&peer_of(9)).is_none(),
            "a different key under the alias inherits nothing"
        );
    }

    /// RR-262-32: a ledger an earlier build left in `Committing` (its pin staged on the
    /// votes alone) is ended by recovery, not finished.
    #[test]
    fn a_committing_grant_with_no_evidence_behind_it_is_ended_not_finished() {
        let ws = Workspace::new();
        routed(&ws, 1, "srv", 3);
        let text = std::fs::read_to_string(&ws.journal.path).unwrap();
        assert!(text.contains("\"Pending\""));
        std::fs::write(
            &ws.journal.path,
            text.replace("\"Pending\"", "\"Committing\""),
        )
        .unwrap();
        ws.restarted().recover().unwrap();
        assert!(ws.pinned_aliases().is_empty(), "no pin without evidence");
        assert_eq!(
            ws.restarted().grant(&id(1)).unwrap().unwrap().state,
            GrantState::Cancelled
        );
    }

    // ── monotonic expiry, legacy grants, start-up recovery ──────────────────

    /// RR-262-32 (monotonic): the window is a boot-bound deadline on the monotonic
    /// clock. It ends exactly at its length, and after another boot the grant is dead
    /// and recovery ends it. No wall-clock value is stored or compared, so a wall
    /// step in either direction cannot lengthen it (a UTC-seconds deadline has no
    /// boot to disagree with).
    #[test]
    fn the_window_follows_the_monotonic_clock_and_is_dead_after_a_reboot() {
        use crate::domain::services::pairing::PROVING_WINDOW_SECS;
        let ws = Workspace::new();
        routed(&ws, 1, "srv", 3);
        let grant = ws.journal.begin_proving(&id(1)).unwrap().unwrap();
        // The deadline is bound to this host's kernel boot (not to a wall clock).
        #[cfg(target_os = "linux")]
        {
            let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .unwrap()
                .trim()
                .replace('-', "");
            let stored = serde_json::to_value(grant.expires.expect("a deadline")).unwrap();
            assert_eq!(stored["boot"].as_str(), Some(boot.as_str()));
        }
        #[cfg(not(target_os = "linux"))]
        let _ = grant;
        ws.journal.advance_clock(PROVING_WINDOW_SECS - 2);
        assert!(ws.journal.proving_peer(&peer_of(3)), "inside the window");
        ws.journal.advance_clock(3);
        assert!(!ws.journal.proving_peer(&peer_of(3)), "past it");
        // Another boot, the clock reading "early" again: still dead, never extended.
        let ws = Workspace::new();
        routed(&ws, 2, "srv", 3);
        ws.journal.begin_proving(&id(2)).unwrap().unwrap();
        assert!(ws.journal.proving_peer(&peer_of(3)), "control: same boot");
        ws.journal.simulate_reboot();
        assert!(
            !ws.journal.proving_peer(&peer_of(3)),
            "a reading from another boot cannot keep a grant alive"
        );
        ws.journal.recover().unwrap();
        assert_eq!(
            ws.journal.grant(&id(2)).unwrap().unwrap().state,
            GrantState::Cancelled
        );
        assert!(ws.pinned_aliases().is_empty());
    }

    /// RR-262-37: a committed record with no evidence behind it (a predecessor's
    /// pin-on-votes commit that survived a crash) is not a pairing; its pin is the
    /// operator's and stays; the operator is told to pair again.
    #[test]
    fn a_legacy_committed_record_is_not_paired_and_its_pin_is_not_deleted() {
        let ws = Workspace::new();
        pin_peer_in_workspace_config(&ws.config(), "srv", &pinned(3)).unwrap();
        routed(&ws, 1, "srv", 3);
        let text = std::fs::read_to_string(&ws.journal.path).unwrap();
        std::fs::write(
            &ws.journal.path,
            text.replace("\"Pending\"", "\"Committed\""),
        )
        .unwrap();
        let j = ws.restarted();
        assert!(
            !j.is_paired("srv") && !j.any_paired() && j.paired_with(&peer_of(3)).is_none(),
            "an unproven commit is not grandfathered as paired"
        );
        assert_eq!(ws.pinned_aliases(), ["srv"], "nothing was deleted");
        assert!(j.legacy_notice().expect("notice").contains("srv"));
        assert!(
            !j.recover_at_start(),
            "and start-up does not treat it as paired"
        );
        assert_eq!(ws.pinned_aliases(), ["srv"], "recovery left the pin alone");
    }

    /// Start-up finishes a proven promotion **before** asking whether anything is
    /// paired (with `listen` off, asking first leaves it unfinished across a restart).
    #[test]
    fn start_up_finishes_a_proven_promotion_before_asking_if_anything_is_paired() {
        let ws = Workspace::new();
        routed(&ws, 1, "srv", 3);
        ws.journal.stage_commit(&id(1)).unwrap();
        assert!(ws.pinned_aliases().is_empty(), "crashed before the pin");
        assert!(
            !ws.restarted().any_paired(),
            "control: asked without recovering, nothing is paired yet"
        );
        assert!(
            ws.restarted().recover_at_start(),
            "recovery came first, so the promotion is finished"
        );
        assert_eq!(ws.pinned_aliases(), ["srv"]);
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

    /// RR-262-37: a promoted grant is paired only while the saved paired route for its
    /// alias is there and names its key; an ordinary imported route is not that route.
    #[test]
    fn a_promoted_grant_without_its_saved_paired_route_is_not_paired() {
        let f = Fixture::new();
        f.journal
            .begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()))
            .unwrap();
        f.journal.commit(&id(1)).unwrap();
        assert!(f.journal.is_paired("srv") && f.journal.paired_with(&peer(3)).is_some());
        crate::adapters::p2p_reach::clear_paired_reach(
            &f.reach_path(),
            &f.config_path(),
            &["srv".to_owned()],
            None,
        )
        .unwrap();
        assert!(
            !f.journal.is_paired("srv")
                && !f.journal.any_paired()
                && f.journal.paired_with(&peer(3)).is_none(),
            "no saved paired route, no pairing"
        );
        let address = crate::adapters::iroh::relay_only_address(&key_bytes(3).0, RELAY).unwrap();
        record_peer_reach(
            &f.reach_path(),
            &f.config_path(),
            "srv",
            &peer(3),
            &address,
            1,
        )
        .unwrap();
        assert!(
            !f.journal.is_paired("srv"),
            "an ordinary route for the same key is not the pairing's route"
        );
    }

    /// RR-262-34: promotion is fenced on the saved route as it was when proving began.
    /// A same-key address refresh in between ends the grant and is never overwritten.
    #[test]
    fn a_route_refresh_after_proving_began_is_never_overwritten() {
        let run = |refresh: bool| {
            let f = Fixture::new();
            crate::adapters::p2p_config::pin_peer_in_workspace_config(
                &f.config_path(),
                "srv",
                &PinnedKey::parse(
                    "EdDSA",
                    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key_bytes(3).0),
                    None,
                )
                .unwrap(),
            )
            .unwrap();
            let ordinary = crate::adapters::iroh::relay_only_address(
                &key_bytes(3).0,
                "https://ticket.example/",
            )
            .unwrap();
            record_peer_reach(
                &f.reach_path(),
                &f.config_path(),
                "srv",
                &peer(3),
                &ordinary,
                1,
            )
            .unwrap();
            f.journal
                .begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()))
                .unwrap();
            let grant = f.journal.begin_proving(&id(1)).unwrap().unwrap();
            if refresh {
                let newer = crate::adapters::iroh::relay_only_address(
                    &key_bytes(3).0,
                    "https://refreshed.example/",
                )
                .unwrap();
                record_peer_reach(
                    &f.reach_path(),
                    &f.config_path(),
                    "srv",
                    &peer(3),
                    &newer,
                    2,
                )
                .unwrap();
            }
            let outcome = f.journal.promote(&PairJournal::proof_for(&grant));
            (f, outcome)
        };
        let (f, outcome) = run(false);
        assert_eq!(
            outcome.unwrap(),
            GrantState::Committed,
            "control: no refresh"
        );
        assert!(f.journal.is_paired("srv"));
        let (f, outcome) = run(true);
        assert_eq!(
            outcome,
            Err(JournalError::Ledger(LedgerRefusal::RouteChanged))
        );
        let PeerReachState::Present(store) = load_workspace_p2p_reach(&f.reach_path()) else {
            panic!("reach store");
        };
        let kept = store.peer("srv").expect("route");
        assert!(
            !kept.paired && kept.captured_at == 2,
            "the newer independent route was overwritten"
        );
        assert_eq!(
            f.journal.grant(&id(1)).unwrap().unwrap().state,
            GrantState::Cancelled
        );
        assert!(!f.journal.is_paired("srv"));
    }

    #[test]
    fn a_workspace_that_never_paired_is_asked_nothing_and_creates_nothing() {
        let f = Fixture::new();
        assert!(!f.journal.is_paired("srv"));
        assert!(!f.journal.exists());
        assert!(!f.dir.path().join(".rustain").exists());
    }
}
