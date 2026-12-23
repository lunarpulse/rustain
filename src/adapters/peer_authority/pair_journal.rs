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
//! only by [`PairJournal::promote`] on evidence bound to the exact authority tuple
//! (ceremony, generation, alias, peer, relay, route revision). While a grant is
//! `Proving` the peer's key is in no pin set: message admission, the saved paired
//! route, conversation eligibility and the relay reader's roster see nothing of it.
//! The one reader of `Proving` is the probe path ([`PairJournal::proving_peer`],
//! [`PairJournal::proving_grant`]). Recovery ends an expired `Proving` grant and any
//! `Committing` grant that no evidence promoted, so a crash anywhere in the window
//! leaves no ordinary trust.
//!
//! # Route identity and the commit point (R1)
//!
//! A saved route is identified by an opaque revision allocated afresh for **every**
//! write (equal bytes included), and a clear leaves a revision-bearing tombstone. The
//! pairing allocates the revision `R` it proposes durably in its `Proving` record,
//! records `R` and the complete post-image as `Committing` **before** touching the
//! route, then writes route `R`, then the pin, then the `Committed` marker, each an
//! atomic replacement followed by a directory sync. The marker is the commit point of
//! ordinary authority, and it is usable only where marker, tuple, the entry carrying
//! exactly `R` and the pin join in one lock-held [`Snapshot`].
//!
//! # Durability is not visibility (R2)
//!
//! After any error at or after a rename the file is *durability-unknown*. Every
//! transition that consumes the state first reacquires the lock and takes a **barrier**
//! (a successful sync of the directory holding the ledger, the roster and the reach
//! store); if the barrier cannot be taken nothing is consumed, activated or reported
//! saved. Bytes that read back prove nothing about durability.
//!
//! An unreadable state file fails closed: nothing commits and nothing is
//! forgotten.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use base64::Engine as _;

use crate::adapters::peer_authority::p2p_config::{
    P2pConfigWriteLock, load_workspace_p2p_config, pin_peer_locked, pin_peer_operator_locked,
    remove_peer_locked, sync_directory_of, write_config_atomically,
};
use crate::adapters::peer_authority::p2p_reach::{
    fresh_revision, legacy_entry_digest, load_workspace_p2p_reach, route_base_of,
};
use crate::adapters::peer_authority::pin_provenance::{self, ProvenanceState};
use crate::domain::models::PeerId;
use crate::domain::models::{P2pConfigState, PeerReachState, PinnedKey};
use crate::domain::services::pairing::{
    AuthorityTuple, CeremonyId, ClockReading, Deadline, EndpointLedger, Fence, Grant, GrantState,
    Hex, LedgerRefusal, PreviousState, Proof, PublicKey, Registry, RoutePlan,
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
    /// A file may be visible without being durable, and the directory sync that would
    /// settle it failed: nothing was consumed, activated or reported saved.
    #[error("pairing state could not be confirmed durable: {0}")]
    DurabilityUnknown(String),
    /// The pin provenance record (who owns each pin) cannot be read, initialized or
    /// written. Nothing that depends on it was consumed, activated or pinned.
    #[error("pin provenance could not be established: {0}")]
    Provenance(String),
}

/// What `rustain peer reaffirm` found and did under the roster lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReaffirmOutcome {
    /// The operator now durably owns exactly this alias and key. `restored` when settling
    /// an owed revoke removed the confirmed pin and it was put back.
    Recorded {
        /// The confirmed pin had to be written again after settlement.
        restored: bool,
    },
    /// The roster no longer pins exactly the confirmed key under the alias: nothing was
    /// changed, and a changed key is never treated as confirmed.
    Changed(String),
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

/// A fact read from a file that may not have been readable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Known {
    /// It is so.
    Yes,
    /// It is not (the file was read and says so, or is absent).
    No,
    /// The file could not be read, or the barrier that confirms it failed.
    Unknown,
}

impl Known {
    fn of(value: bool) -> Self {
        if value { Self::Yes } else { Self::No }
    }
}

/// What a pairing's ceremony has durably left on this machine, read from the files
/// as they are now through one lock-held, barrier-confirmed snapshot (never from what
/// a caller believes it wrote).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    /// Where the ledger records the grant: `None` when the ledger cannot be read or
    /// does not know the ceremony.
    pub state: Option<GrantState>,
    /// The roster pins the grant's alias to the grant's key (whoever wrote it).
    pub pin: Known,
    /// The saved route for the alias is a paired route naming the grant's key.
    pub route: Known,
    /// A promoted grant, joined to that pin and (when a relay was agreed) to the very
    /// route entry carrying its revision: the one thing "paired" means.
    pub joined: bool,
    /// Why no confirmed snapshot could be taken (the barrier failed): every other field
    /// is then unknown and must not be read as absence.
    pub unknown: Option<String>,
}

/// The ledger file, as one read found it.
#[derive(Debug, Clone)]
pub(crate) enum LedgerState {
    /// No file.
    Absent,
    /// The ledger.
    Present(EndpointLedger),
    /// The file exists and cannot be read or parsed.
    Unreadable(String),
}

/// How the roster stands for one alias and key, for a notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinStanding {
    /// The alias pins that peer.
    Matching,
    /// Nothing on the roster pins that peer under that alias, or anywhere.
    Absent,
    /// The alias names another key now, or that peer is pinned under another alias.
    Replaced,
    /// The roster cannot be read.
    Unreadable(String),
}

/// The ledger, the roster pin and the saved route, read **together** under the roster
/// lock after the durability barrier, each with an explicit absent / present /
/// unreadable result.
#[derive(Debug, Clone)]
pub(crate) struct Snapshot {
    /// The pairing ledger.
    pub ledger: LedgerState,
    /// The roster.
    pub config: P2pConfigState,
    /// The saved routes.
    pub reach: PeerReachState,
    /// Who owns each pin.
    pub provenance: ProvenanceState,
}

impl Snapshot {
    fn grants_ledger(&self) -> Option<&EndpointLedger> {
        match &self.ledger {
            LedgerState::Present(ledger) => Some(ledger),
            _ => None,
        }
    }

    /// Why this snapshot cannot be trusted to say a grant is absent: a file that exists
    /// and cannot be read (ledger, roster or saved routes). `None` when every file was
    /// read or is confirmed absent.
    pub fn unreadable(&self) -> Option<String> {
        if let LedgerState::Unreadable(reason) = &self.ledger {
            return Some(reason.clone());
        }
        if let P2pConfigState::Malformed { reason } = &self.config {
            return Some(reason.clone());
        }
        if let PeerReachState::Malformed { reason } = &self.reach {
            return Some(reason.clone());
        }
        if let ProvenanceState::Unreadable(reason) = &self.provenance {
            return Some(reason.clone());
        }
        None
    }

    /// One grant by ceremony.
    pub fn grant(&self, ceremony: &CeremonyId) -> Option<&Grant> {
        self.grants_ledger()?.grant(ceremony)
    }

    /// Whether the roster pins `alias` to the key of `remote`.
    pub fn pinned(&self, alias: &str, remote: &str) -> Known {
        match &self.config {
            P2pConfigState::Present(peers) => Known::of(peers.iter().any(|peer| {
                peer.id == alias
                    && peer
                        .pinned_identity()
                        .is_some_and(|id| id.as_str() == remote)
            })),
            P2pConfigState::Absent => Known::No,
            P2pConfigState::Malformed { .. } => Known::Unknown,
        }
    }

    /// How the roster stands for `alias` and `remote`.
    pub fn pin_standing(&self, alias: &str, remote: &str) -> PinStanding {
        match &self.config {
            P2pConfigState::Malformed { reason } => PinStanding::Unreadable(reason.clone()),
            P2pConfigState::Absent => PinStanding::Absent,
            P2pConfigState::Present(peers) => {
                if self.pinned(alias, remote) == Known::Yes {
                    PinStanding::Matching
                } else if peers.iter().any(|peer| {
                    peer.id == alias
                        || peer
                            .pinned_identity()
                            .is_some_and(|id| id.as_str() == remote)
                }) {
                    PinStanding::Replaced
                } else {
                    PinStanding::Absent
                }
            }
        }
    }

    /// Whether the saved route for the grant's alias is a **paired** route naming the
    /// grant's key.
    pub fn route_names(&self, grant: &Grant) -> Known {
        let Ok(remote) = PeerId::parse(&grant.remote) else {
            return Known::No;
        };
        match &self.reach {
            PeerReachState::Present(store) => {
                Known::of(store.peer(&grant.alias).is_some_and(|reach| {
                    reach.paired
                        && crate::domain::services::peer_reach_filter::names_peer(
                            &reach.address,
                            &remote,
                        )
                }))
            }
            PeerReachState::Absent => Known::No,
            PeerReachState::Malformed { .. } => Known::Unknown,
        }
    }

    /// Whether `grant`, a promoted one, still stands in the ordinary trust files: its
    /// pin is on the roster **now** under its alias and names its key, and (when the
    /// pairing agreed a relay) the saved route for that alias is a paired entry that
    /// carries **exactly** its route revision, names its key and names exactly its
    /// agreed relay. A different entry for the same key (a successor's write before its
    /// commit, a refresh, another relay) is not this grant's route.
    pub fn joined(&self, grant: &Grant) -> bool {
        if !grant.is_promoted() || self.pinned(&grant.alias, &grant.remote) != Known::Yes {
            return false;
        }
        if !cfg!(feature = "p2p") || grant.relay.is_none() {
            return true;
        }
        let Ok(remote) = PeerId::parse(&grant.remote) else {
            return false;
        };
        let tuple = grant.tuple();
        match &self.reach {
            PeerReachState::Present(store) => store.peer(&grant.alias).is_some_and(|reach| {
                reach.paired
                    && !tuple.route_rev.is_empty()
                    && reach.rev == tuple.route_rev
                    && crate::domain::services::peer_reach_filter::names_peer(
                        &reach.address,
                        &remote,
                    )
                    && crate::domain::services::peer_reach_filter::relay_urls_of(&reach.address)
                        == [tuple.relay.clone()]
            }),
            _ => false,
        }
    }

    /// Every promoted grant joined to its pin and its route now.
    pub fn promoted(&self) -> impl Iterator<Item = &Grant> {
        self.grants_ledger()
            .into_iter()
            .flat_map(EndpointLedger::committed)
            .filter(|grant| self.joined(grant))
    }

    /// Whether `alias` is a promoted pairing joined now.
    pub fn alias_is_paired(&self, alias: &str) -> bool {
        self.promoted().any(|grant| grant.alias == alias)
    }

    /// The aliases of every promoted pairing joined now.
    pub fn promoted_aliases(&self) -> BTreeSet<String> {
        self.promoted().map(|grant| grant.alias.clone()).collect()
    }

    /// The promoted pairing with `peer`, as `(alias, generation)`.
    pub fn paired_with(&self, peer: &PeerId) -> Option<(String, u64)> {
        self.promoted()
            .filter(|grant| grant.remote == peer.as_str())
            .max_by_key(|grant| grant.generation)
            .map(|grant| (grant.alias.clone(), grant.generation))
    }

    /// The promoted grant whose tuple is exactly `tuple` and which is joined now.
    pub fn current(&self, tuple: &AuthorityTuple) -> Option<&Grant> {
        self.promoted().find(|grant| grant.tuple() == *tuple)
    }

    /// The route entry a joined grant's tuple names (the one the owner installs).
    pub fn route_of(&self, grant: &Grant) -> Option<&crate::domain::models::PeerReach> {
        match &self.reach {
            PeerReachState::Present(store) => store.peer(&grant.alias),
            _ => None,
        }
    }
}

/// One endpoint's pairing journal for a workspace.
#[derive(Debug, Clone)]
pub struct PairJournal {
    path: PathBuf,
    config_path: PathBuf,
    reach_path: PathBuf,
    /// The test clock and fault injection (see [`TestHooks`]).
    #[cfg(test)]
    hooks: std::sync::Arc<TestHooks>,
}

/// What a test may do to a journal that production never can: read an injected,
/// portable clock (so the transitions are exercised on every platform; the
/// production clock has witnesses of its own), move that clock, pass a reboot, make
/// the platform clockless, or make writes of the ledger fail.
#[cfg(test)]
#[derive(Default)]
struct TestHooks {
    /// Seconds added to the clock, so a test can pass the expiry without sleeping.
    skew: std::sync::atomic::AtomicU64,
    /// A boot id to read the clock under, so a test can be "after a reboot".
    boot_override: parking_lot::Mutex<Option<Hex<16>>>,
    /// Read the production clock instead of the injected one.
    production_clock: std::sync::atomic::AtomicBool,
    /// The platform has no suspend-inclusive monotonic clock.
    clockless: std::sync::atomic::AtomicBool,
    /// Ledger writes so far, and the fault from a given one onward.
    saves: std::sync::atomic::AtomicUsize,
    fault: parking_lot::Mutex<Option<(usize, SaveFault)>>,
    /// Ledger and route reads so far, and what to do after the `n`th of them (time
    /// passing while a file is read).
    reads: std::sync::atomic::AtomicUsize,
    after_read: parking_lot::Mutex<Option<(usize, std::sync::Arc<dyn Fn() + Send + Sync>)>>,
}

#[cfg(test)]
impl std::fmt::Debug for TestHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TestHooks")
    }
}

/// How an injected ledger write fails.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
enum SaveFault {
    /// Nothing reaches the disk.
    Before,
    /// The file is replaced and the write still reports an error (a directory sync
    /// that failed after the rename).
    AfterRename,
}

/// The hooks of the workspace whose ledger is `path`: one set per workspace, so every
/// journal over it (the session's, the transport owner's, a "restarted" one) reads the
/// one injected host clock and fails the same writes, as one host would.
#[cfg(test)]
fn test_hooks_for(path: &Path) -> std::sync::Arc<TestHooks> {
    static REGISTRY: std::sync::LazyLock<
        parking_lot::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<TestHooks>>>,
    > = std::sync::LazyLock::new(Default::default);
    REGISTRY
        .lock()
        .entry(path.to_path_buf())
        .or_default()
        .clone()
}

/// The injected clock's boot and its first reading.
#[cfg(test)]
const TEST_BOOT: Hex<16> = Hex([0x7E; 16]);
#[cfg(test)]
const TEST_EPOCH_NANOS: u64 = 1_000_000_000_000;

impl PairJournal {
    /// The journal of `workspace`, beside its `p2p.json`.
    #[must_use]
    pub fn for_workspace(workspace: &Path) -> Self {
        let path = workspace_p2p_pairing_path(workspace);
        Self {
            #[cfg(test)]
            hooks: test_hooks_for(&path),
            path,
            config_path: crate::infrastructure::paths::workspace_p2p_config_path(workspace),
            reach_path: crate::infrastructure::paths::workspace_p2p_reach_path(workspace),
        }
    }

    /// The journal beside a roster and a reach store that a lock-holding caller already
    /// names by path.
    #[must_use]
    pub(crate) fn for_paths(config_path: &Path, reach_path: &Path) -> Self {
        let path = config_path.with_file_name("p2p-pairing.json");
        Self {
            #[cfg(test)]
            hooks: test_hooks_for(&path),
            path,
            config_path: config_path.to_path_buf(),
            reach_path: reach_path.to_path_buf(),
        }
    }

    /// Now, on this host's suspend-inclusive monotonic clock with its boot: the clock
    /// grants expire on. A wall-clock step cannot move it, another boot cannot compare
    /// with it, and where it does not exist, or the kernel refuses the reading, the
    /// reading carries no boot (nothing is ever answerable and no grant can start).
    /// Every caller takes it **after** the file and roster reads it then decides on.
    fn now(&self) -> ClockReading {
        #[cfg(not(test))]
        {
            monotonic_reading()
        }
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering::SeqCst;
            let hooks = &self.hooks;
            let mut reading = if hooks.clockless.load(SeqCst) {
                UNAVAILABLE
            } else if hooks.production_clock.load(SeqCst) {
                monotonic_reading()
            } else {
                ClockReading {
                    boot: TEST_BOOT,
                    nanos: TEST_EPOCH_NANOS,
                }
            };
            reading.nanos = reading
                .nanos
                .saturating_add(hooks.skew.load(SeqCst).saturating_mul(1_000_000_000));
            if let Some(boot) = *hooks.boot_override.lock() {
                reading.boot = boot;
            }
            reading
        }
    }

    /// This journal's clock reading now (the clock a grant's deadline is measured on).
    #[must_use]
    pub(crate) fn clock_reading(&self) -> ClockReading {
        self.now()
    }

    /// Whether any pairing state was ever recorded here. A workspace that never
    /// paired has nothing to fence and its revoke behaves exactly as before.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// A read of the ledger or of a saved route has finished (test builds: the hook
    /// that lets time pass at exactly this point).
    fn note_read(&self) {
        #[cfg(test)]
        {
            let index = self
                .hooks
                .reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let hook = self.hooks.after_read.lock().clone();
            if let Some((nth, run)) = hook
                && index == nth
            {
                run();
            }
        }
    }

    fn load(&self) -> Result<EndpointLedger, JournalError> {
        let loaded = self.load_file();
        self.note_read();
        loaded
    }

    fn load_file(&self) -> Result<EndpointLedger, JournalError> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|error| JournalError::Unreadable(error.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(EndpointLedger::default())
            }
            Err(error) => Err(JournalError::Unreadable(error.to_string())),
        }
    }

    /// The durability barrier (R2): a **successful** sync of the directory that holds
    /// the ledger, the roster and the saved routes. Taken under the roster lock before
    /// any transition consumes state, whatever the bytes read back say: a rename whose
    /// directory sync failed is visible to every reader and durable to none. When it
    /// cannot be taken the caller stops and reports uncertainty; it never infers
    /// durability from readable bytes, and the next attempt retries the real sync.
    fn barrier(&self) -> Result<(), JournalError> {
        let mut seen: Vec<&Path> = Vec::new();
        for file in [&self.path, &self.config_path, &self.reach_path] {
            let Some(dir) = file.parent() else { continue };
            if seen.contains(&dir) {
                continue;
            }
            seen.push(dir);
            sync_directory_of(file).map_err(JournalError::DurabilityUnknown)?;
        }
        Ok(())
    }

    /// Read the ledger, the roster and the saved routes as one snapshot, under the roster
    /// lock the caller holds and **after** the durability barrier.
    pub(crate) fn snapshot_locked(
        &self,
        lock: &P2pConfigWriteLock,
    ) -> Result<Snapshot, JournalError> {
        self.barrier()?;
        Ok(self.read_locked(lock))
    }

    /// The same three reads **without** the barrier: what is visible, not what is known
    /// durable. Only the accessor's fail-closed path asks for it, to tell whether a
    /// pairing claims a peer at all when the barrier could not be taken; nothing may be
    /// admitted, consumed or reported saved on it.
    pub(crate) fn read_locked(&self, _lock: &P2pConfigWriteLock) -> Snapshot {
        #[cfg(test)]
        crate::adapters::peer_authority::trace::note_join(&self.config_path);
        let ledger = match std::fs::read_to_string(&self.path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(ledger) => LedgerState::Present(ledger),
                Err(error) => LedgerState::Unreadable(error.to_string()),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => LedgerState::Absent,
            Err(error) => LedgerState::Unreadable(error.to_string()),
        };
        Snapshot {
            ledger,
            config: load_workspace_p2p_config(&self.config_path),
            reach: load_workspace_p2p_reach(&self.reach_path),
            provenance: pin_provenance::load(&pin_provenance::path_for(&self.config_path)),
        }
    }

    /// One authority decision's read (R8a), under the roster lock the caller holds: the
    /// three files together, the ledger's absence established **by that read** (never by
    /// a check before the lock), and the durability barrier confirmed whenever a ledger
    /// is visible (a rename whose directory sync failed is visible to every reader and
    /// durable to none). Where the barrier fails, what was readable comes back with the
    /// error: it can speak only for a peer no ceremony claims.
    ///
    /// # Errors
    ///
    /// The barrier could not be taken.
    pub(crate) fn decide_locked(
        &self,
        lock: &P2pConfigWriteLock,
    ) -> Result<Snapshot, (JournalError, Box<Snapshot>)> {
        let mut snapshot = self.read_locked(lock);
        // Owner decision 42=A: before a decision consumes a pin, the provenance store is
        // initialized under this lock, from what this very read found (a journal that is
        // visible here is never stamped over). An initialization that cannot complete is
        // unknown, never "nothing to say".
        if matches!(snapshot.provenance, ProvenanceState::Absent) {
            let journal_exists = !matches!(snapshot.ledger, LedgerState::Absent);
            match pin_provenance::ensure_initialized(&self.config_path, journal_exists, lock) {
                Ok(_) => {
                    snapshot.provenance =
                        pin_provenance::load(&pin_provenance::path_for(&self.config_path))
                }
                Err(reason) => {
                    snapshot.provenance = ProvenanceState::Unreadable(format!(
                        "pin provenance could not be initialized: {reason}"
                    ));
                    return Err((JournalError::Provenance(reason), Box::new(snapshot)));
                }
            }
        }
        if matches!(snapshot.ledger, LedgerState::Absent) {
            return Ok(snapshot);
        }
        match self.barrier() {
            Ok(()) => Ok(snapshot),
            Err(error) => Err((error, Box::new(snapshot))),
        }
    }

    /// The ledger as it is **after the durability barrier**, under the roster lock: what
    /// a reader that is about to consume a record (a proof reader) must see, never a
    /// visible-but-unsynced write.
    fn confirmed_ledger(&self) -> Result<EndpointLedger, JournalError> {
        let _lock = P2pConfigWriteLock::acquire(&self.config_path).map_err(JournalError::Write)?;
        self.barrier()?;
        self.load()
    }

    /// [`Self::snapshot_locked`] under a lock taken here.
    pub(crate) fn snapshot(&self) -> Result<Snapshot, JournalError> {
        let lock = P2pConfigWriteLock::acquire(&self.config_path).map_err(JournalError::Write)?;
        self.snapshot_locked(&lock)
    }

    /// A snapshot **and** the roster lock it was taken under, for a caller that must
    /// keep the lock until it has acted on what it read (the owner's handoff).
    pub(crate) fn hold_snapshot(&self) -> Result<(P2pConfigWriteLock, Snapshot), JournalError> {
        let lock = P2pConfigWriteLock::acquire(&self.config_path).map_err(JournalError::Write)?;
        let snapshot = self.snapshot_locked(&lock)?;
        Ok((lock, snapshot))
    }

    /// One serialized transition: lock, barrier (when it recovers), load, recover (when
    /// `recover`), apply `step`, persist if anything changed.
    fn transact<R>(
        &self,
        recover: bool,
        step: impl FnOnce(&mut EndpointLedger) -> Result<R, JournalError>,
    ) -> Result<R, JournalError> {
        let lock = P2pConfigWriteLock::acquire(&self.config_path).map_err(JournalError::Write)?;
        if recover {
            // A transition that consumes state (recovery, a cancel, a join, a no-change
            // path) first settles whatever an earlier failed write left unconfirmed.
            self.barrier()?;
        }
        let mut ledger = self.load()?;
        let before = ledger.clone();
        if recover {
            self.recover_locked(&mut ledger, &lock)?;
        }
        let result = step(&mut ledger);
        if ledger != before {
            // Owner decision 42=A: the store exists, stamped from the pins that are
            // here now, before the first journal does.
            self.initialize_before_first_journal(&lock)?;
            self.save(&ledger)?;
        }
        result
    }

    /// Under the roster lock, before this journal's file is created: initialize the pin
    /// provenance store (a no-op once the journal exists or the marker is written).
    fn initialize_before_first_journal(
        &self,
        lock: &P2pConfigWriteLock,
    ) -> Result<(), JournalError> {
        if self.path.exists() {
            return Ok(());
        }
        pin_provenance::ensure_initialized(&self.config_path, false, lock)
            .map(drop)
            .map_err(JournalError::Provenance)
    }

    fn save(&self, ledger: &EndpointLedger) -> Result<(), JournalError> {
        let body = serde_json::to_string_pretty(ledger)
            .map_err(|error| JournalError::Write(error.to_string()))?;
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering::SeqCst;
            let index = self.hooks.saves.fetch_add(1, SeqCst);
            let fault = *self.hooks.fault.lock();
            if let Some((from, kind)) = fault
                && index >= from
            {
                if matches!(kind, SaveFault::AfterRename) {
                    write_config_atomically(&self.path, ".p2p-pairing-", &format!("{body}\n"))
                        .map_err(JournalError::Write)?;
                }
                return Err(JournalError::Write(
                    "the pairing state could not be made durable (injected fault)".to_owned(),
                ));
            }
        }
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
        let covered: Vec<_> = peers
            .iter()
            .filter(|peer| {
                fence.alias.as_deref() == Some(peer.id.as_str())
                    || peer
                        .pinned_identity()
                        .is_some_and(|id| fence.peer.as_deref() == Some(id.as_str()))
            })
            .collect();
        let mut aliases: Vec<String> = covered.iter().map(|peer| peer.id.clone()).collect();
        for peer in &covered {
            // An owed revoke fences the ceremony owner of a pin, never an operator who owns
            // the very same alias and key independently (R8b): that pin stays. An explicit
            // operator revoke dropped the operator's ownership before it recorded its fence.
            let independent = peer.pinned_identity().is_some_and(|identity| {
                pin_provenance::operator_owns(&self.config_path, &peer.id, identity.as_str())
            });
            if !independent {
                remove_peer_locked(&self.config_path, &peer.id, lock)
                    .map_err(JournalError::Write)?;
            }
        }
        // The ceremony owners go only now that the removal is durable, and the entries of
        // pins that are gone with them.
        pin_provenance::settle_revoke(
            &self.config_path,
            |entry| {
                fence.alias.as_deref() == Some(entry.alias.as_str())
                    || fence.peer.as_deref() == Some(entry.peer.as_str())
            },
            lock,
        )
        .map_err(JournalError::Provenance)?;
        aliases.extend(fence.alias.clone());
        aliases.sort();
        aliases.dedup();
        let peer = fence.peer.as_deref().and_then(|id| PeerId::parse(id).ok());
        crate::adapters::peer_authority::p2p_reach::clear_paired_reach_locked(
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
            verdict @ (PeerImportVerdict::Pin | PeerImportVerdict::AlreadyPinned) => {
                // A predecessor's intent is given its revision and base first, durably;
                // a record that cannot be migrated ends here with nothing written.
                let Some(grant) = self.settle_route_intent(ledger, grant)? else {
                    return Ok(());
                };
                // The route goes first and is inert without its pin (the dial map
                // joins reach to a pin on the very endpoint the route names). The
                // pin, the step that admits the peer, is last: whatever is
                // interrupted before it leaves nobody admitted, and a grant is
                // `Committed` (paired and reachable) only when both are persisted
                // **and** the marker that follows them is. The next recovery repeats
                // each idempotently.
                match self.recovery_step(&grant)? {
                    RouteStep::Write => self.stage_route(&grant, lock)?,
                    // This grant's own earlier write, recognized by its revision.
                    RouteStep::Owned => {}
                    // The saved route is neither the identity proving began on nor this
                    // grant's own write: another writer changed it, so this ceremony
                    // does not overwrite it. The grant ends; nothing was written.
                    RouteStep::Foreign => {
                        ledger.cancel(&grant.ceremony);
                        return Ok(());
                    }
                }
                // The exact ceremony claim is durable before the pin can appear, and stays
                // until an owed revoke has removed the pin durably (R8b). A pin already on
                // the roster is claimed, never converted: whoever owned it still does.
                pin_provenance::claim_ceremony(
                    &self.config_path,
                    &grant.tuple(),
                    verdict == PeerImportVerdict::AlreadyPinned,
                    lock,
                )
                .map_err(JournalError::Provenance)?;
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

    /// The identity of the saved route for `alias` as it is now: a revision, a
    /// tombstone's, an earlier build's entry (by its legacy digest) or absence. An
    /// unreadable store has none, and nothing is written through it.
    fn route_base(&self, alias: &str) -> Result<String, JournalError> {
        let state = load_workspace_p2p_reach(&self.reach_path);
        self.note_read();
        route_base_of(&state, alias).map_err(JournalError::Unreadable)
    }

    /// The route entry a grant writes with its pin, or `None` when it names no relay
    /// (or this build has no transport to route through).
    fn planned_route(
        &self,
        grant: &Grant,
    ) -> Result<Option<crate::domain::ports::PeerAddress>, JournalError> {
        #[cfg(feature = "p2p")]
        if let Some(relay) = &grant.relay {
            return crate::adapters::iroh::relay_only_address(&grant.key.0, relay)
                .map(Some)
                .map_err(|error| JournalError::Write(error.to_string()));
        }
        let _ = grant;
        Ok(None)
    }

    /// What promotion does to the alias's saved route, from the entry as it is now,
    /// under the roster lock every writer of that entry also takes: write the revision
    /// the grant proposed only if the entry still has exactly the identity proving
    /// began on, or never touch it. Nothing is inferred from the entry's contents.
    fn route_plan(&self, grant: &Grant) -> Result<RoutePlan, JournalError> {
        if self.planned_route(grant)?.is_none() {
            return Ok(RoutePlan::None);
        }
        if self.route_base(&grant.alias)? != grant.route_base {
            return Ok(RoutePlan::Fenced);
        }
        Ok(RoutePlan::Write {
            stamp: chrono::Utc::now().timestamp(),
        })
    }

    /// Give a predecessor's proven, interrupted intent its route revision and base,
    /// **durably, before the route is touched**, or end it. Two predecessor shapes exist
    /// and both are migrated by the same rule: the intent is completed only where the
    /// entry is exactly what that build's record says it was (the base it began on, or
    /// its own recorded write); a changed or occupied entry is foreign and the grant
    /// ends with nothing written. A grant that already carries a revision is returned
    /// as it is.
    fn settle_route_intent(
        &self,
        ledger: &mut EndpointLedger,
        grant: &Grant,
    ) -> Result<Option<Grant>, JournalError> {
        if grant.route_new.is_empty() && self.planned_route(grant)?.is_some() {
            let state = load_workspace_p2p_reach(&self.reach_path);
            self.note_read();
            let now = route_base_of(&state, &grant.alias).map_err(JournalError::Unreadable)?;
            let digest = match &state {
                PeerReachState::Present(store) => store
                    .peer(&grant.alias)
                    .map_or_else(|| "none".to_owned(), legacy_entry_digest),
                _ => "none".to_owned(),
            };
            let own_write = !grant.route_post.is_empty() && digest == grant.route_post;
            let on_base = if grant.route_rev.is_empty() {
                digest == "none"
            } else {
                digest == grant.route_rev
            };
            // A revision or a tombstone is a newer build's (another intent's) state: a
            // legacy digest cannot vouch for it, whatever its content, and a digest that
            // reads "absent" under a tombstone is not absence.
            let modern = now.starts_with("rev:") || now.starts_with("tomb:");
            if modern || !(own_write || on_base) {
                tracing::warn!(
                    alias = %grant.alias,
                    "an interrupted pairing of an earlier build could not be completed because \
                     a route for this peer already exists; nothing was admitted. Pair again."
                );
                ledger.cancel(&grant.ceremony);
                return Ok(None);
            }
            let stamp = if grant.route_stamp != 0 {
                grant.route_stamp
            } else {
                chrono::Utc::now().timestamp()
            };
            let adopted = ledger
                .adopt_route(&grant.ceremony, &now, &fresh_revision(), stamp)
                .map_err(JournalError::Ledger)?;
            // Durable before the route is written; an interruption after this point
            // resumes with the same revision.
            self.save(ledger)?;
            return Ok(Some(adopted));
        }
        Ok(Some(grant.clone()))
    }

    /// What recovery does about the route of a `Committing` grant that evidence proved.
    fn recovery_step(&self, grant: &Grant) -> Result<RouteStep, JournalError> {
        if self.planned_route(grant)?.is_none() {
            return Ok(RouteStep::Write);
        }
        let state = load_workspace_p2p_reach(&self.reach_path);
        self.note_read();
        let base = route_base_of(&state, &grant.alias).map_err(JournalError::Unreadable)?;
        if let PeerReachState::Present(store) = &state
            && !grant.route_new.is_empty()
            && store
                .peer(&grant.alias)
                .is_some_and(|reach| reach.paired && reach.rev == grant.route_new)
        {
            return Ok(RouteStep::Owned);
        }
        Ok(if base == grant.route_base {
            RouteStep::Write
        } else {
            RouteStep::Foreign
        })
    }

    /// Persist the peer-scoped route a grant names, beside its pin, as the write whose
    /// revision the intent recorded. A grant that names no relay stages nothing.
    fn stage_route(&self, grant: &Grant, lock: &P2pConfigWriteLock) -> Result<(), JournalError> {
        #[cfg(feature = "p2p")]
        if let Some(address) = self.planned_route(grant)? {
            let stamp = if grant.route_stamp == 0 {
                chrono::Utc::now().timestamp()
            } else {
                grant.route_stamp
            };
            crate::adapters::peer_authority::p2p_reach::stage_paired_reach_locked(
                &self.reach_path,
                &grant.alias,
                &address,
                stamp,
                &grant.route_new,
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

    /// Whether `alias` is a **promoted** pairing: a committed grant (evidence-gated,
    /// pin and route both persisted) joined to the pin and the exact saved paired
    /// route in one lock-held snapshot. Never true for a pending or probe-only grant,
    /// and never when the snapshot cannot be taken. A workspace that never paired is
    /// not asked anything and creates nothing.
    #[must_use]
    pub fn is_paired(&self, alias: &str) -> bool {
        self.exists()
            && self
                .snapshot()
                .is_ok_and(|snapshot| snapshot.alias_is_paired(alias))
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
        self.snapshot().ok()?.paired_with(peer)
    }

    /// The aliases of every promoted pairing joined to its pin and exact route now: the
    /// aliases whose saved paired route may carry the pairing's relay exception.
    #[must_use]
    pub fn promoted_aliases(&self) -> BTreeSet<String> {
        if !self.exists() {
            return BTreeSet::new();
        }
        self.snapshot()
            .map_or_else(|_| BTreeSet::new(), |snapshot| snapshot.promoted_aliases())
    }

    /// Whether any promoted pairing stands here (see [`Self::is_paired`]). A pending,
    /// probe-only, cancelled or fenced journal is not one: it must not bring a
    /// transport up at start.
    #[must_use]
    pub fn any_paired(&self) -> bool {
        self.exists()
            && self
                .snapshot()
                .is_ok_and(|snapshot| snapshot.promoted().next().is_some())
    }

    /// Both operators decided and this side verified both signed votes: make the
    /// grant **probe-only** (durable, expiring, outside ordinary admission) and give it
    /// the route revision it proposes, in the same durable record, before any proof is
    /// issued. `None` when the roster refuses this peer (the grant is ended: a conflict
    /// never heals); nothing is pinned or staged in either case.
    pub fn begin_proving(&self, ceremony: &CeremonyId) -> Result<Option<Grant>, JournalError> {
        self.transact(true, |ledger| {
            let alias = ledger
                .grant(ceremony)
                .map(|grant| grant.alias.clone())
                .ok_or(JournalError::Ledger(LedgerRefusal::Unknown))?;
            let base = self.route_base(&alias)?;
            // Taken after the lock, the load, recovery and the route read: the window
            // starts from a reading no blocking step precedes.
            let now = self.now();
            if now.boot == UNAVAILABLE.boot {
                return Err(JournalError::Write(
                    "this platform has no suspend-inclusive monotonic clock, so no pending \
                     pairing can be timed"
                        .to_owned(),
                ));
            }
            ledger
                .begin_proving(ceremony, &now, base)
                .map_err(JournalError::Ledger)?;
            let grant = ledger
                .propose_route(ceremony, &fresh_revision())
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
        Ok(self.proving_lease(ceremony)?.map(|(grant, _)| grant))
    }

    /// [`Self::proving_grant`] with the grant's own **original** deadline (boot and
    /// suspend-inclusive reading), never a duration: what a live lease for this grant
    /// carries, however many times it is asked for and however long the caller waited
    /// for a lock first.
    pub fn proving_lease(
        &self,
        ceremony: &CeremonyId,
    ) -> Result<Option<(Grant, Deadline)>, JournalError> {
        // The proof reader consumes the record: it reads it only after the barrier, so a
        // proving grant whose directory sync failed answers no proof.
        let ledger = self.confirmed_ledger()?;
        // After the load: a reading taken first could be stale by the file read.
        let now = self.now();
        Ok(ledger
            .proving_grant(ceremony, &now)
            .and_then(|grant| grant.expires.map(|deadline| (grant.clone(), deadline))))
    }

    /// Whether a probe from `peer` may be answered because a live probe-only grant
    /// names it. The one question the pending state answers; it admits no frame.
    #[must_use]
    pub fn proving_peer(&self, peer: &PeerId) -> bool {
        // A decision (R8a): the ledger's absence is what the read under the lock finds, not
        // what a check before it found; a directory nobody ever wrote has no grant.
        let Ok(crate::adapters::peer_authority::p2p_config::DecisionLock::Held(_lock)) =
            P2pConfigWriteLock::acquire_for_decision(
                &self.config_path,
                std::time::Duration::from_secs(2),
            )
        else {
            return false;
        };
        self.barrier().is_ok()
            && self.load().is_ok_and(|ledger| {
                let now = self.now();
                ledger.proving_peer(peer.as_str(), &now)
            })
    }

    /// Promote a probe-only grant to ordinary trust on `proof`, under the roster
    /// lock: the proof must match the stored grant exactly (the authority tuple),
    /// inside its window and unfenced; then the intent and its post-image are recorded
    /// durably, and only then the paired route, the pin and the marker are written
    /// (recoverable: a crash after the evidence is recorded is finished by the next
    /// recovery, and one before it leaves nothing). Returns where the grant ended up:
    /// `Committed`, or `Cancelled` when the roster refused the pin or a revoke fenced
    /// the grant meanwhile.
    pub fn promote(&self, proof: &Proof) -> Result<GrantState, JournalError> {
        self.begin_promotion(proof)?;
        self.recover()?;
        // A no-change transition: it takes the barrier first, so a marker whose
        // directory sync failed is never read as committed.
        self.transact(true, |ledger| {
            ledger
                .grant(&proof.ceremony)
                .map(|grant| grant.state)
                .ok_or(JournalError::Ledger(LedgerRefusal::Unknown))
        })
    }

    /// Record the evidence-backed intent to promote, under the roster lock: the
    /// route is judged from the entry as it is **now** (a changed entry ends the
    /// grant), and the deadline is read after that and every other read, immediately
    /// before the intent is recorded.
    fn begin_promotion(&self, proof: &Proof) -> Result<Grant, JournalError> {
        self.transact(true, |ledger| {
            let plan = match ledger
                .grant(&proof.ceremony)
                .filter(|grant| grant.state == GrantState::Proving)
            {
                Some(grant) => self.route_plan(grant)?,
                None => RoutePlan::None,
            };
            let now = self.now();
            ledger
                .begin_promote(proof, &now, plan)
                .map_err(JournalError::Ledger)
        })
    }

    /// What this ceremony has durably left here, read from the files now through one
    /// lock-held, barrier-confirmed snapshot. The answer a surface reports after a
    /// failure: never what a caller believes it wrote. When no confirmed snapshot can be
    /// taken the answer says so and every fact is unknown, not absent.
    #[must_use]
    pub fn saved(&self, grant: &Grant) -> Saved {
        match self.snapshot() {
            Ok(snapshot) => {
                let state = snapshot.grant(&grant.ceremony).map(|g| g.state);
                let stands = snapshot
                    .grant(&grant.ceremony)
                    .is_some_and(|recorded| snapshot.joined(recorded));
                Saved {
                    state,
                    pin: snapshot.pinned(&grant.alias, &grant.remote),
                    route: snapshot.route_names(grant),
                    joined: stands,
                    unknown: None,
                }
            }
            Err(error) => Saved {
                state: None,
                pin: Known::Unknown,
                route: Known::Unknown,
                joined: false,
                unknown: Some(error.to_string()),
            },
        }
    }

    /// Complete interrupted revokes, end what expired or was never proven, and finish
    /// proven promotions. Runs at startup and before any other transition.
    pub fn recover(&self) -> Result<(), JournalError> {
        self.transact(true, |_| Ok(()))
    }

    /// The records that are not pairings here and are still unresolved (a predecessor's
    /// pin-on-votes commit that survived a crash before its probe, or one that promoted a
    /// route without recording its revision), each with how the roster stands for it now.
    /// One lock-held, barrier-confirmed snapshot: an unreadable state is reported as
    /// unreadable, never as nothing to report.
    fn legacy_facts(&self) -> Result<Vec<(String, PinStanding)>, JournalError> {
        if !self.exists() {
            return Ok(Vec::new());
        }
        let snapshot = self.snapshot()?;
        let ledger = match &snapshot.ledger {
            LedgerState::Present(ledger) => ledger,
            LedgerState::Absent => return Ok(Vec::new()),
            LedgerState::Unreadable(reason) => {
                return Err(JournalError::Unreadable(reason.clone()));
            }
        };
        let mut facts: Vec<(String, PinStanding)> = ledger
            .legacy_unproven()
            // Settled only by a current pairing that is promoted and joined now (the
            // same alias or the same peer, paired again since).
            .filter(|legacy| {
                !snapshot
                    .promoted()
                    .any(|current| current.alias == legacy.alias || current.remote == legacy.remote)
            })
            .map(|grant| {
                (
                    grant.alias.clone(),
                    snapshot.pin_standing(&grant.alias, &grant.remote),
                )
            })
            .collect();
        facts.sort_by(|a, b| a.0.cmp(&b.0));
        facts.dedup_by(|a, b| a.0 == b.0);
        Ok(facts)
    }

    /// Aliases whose committed record is not a pairing here and is still unresolved.
    /// Nothing here deletes their pin or route (those may be the operator's own).
    #[must_use]
    pub fn legacy_unproven_aliases(&self) -> Vec<String> {
        self.legacy_facts()
            .map(|facts| facts.into_iter().map(|(alias, _)| alias).collect())
            .unwrap_or_default()
    }

    /// The one operator notice for [`Self::legacy_facts`], if any: only for state that is
    /// still unresolved, from one snapshot, in the same words at daemon startup (with
    /// `listen` on or off) and in the issuer's terminal. It says whether the matching pin
    /// exists, is absent or replaced, or cannot be read, and says only that the
    /// **pairing-specific relay exception** is unavailable: a relay the operator
    /// configured still carries ordinary traffic, and nothing here claims otherwise.
    #[must_use]
    pub fn legacy_notice(&self) -> Option<String> {
        let facts = match self.legacy_facts() {
            Ok(facts) => facts,
            Err(error) => {
                return Some(format!(
                    "This machine could not read its pairing state ({error}), so whether any \
                     earlier pairing needs attention is unknown."
                ));
            }
        };
        if facts.is_empty() {
            return None;
        }
        let sentences: Vec<String> = facts
            .iter()
            .map(|(alias, standing)| match standing {
                PinStanding::Matching => format!(
                    "{alias}: this machine's roster still pins that peer; it admits only a pin \
                     you own, and `rustain peer reaffirm {alias}` confirms it"
                ),
                PinStanding::Absent => {
                    format!("{alias}: no pin for that peer is on this machine's roster now")
                }
                PinStanding::Replaced => format!(
                    "{alias}: the roster no longer pins that peer under that alias (it names \
                     another key, or the peer is pinned under another alias)"
                ),
                PinStanding::Unreadable(reason) => format!(
                    "{alias}: this machine's roster could not be read ({reason}), so whether a \
                     pin still admits that peer is unknown"
                ),
            })
            .collect();
        Some(format!(
            "An earlier build paired {} without recording what this build needs to treat it as \
             paired. {}. It has no pairing-specific relay exception and no owner routing now; a \
             relay you configured yourself still carries ordinary traffic. Pair again \
             (`rustain pair`), or revoke it with `rustain peer revoke`.",
            facts
                .iter()
                .map(|(alias, _)| alias.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            sentences.join("; ")
        ))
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
    ///
    /// This is the operator's revoke (what [`Self::revoke`] records): the operator's own
    /// ownership of what it covers ends under the same lock, before the fence is
    /// recorded, so the removal that is owed takes every owner of the pin.
    /// [`Self::fence_ceremonies`] is the revoke of a pairing alone.
    pub fn fence_revoke(
        &self,
        alias: Option<&str>,
        peer: Option<&str>,
    ) -> Result<Option<u64>, JournalError> {
        if !self.exists() {
            return Ok(None);
        }
        let lock = P2pConfigWriteLock::acquire(&self.config_path).map_err(JournalError::Write)?;
        pin_provenance::drop_operator_covering(&self.config_path, alias, peer, &lock)
            .map_err(JournalError::Provenance)?;
        let mut ledger = self.load()?;
        let generation = ledger.revoke(alias, peer);
        self.save(&ledger)?;
        Ok(Some(generation))
    }

    /// The revoke of a **pairing** alone: every covered grant ends and its pin removal is
    /// owed, but an operator who independently owns the very same alias and key keeps the
    /// pin (R8b). The pin's ceremony owners are fenced before any admission or removal:
    /// nothing admits it as a pairing from the moment the fence is durable.
    pub fn fence_ceremonies(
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
        // A manual pin consumes the owed revokes the ledger records: it reads them only
        // after the barrier (an explicit revoke, by contrast, never waits for one).
        self.barrier()?;
        let mut ledger = self.load()?;
        self.settle_revokes(&mut ledger, &lock)?;
        pin_peer_operator_locked(&self.config_path, alias, key, &lock).map_err(JournalError::Write)
    }

    /// `rustain peer reaffirm`: the operator confirmed that **exactly** `confirmed` is the
    /// key pinned under `alias` and is theirs. Under the roster lock: the exact key is
    /// revalidated, every owed revoke is settled, and the pin is read again; only when
    /// settlement removed that very pin is the confirmed key put back (never over a
    /// successor, never a changed key); then the operator's ownership of the exact alias and
    /// key is recorded durably. The ceremony owners of a live pairing are left as they are.
    ///
    /// # Errors
    ///
    /// The ledger, the roster or the provenance store cannot be read, or something could not
    /// be written. Nothing confers ownership on a state this call could not establish.
    pub fn reaffirm(
        &self,
        alias: &str,
        confirmed: &PinnedKey,
    ) -> Result<ReaffirmOutcome, JournalError> {
        let identity = confirmed
            .peer_id()
            .map_err(|error| JournalError::Unreadable(error.to_string()))?;
        let lock = P2pConfigWriteLock::acquire(&self.config_path).map_err(JournalError::Write)?;
        let journal_exists = self.path.exists();
        if journal_exists {
            self.barrier()?;
        }
        if let ProvenanceState::Unreadable(reason) =
            pin_provenance::load(&pin_provenance::path_for(&self.config_path))
        {
            return Err(JournalError::Provenance(reason));
        }
        let pins_confirmed = |config: &P2pConfigState| match config {
            P2pConfigState::Present(peers) => peers
                .iter()
                .any(|peer| peer.id == alias && peer.pinned_identity().as_ref() == Some(&identity)),
            _ => false,
        };
        let config = load_workspace_p2p_config(&self.config_path);
        if let P2pConfigState::Malformed { reason } = &config {
            return Err(JournalError::Unreadable(reason.clone()));
        }
        if !pins_confirmed(&config) {
            return Ok(ReaffirmOutcome::Changed(format!(
                "the roster no longer pins the confirmed key under {alias:?}"
            )));
        }
        if journal_exists {
            let mut ledger = self.load()?;
            self.settle_revokes(&mut ledger, &lock)?;
        }
        let config = load_workspace_p2p_config(&self.config_path);
        match peer_import_verdict(alias, confirmed, &config) {
            PeerImportVerdict::AlreadyPinned => {
                pin_provenance::record_operator(&self.config_path, alias, identity.as_str(), &lock)
                    .map_err(JournalError::Provenance)?;
                Ok(ReaffirmOutcome::Recorded { restored: false })
            }
            PeerImportVerdict::Pin => {
                pin_peer_operator_locked(&self.config_path, alias, confirmed, &lock)
                    .map_err(JournalError::Write)?;
                Ok(ReaffirmOutcome::Recorded { restored: true })
            }
            PeerImportVerdict::RefuseUnreadable { reason } => Err(JournalError::Unreadable(reason)),
            _ => Ok(ReaffirmOutcome::Changed(format!(
                "after settling owed revokes the roster pins another key (or another alias) for \
                 {alias:?}"
            ))),
        }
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
        if matches!(outcome, RevokeOutcome::Removed { .. }) {
            // The operator's own ownership of what this revoke covers ends with it, under
            // this lock and **before** the fence: the settlement that follows then fences
            // every owner. The store exists before the first journal does.
            self.initialize_before_first_journal(&lock)?;
            pin_provenance::drop_operator_covering(
                &self.config_path,
                Some(&alias),
                peer.as_ref().map(PeerId::as_str),
                &lock,
            )
            .map_err(JournalError::Provenance)?;
        }
        ledger.revoke(Some(&alias), peer.as_ref().map(PeerId::as_str));
        self.initialize_before_first_journal(&lock)?;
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

/// What recovery does with the saved route of a grant that evidence proved.
enum RouteStep {
    /// Write the grant's entry (it is as proving began, or nothing is written).
    Write,
    /// The entry is exactly this grant's own recorded write.
    Owned,
    /// The entry is neither: another writer changed it.
    Foreign,
}

/// The reading of a platform with no suspend-inclusive monotonic clock: no boot, so
/// nothing is ever answerable against it.
const UNAVAILABLE: ClockReading = ClockReading {
    boot: Hex([0; 16]),
    nanos: 0,
};

/// The production reading of this host's suspend-inclusive monotonic clock with its
/// boot (cheap: the boot is read once per process).
pub(crate) fn monotonic_reading() -> ClockReading {
    #[cfg(target_os = "linux")]
    {
        static CLOCK: std::sync::OnceLock<BoottimeClock> = std::sync::OnceLock::new();
        // A boot id that cannot be read, or a kernel that refuses the reading, is the
        // clockless reading: never a zero reading under a valid boot.
        let clock = match CLOCK.get() {
            Some(clock) => *clock,
            None => match BoottimeClock::new() {
                Ok(clock) => *CLOCK.get_or_init(|| clock),
                Err(_) => return UNAVAILABLE,
            },
        };
        clock.try_now().unwrap_or(UNAVAILABLE)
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
            alias: grant.alias.clone(),
            route_rev: grant.route_new.clone(),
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
        self.begin_promotion(&Self::proof_for(&grant))
    }

    /// Read this journal's clock as if the host had rebooted since.
    pub(crate) fn simulate_reboot(&self) {
        *self.hooks.boot_override.lock() = Some(Hex([0xEE; 16]));
    }

    /// Move this journal's clock forward.
    pub(crate) fn advance_clock(&self, seconds: u64) {
        self.hooks
            .skew
            .fetch_add(seconds, std::sync::atomic::Ordering::SeqCst);
    }

    /// Read the production clock (the platform's own) instead of the injected one.
    pub(crate) fn use_production_clock(&self) {
        self.hooks
            .production_clock
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Make this journal's platform clockless, as every platform but Linux is.
    pub(crate) fn make_clockless(&self) {
        self.hooks
            .clockless
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// From the `after`th ledger write onward (counted from now), every write fails.
    /// `after_rename`: the file is replaced and the write still reports an error (a
    /// directory sync that failed after the rename); otherwise nothing reaches the disk.
    pub(crate) fn fail_saves(&self, after: usize, after_rename: bool) {
        use std::sync::atomic::Ordering::SeqCst;
        let from = self.hooks.saves.load(SeqCst) + after;
        let kind = if after_rename {
            SaveFault::AfterRename
        } else {
            SaveFault::Before
        };
        *self.hooks.fault.lock() = Some((from, kind));
    }

    /// Ledger writes work again.
    pub(crate) fn heal_saves(&self) {
        *self.hooks.fault.lock() = None;
    }

    /// Run `run` right after the `nth` ledger or route read from now (0 is the next):
    /// time passing while a file is being read.
    pub(crate) fn after_read(&self, nth: usize, run: impl Fn() + Send + Sync + 'static) {
        use std::sync::atomic::Ordering::SeqCst;
        let at = self.hooks.reads.load(SeqCst) + nth;
        *self.hooks.after_read.lock() = Some((at, std::sync::Arc::new(run)));
    }
}

#[cfg(all(test, feature = "p2p"))]
#[path = "migration_plan_tests.rs"]
mod migration_tests;

#[cfg(all(test, feature = "p2p"))]
#[path = "pair_journal_round4_tests.rs"]
mod round4_tests;

#[cfg(all(test, feature = "p2p"))]
#[path = "peer_authority_round6_tests.rs"]
mod round6_tests;

#[cfg(all(test, feature = "p2p"))]
#[path = "peer_authority_round8_tests.rs"]
pub(crate) mod round8_tests;

#[cfg(all(test, feature = "p2p"))]
#[path = "pin_provenance_tests.rs"]
mod provenance_tests;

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
            self.try_now().unwrap_or(ClockReading {
                boot: Hex([0; 16]),
                nanos: 0,
            })
        }
    }

    impl BoottimeClock {
        /// The reading, or `None` when the kernel refused it: a failed `clock_gettime`
        /// must never become a zero reading under a valid boot.
        #[must_use]
        pub fn try_now(&self) -> Option<ClockReading> {
            self.read(libc::CLOCK_BOOTTIME)
        }

        /// One reading of `clock`, or `None` when the call failed.
        pub(super) fn read(&self, clock: libc::clockid_t) -> Option<ClockReading> {
            // SAFETY: an all-zero `timespec` is a valid out-parameter.
            let mut spec: libc::timespec = unsafe { std::mem::zeroed() };
            // SAFETY: valid pointer to a live `timespec`.
            if unsafe { libc::clock_gettime(clock, &mut spec) } != 0 {
                return None;
            }
            let nanos = u64::try_from(spec.tv_sec)
                .ok()?
                .checked_mul(1_000_000_000)?
                .checked_add(u64::try_from(spec.tv_nsec).ok()?)?;
            Some(ClockReading {
                boot: self.boot,
                nanos,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use ed25519_dalek::SigningKey;

    use super::*;
    use crate::adapters::peer_authority::p2p_config::pin_peer_in_workspace_config;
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
        crate::adapters::peer_authority::p2p_config::remove_peer_from_workspace_config(
            &ws.config(),
            "srv",
        )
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

    /// R3-262-10 / R3-262-07: the platform's clock, read for real. It is
    /// `CLOCK_BOOTTIME` (not the monotonic clock that stops in suspend, not the wall
    /// clock) and carries this boot's ID; a reading the kernel refuses is no reading.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_production_clock_reads_boottime_and_names_this_boot() {
        let clock = BoottimeClock::new().unwrap();
        let before = clock.read(libc::CLOCK_BOOTTIME).expect("boottime");
        let ours = monotonic_reading();
        let after = clock.read(libc::CLOCK_BOOTTIME).expect("boottime");
        assert_eq!(ours.boot, before.boot);
        assert!(
            before.nanos <= ours.nanos && ours.nanos <= after.nanos,
            "{} is not a CLOCK_BOOTTIME reading between {} and {}",
            ours.nanos,
            before.nanos,
            after.nanos
        );
        // The wall clock is on another scale altogether.
        let wall = clock.read(libc::CLOCK_REALTIME).expect("realtime");
        assert!(ours.nanos < wall.nanos / 2, "the wall clock was read");
        // A clock id the kernel refuses is no reading (never zero under a valid boot).
        assert_eq!(clock.read(-1), None);
        assert_eq!(clock.read(0x7fff_fff0), None);
    }

    /// R3-262-10: without the platform's clock nothing is ever answerable and no grant
    /// can start; the production entry stays refused where the clock does not exist.
    #[test]
    fn a_platform_without_the_clock_starts_no_grant_and_answers_nothing() {
        let ws = Workspace::new();
        routed(&ws, 1, "srv", 3);
        ws.journal.make_clockless();
        assert!(matches!(
            ws.journal.begin_proving(&id(1)),
            Err(JournalError::Write(message)) if message.contains("monotonic clock")
        ));
        assert!(!ws.journal.proving_peer(&peer_of(3)));
        #[cfg(not(target_os = "linux"))]
        assert_eq!(monotonic_reading(), UNAVAILABLE);
        #[cfg(target_os = "linux")]
        assert_ne!(monotonic_reading(), UNAVAILABLE);
    }

    /// R3-262-07: the deadline is judged on a reading taken **after** the file reads
    /// that the decision rests on. Time that passes while the ledger is loaded, or while
    /// the saved route is read under the lock, ends the window: a reading taken before
    /// them would still have promoted.
    #[test]
    fn the_deadline_is_judged_after_the_reads_it_rests_on() {
        use crate::domain::services::pairing::PROVING_WINDOW_SECS;
        #[allow(unused_mut)]
        let mut cases = vec![(0, "the ledger load")];
        #[cfg(feature = "p2p")]
        cases.push((1, "the route read under the lock"));
        for (nth, label) in cases {
            let ws = Workspace::new();
            routed(&ws, 1, "srv", 3);
            let grant = ws.journal.begin_proving(&id(1)).unwrap().unwrap();
            let proof = PairJournal::proof_for(&grant);
            let journal = ws.journal.clone();
            ws.journal.after_read(nth, move || {
                journal.advance_clock(PROVING_WINDOW_SECS);
            });
            // Ended by recovery's own sweep (which also reads after the load) or
            // refused as expired: either way not promoted.
            let outcome = ws.journal.promote(&proof);
            assert!(
                matches!(
                    outcome,
                    Err(JournalError::Ledger(
                        LedgerRefusal::Expired | LedgerRefusal::Terminal
                    ))
                ),
                "time passed during {label} and the stale reading promoted: {outcome:?}"
            );
            assert!(ws.pinned_aliases().is_empty(), "{label}: a pin was written");
            assert_eq!(
                ws.journal.grant(&id(1)).unwrap().unwrap().state,
                GrantState::Cancelled
            );
        }
        // Control: with no time passing, the same promotion succeeds.
        let ws = Workspace::new();
        routed(&ws, 1, "srv", 3);
        let grant = ws.journal.begin_proving(&id(1)).unwrap().unwrap();
        assert_eq!(
            ws.journal.promote(&PairJournal::proof_for(&grant)).unwrap(),
            GrantState::Committed
        );
        // And a probe is not answered on a reading older than the file it read.
        let ws = Workspace::new();
        routed(&ws, 2, "srv", 3);
        ws.journal.begin_proving(&id(2)).unwrap().unwrap();
        assert!(ws.journal.proving_peer(&peer_of(3)));
        let journal = ws.journal.clone();
        ws.journal
            .after_read(0, move || journal.advance_clock(PROVING_WINDOW_SECS));
        assert!(!ws.journal.proving_peer(&peer_of(3)));
    }

    /// R3-262-09: an old record is reported only while it is unresolved. Pairing the
    /// same peer again (the pin and route a promoted grant stands behind) settles it, and
    /// so does revoking it; neither keeps telling the operator to pair again or revoke a
    /// peer that is qualified now.
    #[cfg(feature = "p2p")]
    #[test]
    fn a_legacy_record_is_reported_only_while_it_is_unresolved() {
        let ws = Workspace::new();
        pin_peer_in_workspace_config(&ws.config(), "srv", &pinned(3)).unwrap();
        routed(&ws, 1, "srv", 3);
        let text = std::fs::read_to_string(&ws.journal.path).unwrap();
        std::fs::write(
            &ws.journal.path,
            text.replace("\"Pending\"", "\"Committed\""),
        )
        .unwrap();
        let notice = ws.restarted().legacy_notice().expect("unresolved");
        assert!(
            notice.contains("srv") && notice.contains("Pair again"),
            "{notice}"
        );
        assert!(
            notice.contains("still pins that peer")
                && notice.contains("pairing-specific relay exception")
                && notice.contains("relay you configured yourself still carries ordinary traffic"),
            "the operator is told what the old state still does, and only that: {notice}"
        );
        // Paired again, under the same alias and key: promoted and joined.
        routed(&ws, 2, "srv", 3);
        assert_eq!(
            ws.restarted().commit(&id(2)).unwrap(),
            GrantState::Committed
        );
        assert!(ws.restarted().is_paired("srv"));
        assert_eq!(
            ws.restarted().legacy_notice(),
            None,
            "a qualified alias is told to pair again"
        );
        // Control: the record that settled nothing still reports, and a revoke settles it.
        let ws = Workspace::new();
        pin_peer_in_workspace_config(&ws.config(), "srv", &pinned(3)).unwrap();
        routed(&ws, 1, "srv", 3);
        let text = std::fs::read_to_string(&ws.journal.path).unwrap();
        std::fs::write(
            &ws.journal.path,
            text.replace("\"Pending\"", "\"Committed\""),
        )
        .unwrap();
        assert!(ws.restarted().legacy_notice().is_some());
        ws.restarted().revoke("srv").unwrap();
        assert_eq!(ws.restarted().legacy_notice(), None);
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
        crate::adapters::peer_authority::p2p_config::peer_dial_verdict_from_workspace(
            ws.dir.path(),
            &peer_of(seed),
        ) == crate::domain::services::peer_dial::PeerDialVerdict::Admit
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
        crate::adapters::peer_authority::p2p_config::remove_peer_from_workspace_config(
            &ws.config(),
            "srv",
        )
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
        // Where the platform has the clock, this case reads the platform's own, so the
        // boot binding below is the kernel's. Elsewhere (and in every other case here)
        // the clock is the injected, portable one.
        #[cfg(target_os = "linux")]
        ws.journal.use_production_clock();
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
    use crate::adapters::peer_authority::p2p_config::remove_peer_from_workspace_config;
    use crate::adapters::peer_authority::p2p_reach::{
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
        // A route store that cannot be read has no identity a promotion could compare
        // against (an error is never read as "nothing there"), so proving does not even
        // begin: the grant stays short of `Committed`.
        assert!(f.journal.commit(&id(1)).is_err());
        assert_ne!(
            f.journal.grant(&id(1)).unwrap().unwrap().state,
            GrantState::Committed
        );
        assert!(
            !f.journal.is_paired("srv"),
            "not paired until both are persisted"
        );
        // Repaired, the same pairing completes.
        std::fs::remove_file(f.reach_path()).unwrap();
        assert_eq!(f.journal.commit(&id(1)).unwrap(), GrantState::Committed);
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
        crate::adapters::peer_authority::p2p_config::pin_peer_in_workspace_config(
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
        crate::adapters::peer_authority::p2p_reach::clear_paired_reach(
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
            crate::adapters::peer_authority::p2p_config::pin_peer_in_workspace_config(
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

    fn state_of(f: &Fixture, ceremony: u8) -> GrantState {
        f.journal.grant(&id(ceremony)).unwrap().unwrap().state
    }

    /// R3-262-03: first promotion compares the saved route **strictly**. Two ceremonies
    /// for the same peer, alias and relay both begin proving on the same base; the
    /// first promotes and writes its entry; the second is not admitted by that entry
    /// just because it names the same peer and relay: the entry changed since the
    /// second began, so it ends and the first's route stands untouched.
    #[test]
    fn a_second_ceremony_for_the_same_peer_and_relay_is_not_the_first_ones_write() {
        let f = Fixture::new();
        for ceremony in [1, 2] {
            f.journal
                .begin_pending_routed(id(ceremony), "srv", key_bytes(3), Some(RELAY.to_owned()))
                .unwrap();
        }
        let first = f.journal.begin_proving(&id(1)).unwrap().unwrap();
        let second = f.journal.begin_proving(&id(2)).unwrap().unwrap();
        assert_eq!(
            f.journal.promote(&PairJournal::proof_for(&first)).unwrap(),
            GrantState::Committed
        );
        let written = std::fs::read(f.reach_path()).unwrap();
        assert_eq!(
            f.journal.promote(&PairJournal::proof_for(&second)),
            Err(JournalError::Ledger(LedgerRefusal::RouteChanged))
        );
        assert_eq!(
            std::fs::read(f.reach_path()).unwrap(),
            written,
            "the second ceremony wrote over the first's route"
        );
        assert_eq!(state_of(&f, 2), GrantState::Cancelled);
        assert!(f.journal.is_paired("srv"), "the first pairing stands");
    }

    /// R3-262-03: recovery of a promotion whose route write landed and whose pin did
    /// not finishes it only when the route on file is the exact write the intent
    /// recorded. The same peer, relay and `paired` marker with another capture time is
    /// somebody else's entry: the grant ends and the entry is left as it is.
    #[test]
    fn recovery_finishes_only_the_exact_write_it_recorded() {
        let run = |stamp_shift: i64| {
            let f = Fixture::new();
            f.journal
                .begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()))
                .unwrap();
            let grant = f.journal.stage_commit(&id(1)).unwrap();
            assert!(!grant.route_new.is_empty(), "the intent records its write");
            // The process died after the route write, before the pin. A shifted write is
            // another writer's entry that merely looks alike: it has its own identity.
            let address =
                crate::adapters::iroh::relay_only_address(&key_bytes(3).0, RELAY).unwrap();
            let lock = P2pConfigWriteLock::acquire(&f.config_path()).unwrap();
            let rev = if stamp_shift == 0 {
                grant.route_new.clone()
            } else {
                crate::adapters::peer_authority::p2p_reach::fresh_revision()
            };
            crate::adapters::peer_authority::p2p_reach::stage_paired_reach_locked(
                &f.reach_path(),
                "srv",
                &address,
                grant.route_stamp + stamp_shift,
                &rev,
                &lock,
            )
            .unwrap();
            drop(lock);
            let entry = std::fs::read(f.reach_path()).unwrap();
            f.journal.recover().unwrap();
            (f, entry)
        };
        let (f, _) = run(0);
        assert_eq!(
            state_of(&f, 1),
            GrantState::Committed,
            "control: its own write"
        );
        assert!(f.journal.is_paired("srv"));
        let (f, entry) = run(1_000);
        assert_eq!(
            state_of(&f, 1),
            GrantState::Cancelled,
            "an entry that merely looks like this grant's was taken for its write"
        );
        assert!(!f.journal.is_paired("srv"));
        assert_eq!(
            std::fs::read(f.reach_path()).unwrap(),
            entry,
            "left as it was"
        );
        assert!(
            crate::adapters::peer_authority::p2p_config::peer_dial_verdict_from_workspace(
                f.dir.path(),
                &peer(3)
            ) != crate::domain::services::peer_dial::PeerDialVerdict::Admit,
            "and nobody was admitted"
        );
    }

    /// Rewrite the ledger as the build before the route fence left it: a grant with no
    /// recorded route base, no recorded write and no capture time.
    fn as_an_earlier_build_left_it(f: &Fixture) {
        let text = std::fs::read_to_string(&f.journal.path).unwrap();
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
        }
        std::fs::write(&f.journal.path, ledger.to_string()).unwrap();
    }

    /// R3-262-03, the upgrade: a proven intent an earlier build recorded (it has no
    /// route base and no recorded write) is **completed** where nothing is saved for the
    /// alias (nothing to overwrite, so its proof is not discarded), and **ended**
    /// where any entry exists (nothing proves the entry is its own). Never inferred.
    #[test]
    fn an_earlier_builds_proven_intent_is_completed_only_where_nothing_is_saved() {
        let f = Fixture::new();
        f.journal
            .begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()))
            .unwrap();
        f.journal.stage_commit(&id(1)).unwrap();
        as_an_earlier_build_left_it(&f);
        let restarted = PairJournal::for_workspace(f.dir.path());
        restarted.recover().unwrap();
        assert_eq!(
            state_of(&f, 1),
            GrantState::Committed,
            "proven intent was discarded"
        );
        assert!(restarted.is_paired("srv"));
        // Where an entry exists for the alias, it is the operator's or another
        // ceremony's, and is never overwritten.
        let f = Fixture::new();
        crate::adapters::peer_authority::p2p_config::pin_peer_in_workspace_config(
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
        let ordinary =
            crate::adapters::iroh::relay_only_address(&key_bytes(3).0, "https://ticket.example/")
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
        f.journal.stage_commit(&id(1)).unwrap();
        as_an_earlier_build_left_it(&f);
        let entry = std::fs::read(f.reach_path()).unwrap();
        PairJournal::for_workspace(f.dir.path()).recover().unwrap();
        assert_eq!(state_of(&f, 1), GrantState::Cancelled);
        assert_eq!(std::fs::read(f.reach_path()).unwrap(), entry, "overwritten");
        assert!(!f.journal.is_paired("srv"));
    }

    /// R3-262-03: the empty-address import (a ticket naming no address clears what is
    /// filed under the alias) takes the roster lock like every other writer of a peer's
    /// route, so it cannot land between a promotion's fence and its write.
    #[test]
    fn the_empty_address_import_waits_for_the_roster_lock() {
        let f = Fixture::new();
        let guard = P2pConfigWriteLock::acquire(&f.config_path()).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (reach, config) = (f.reach_path(), f.config_path());
        let import = std::thread::spawn(move || {
            let outcome = crate::adapters::peer_authority::p2p_reach::clear_peer_reach(
                &reach, &config, "srv",
            );
            done_tx.send(()).unwrap();
            outcome
        });
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "the import ran inside the roster lock holder's critical section"
        );
        drop(guard);
        import.join().unwrap().unwrap();
    }

    #[test]
    fn a_workspace_that_never_paired_is_asked_nothing_and_creates_nothing() {
        let f = Fixture::new();
        assert!(!f.journal.is_paired("srv"));
        assert!(!f.journal.exists());
        assert!(!f.dir.path().join(".rustain").exists());
    }
}
