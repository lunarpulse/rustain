//! Durable pairing state (Story 26.2, ADR-26-2-01 §§3–5; owner decision 46=A).
//!
//! Two stores, both private files written with the roster's own atomic
//! temp-fsync-rename-fsync routine and never read by the strict roster loader:
//!
//! * [`PairJournal`], an **endpoint's** grants, committed pairing authority and revoke
//!   fences (`.rustain/p2p-pairing.json`). It is the one owner of pairing authority: the
//!   operator roster (`p2p.json`) is **never** written by a ceremony, by its promotion,
//!   its cancellation or its recovery. Every transition runs under the same
//!   `p2p.json.lock` as `peer add` / `peer revoke`, so a finalizer, a revoke and an
//!   operator pin are ordered by one serialization, and the journal's own absence is
//!   established by the read under that lock. A revoke resolves its target against the
//!   union of the two stores, records its fence durably, then removes the operator pin
//!   **and** the pairing's persisted route, all under the one lock.
//! * [`RegistrarStore`], the registrar's [`Registry`] (mint budget, ceremonies).
//!
//! # The probe-only pending state (RR-262-32)
//!
//! A grant moves `Pending` (before the local *yes*) → `Proving` (both signed votes
//! verified; a durable **probe-only** state with an expiry) → `Committing` →
//! `Committed`. `Committing` is reached only by [`PairJournal::promote`] on evidence
//! bound to the exact authority tuple (ceremony, generation, alias, peer, relay, route
//! revision). While a grant is `Proving` or `Committing` the peer's key is in no
//! authority set: message admission, the saved paired route, conversation eligibility and
//! the relay reader see nothing of it. The one reader of `Proving` is the probe path
//! ([`PairJournal::proving_peer`], [`PairJournal::proving_grant`]). Recovery ends an
//! expired `Proving` grant and any `Committing` grant that no evidence promoted, so a
//! crash anywhere in the window leaves no ordinary trust.
//!
//! # Route identity and the commit point (R1)
//!
//! A saved route is identified by an opaque revision allocated afresh for **every**
//! write (equal bytes included), and a clear leaves a revision-bearing tombstone. The
//! pairing allocates the revision `R` it proposes durably in its `Proving` record,
//! records `R` and the complete post-image as `Committing` **before** touching the
//! route, then writes route `R`, then the `Committed` marker, each an atomic replacement
//! followed by a directory sync. The marker is the commit point of the pairing's
//! authority, and it is usable only where marker, tuple and the entry carrying exactly `R`
//! (key and relay included) join in one lock-held [`Snapshot`] with no applicable fence,
//! conflict or held migration entry. A crash before the marker authorises nothing, and a
//! replay is idempotent across a second crash.
//!
//! # Durability is not visibility (R2)
//!
//! After any error at or after a rename the file is *durability-unknown*. Every
//! transition that consumes the state first reacquires the lock and takes a **barrier**
//! (a successful sync of the directory holding the ledger, the roster, the saved routes
//! and the migration record); if the barrier cannot be taken nothing is consumed,
//! activated or reported saved. Bytes that read back prove nothing about durability.
//!
//! An unreadable state file fails closed: nothing commits and nothing is
//! forgotten.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::adapters::peer_authority::migration::{self, MigrationState};
use crate::adapters::peer_authority::p2p_config::{
    P2pConfigWriteLock, load_workspace_p2p_config, pin_peer_locked, remove_peer_locked,
    sync_directory_of, write_config_atomically,
};
use crate::adapters::peer_authority::p2p_reach::{
    fresh_revision, legacy_entry_digest, load_workspace_p2p_reach, route_base_of,
};
use crate::domain::models::PeerId;
use crate::domain::models::{P2pConfigState, PeerReachState, PinnedKey};
use crate::domain::services::pairing::{
    AuthorityTuple, CeremonyId, ClockReading, Deadline, EndpointLedger, Fence, Grant, GrantState,
    Hex, LEDGER_FORMAT, LedgerRefusal, PreviousState, Proof, PublicKey, Registry, RoutePlan,
};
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
    /// The roster or another pairing names this alias or key differently (or a held
    /// pairing names it): nothing was written.
    #[error("{0}")]
    Conflict(String),
}

/// What a revoke found and did under the roster lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevokeOutcome {
    /// The target was resolved against the union of the operator roster and the pairing
    /// journal, the fence is durable, and both owners are removed.
    Removed {
        /// The alias that was resolved.
        alias: String,
        /// Its identity, when it had one.
        peer: Option<PeerId>,
        /// An operator roster pin was removed.
        operator_pin: bool,
        /// A pairing (committed or still in flight) was ended.
        pairing: bool,
    },
    /// An earlier revoke of the target fenced it and could not finish removing it; this one
    /// completed what was owed.
    Completed {
        /// The alias that was resolved.
        alias: String,
        /// Its identity, when it had one.
        peer: Option<PeerId>,
    },
    /// Nothing named the target at the moment of the fence.
    NothingRecorded,
    /// A source needed to resolve the target cannot be read, or the target names two
    /// different peers (an alias of one and the key of another): nothing was fenced or
    /// removed. The text says which.
    Refused(String),
}

/// Which store names an identity a revoke resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Operator,
    Pairing,
    Held,
    /// A fence an earlier revoke recorded and could not finish.
    Owed,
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
    /// The operator roster pins the grant's alias to the grant's key. That is the
    /// operator's own, independent owner: a pairing never writes it and its end never
    /// removes it.
    pub operator_pin: Known,
    /// The saved route for the alias is a paired route naming the grant's key.
    pub route: Known,
    /// A promoted grant, joined to the very route entry carrying its revision (when a relay
    /// was agreed), with no conflict, hold or owed revoke naming it: the one thing "paired"
    /// means.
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

/// The ledger, the roster, the saved routes and the migration record, read **together**
/// under the roster lock after the durability barrier, each with an explicit absent /
/// present / unreadable result.
#[derive(Debug, Clone)]
pub(crate) struct Snapshot {
    /// The pairing ledger.
    pub ledger: LedgerState,
    /// The roster.
    pub config: P2pConfigState,
    /// The saved routes.
    pub reach: PeerReachState,
    /// The migration to journal-owned authority.
    pub migration: MigrationState,
}

impl Snapshot {
    fn grants_ledger(&self) -> Option<&EndpointLedger> {
        match &self.ledger {
            LedgerState::Present(ledger) => Some(ledger),
            _ => None,
        }
    }

    /// Why this snapshot cannot be trusted to say a grant is absent: a file that exists
    /// and cannot be read (ledger, roster, saved routes or migration record). `None` when
    /// every file was read or is confirmed absent.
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
        if let MigrationState::Unreadable(reason) = &self.migration {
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

    /// Whether the pairing that is authority now with `peer` carries the operator's
    /// conversation consent (set at the words of exactly that pairing).
    pub fn talk_with(&self, peer: &PeerId) -> bool {
        self.promoted()
            .filter(|grant| grant.remote == peer.as_str())
            .max_by_key(|grant| grant.generation)
            .is_some_and(|grant| grant.talk)
    }

    /// Whether the conversation machinery has a reason to exist for a pairing: a promoted
    /// pairing with consent, or a pairing being proven or promoted right now that carries it
    /// (the transport that proof brings up composes conversation for it). Says nothing about
    /// any peer's rule.
    pub fn talk_in_progress_or_standing(
        &self,
        now: &crate::domain::services::pairing::ClockReading,
    ) -> bool {
        self.promoted().any(|grant| grant.talk)
            || self.grants_ledger().is_some_and(|ledger| {
                ledger.grants().any(|grant| {
                    grant.talk
                        && match grant.state {
                            GrantState::Proving => {
                                grant.expires.is_some_and(|deadline| deadline.is_live(now))
                            }
                            GrantState::Committing => true,
                            _ => false,
                        }
                })
            })
    }

    /// Every promoted grant that is pairing authority now (see [`Snapshot::joined`]).
    pub fn promoted(&self) -> impl Iterator<Item = &Grant> {
        self.grants_ledger()
            .into_iter()
            .flat_map(EndpointLedger::committed)
            .filter(|grant| self.joined(grant))
    }

    /// Whether `alias` is a pairing that is authority now.
    pub fn alias_is_paired(&self, alias: &str) -> bool {
        self.promoted().any(|grant| grant.alias == alias)
    }

    /// The aliases of every promoted pairing joined now.
    pub fn promoted_aliases(&self) -> BTreeSet<String> {
        self.promoted().map(|grant| grant.alias.clone()).collect()
    }

    /// The promoted pairing with `peer`, as `(alias, generation)` (the decision itself is
    /// [`super::paired_with`], which asks the union).
    #[cfg(test)]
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
            Ok(text) => parse_ledger(&text).map_err(JournalError::Unreadable),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(EndpointLedger::fresh())
            }
            Err(error) => Err(JournalError::Unreadable(error.to_string())),
        }
    }

    /// The ledger as it is now, for the migration (which applies it under the lock).
    pub(super) fn load_ledger(&self) -> Result<EndpointLedger, JournalError> {
        self.load()
    }

    /// The ledger file as one read finds it, without any hook.
    pub(super) fn read_ledger(&self) -> LedgerState {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => match parse_ledger(&text) {
                Ok(ledger) => LedgerState::Present(ledger),
                Err(reason) => LedgerState::Unreadable(reason),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => LedgerState::Absent,
            Err(error) => LedgerState::Unreadable(error.to_string()),
        }
    }

    /// The roster's path.
    pub(super) fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// The durability barrier (R2): a **successful** sync of the directory that holds
    /// the ledger, the roster, the saved routes and the migration record. Taken under the
    /// roster lock before any transition consumes state, whatever the bytes read back
    /// say: a rename whose directory sync failed is visible to every reader and durable to
    /// none. When it cannot be taken the caller stops and reports uncertainty; it never
    /// infers durability from readable bytes, and the next attempt retries the real sync.
    pub(super) fn barrier(&self) -> Result<(), JournalError> {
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

    /// Read the ledger, the roster, the saved routes and the migration record as one
    /// snapshot, under the roster lock the caller holds and **after** the durability
    /// barrier.
    pub(crate) fn snapshot_locked(
        &self,
        lock: &P2pConfigWriteLock,
    ) -> Result<Snapshot, JournalError> {
        self.barrier()?;
        Ok(self.read_locked(lock))
    }

    /// The same reads **without** the barrier: what is visible, not what is known
    /// durable. Only the accessor's fail-closed path asks for it, to tell whether a
    /// pairing claims a peer at all when the barrier could not be taken; nothing may be
    /// admitted, consumed or reported saved on it.
    pub(crate) fn read_locked(&self, _lock: &P2pConfigWriteLock) -> Snapshot {
        #[cfg(test)]
        crate::adapters::peer_authority::trace::note_join(&self.config_path);
        Snapshot {
            ledger: self.read_ledger(),
            config: load_workspace_p2p_config(&self.config_path),
            reach: load_workspace_p2p_reach(&self.reach_path),
            migration: migration::load(&migration::path_for(&self.config_path)),
        }
    }

    /// One authority decision's read (R8a), under the roster lock the caller holds: the
    /// files together, the ledger's absence established **by that read** (never by a
    /// check before the lock), and the durability barrier confirmed whenever a ledger or
    /// a migration record is visible (a rename whose directory sync failed is visible to
    /// every reader and durable to none). Where the barrier fails, what was readable comes
    /// back with the error: it can speak only for a peer no pairing or migration claims.
    ///
    /// # Errors
    ///
    /// The barrier could not be taken.
    pub(crate) fn decide_locked(
        &self,
        lock: &P2pConfigWriteLock,
    ) -> Result<Snapshot, (JournalError, Box<Snapshot>)> {
        let snapshot = self.read_locked(lock);
        // Nothing durable to confirm only when no authority file exists at all: a roster or
        // a route store whose rename's directory sync failed is as visible-but-undurable as
        // a ledger's, and a decision on it must not speak for it.
        if matches!(snapshot.ledger, LedgerState::Absent)
            && matches!(snapshot.migration, MigrationState::Absent)
            && matches!(snapshot.config, P2pConfigState::Absent)
            && matches!(snapshot.reach, PeerReachState::Absent)
        {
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

    /// One serialized transition: lock, the migration to journal-owned authority when it
    /// is owed, barrier, load, recover, apply `step`, persist if anything changed.
    fn transact<R>(
        &self,
        step: impl FnOnce(&mut EndpointLedger) -> Result<R, JournalError>,
    ) -> Result<R, JournalError> {
        let lock = P2pConfigWriteLock::acquire(&self.config_path).map_err(JournalError::Write)?;
        migration::ensure_applied(self, &lock)?;
        // A transition that consumes state (recovery, a cancel, a join, a no-change path)
        // first settles whatever an earlier failed write left unconfirmed.
        self.barrier()?;
        let mut ledger = self.load()?;
        let before = ledger.clone();
        self.recover_locked(&mut ledger, &lock)?;
        let result = step(&mut ledger);
        if ledger != before {
            self.save(&ledger)?;
        }
        result
    }

    pub(super) fn save(&self, ledger: &EndpointLedger) -> Result<(), JournalError> {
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

    /// Interrupted revokes first, then interrupted promotions.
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
            self.stage_authority(ledger, &grant, lock)?;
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
            self.retire(&fence, lock, |_, _| false)?;
            ledger.revoke_done(fence.generation);
            self.save(ledger)?;
        }
        Ok(())
    }

    /// Retire what a revoke covers, in every owner: the operator pins it names (the pin
    /// first, so the route is inert the moment trust is gone), the held migration entries
    /// it names, and then the route the pairing persisted for each of those aliases and
    /// for the key. `spare(alias, key)` names a pin that stays (only the migration of an
    /// earlier build's owed fence spares one: the operator who independently owned it).
    pub(super) fn retire(
        &self,
        fence: &Fence,
        lock: &P2pConfigWriteLock,
        spare: impl Fn(&str, &str) -> bool,
    ) -> Result<(), JournalError> {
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
        // The routes a revoke clears are the ones it names: those under the alias it was given
        // and those naming the key it was given. A pin it removes by key does not make the
        // route of another pairing under the same alias its own.
        let mut aliases: Vec<String> = Vec::new();
        for peer in &covered {
            let kept = peer
                .pinned_identity()
                .is_some_and(|identity| spare(&peer.id, identity.as_str()));
            if !kept {
                remove_peer_locked(&self.config_path, &peer.id, lock)
                    .map_err(JournalError::Write)?;
            }
        }
        // The migration's held entries this revoke names are resolved: both owners are gone.
        migration::release_held(
            &self.config_path,
            |held| {
                fence.alias.as_deref() == Some(held.alias.as_str())
                    || fence.peer.as_deref() == Some(held.peer.as_str())
            },
            lock,
        )?;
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

    /// Clear the paired routes saved for `aliases` or naming `peer`, under the roster lock the
    /// caller holds (the migration's owed revokes).
    pub(super) fn clear_routes(
        &self,
        aliases: &[String],
        peer: Option<&PeerId>,
        lock: &P2pConfigWriteLock,
    ) -> Result<(), JournalError> {
        crate::adapters::peer_authority::p2p_reach::clear_paired_reach_locked(
            &self.reach_path,
            aliases,
            peer,
            lock,
        )
        .map_err(JournalError::Write)
    }

    /// Why this identity (`alias`, the key of `remote`) cannot become pairing authority
    /// for `ceremony` now: the operator roster pins that alias to another key or that key
    /// under another alias, another pairing's authority names either differently, or a
    /// held migration entry names either. `None` when no source does (the same alias and
    /// key in the roster is two independent owners, not a conflict).
    fn collision(
        &self,
        ledger: &EndpointLedger,
        ceremony: &CeremonyId,
        alias: &str,
        remote: &str,
    ) -> Result<Option<String>, JournalError> {
        if let Some(reason) =
            identity_collision(&self.config_path, ledger, Some(ceremony), alias, remote)?
        {
            return Ok(Some(reason));
        }
        Ok(None)
    }

    /// Make an accepted grant pairing authority (idempotent), or end it if a source now
    /// refuses it. The route goes first and is inert without the marker; the marker, the
    /// step that makes it authority, is last: whatever is interrupted before it leaves
    /// nobody admitted, and a grant is `Committed` only when the route **and** the marker
    /// that follows it are persisted. The next recovery repeats each idempotently. An I/O
    /// failure leaves it `Committing` for the next recovery. The roster is not written.
    fn stage_authority(
        &self,
        ledger: &mut EndpointLedger,
        grant: &Grant,
        lock: &P2pConfigWriteLock,
    ) -> Result<(), JournalError> {
        if self
            .collision(ledger, &grant.ceremony, &grant.alias, &grant.remote)?
            .is_some()
        {
            // The sources disagree about this alias or key, and a conflict never heals by
            // itself: the ceremony ends and nothing is written.
            ledger.cancel(&grant.ceremony);
            return Ok(());
        }
        // A predecessor's intent is given its revision and base first, durably; a record
        // that cannot be migrated ends here with nothing written.
        let Some(grant) = self.settle_route_intent(ledger, grant)? else {
            return Ok(());
        };
        match self.recovery_step(&grant)? {
            RouteStep::Write => self.stage_route(&grant, lock)?,
            // This grant's own earlier write, recognized by its revision.
            RouteStep::Owned => {}
            // The saved route is neither the identity proving began on nor this grant's
            // own write: another writer changed it, so this ceremony does not overwrite
            // it. The grant ends; nothing was written.
            RouteStep::Foreign => {
                ledger.cancel(&grant.ceremony);
                return Ok(());
            }
        }
        ledger.finish_commit(&grant.ceremony);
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
        self.transact(|ledger| {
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
    #[cfg(test)]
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
        self.transact(|ledger| {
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
            // The union decides: the roster, another pairing and a held migration entry
            // must not name this alias or key differently. Nothing is pinned or staged
            // either way, and a conflict ends the grant (it never heals).
            if self
                .collision(ledger, ceremony, &grant.alias, &grant.remote)?
                .is_some()
            {
                ledger.cancel(ceremony);
                return Ok(None);
            }
            Ok(Some(grant))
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
        let Some((grant, deadline)) = ledger
            .proving_grant(ceremony, &now)
            .and_then(|grant| grant.expires.map(|deadline| (grant.clone(), deadline)))
        else {
            return Ok(None);
        };
        // A proof is eligible only while the union still lets its identity be decided: an
        // alias or key the operator roster (or another pairing, or a held migration entry)
        // now names differently is a conflict that ends no probe by itself, so it refuses
        // here, as the ceremony's own start does.
        if let Some(why) = identity_collision(
            &self.config_path,
            &ledger,
            Some(&grant.ceremony),
            &grant.alias,
            &grant.remote,
        )? {
            return Err(JournalError::Conflict(why));
        }
        Ok(Some((grant, deadline)))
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
        self.transact(|ledger| {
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
        self.transact(|ledger| {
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
                    operator_pin: snapshot.pinned(&grant.alias, &grant.remote),
                    route: snapshot.route_names(grant),
                    joined: stands,
                    unknown: None,
                }
            }
            Err(error) => Saved {
                state: None,
                operator_pin: Known::Unknown,
                route: Known::Unknown,
                joined: false,
                unknown: Some(error.to_string()),
            },
        }
    }

    /// Complete interrupted revokes, end what expired or was never proven, and finish
    /// proven promotions. Runs at startup and before any other transition.
    pub fn recover(&self) -> Result<(), JournalError> {
        self.transact(|_| Ok(()))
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
                    "{alias}: this machine's roster still pins that peer; the pin stays your own \
                     ordinary pin, and `rustain peer revoke {alias}` removes it"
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

    /// Record the operator's conversation consent on the pending grant of `ceremony`, durably,
    /// before the local yes is sent. `Ok(false)`: the grant is not pending (nothing recorded).
    pub fn consent_talk(&self, ceremony: &CeremonyId) -> Result<bool, JournalError> {
        self.transact(|ledger| Ok(ledger.consent_talk(ceremony)))
    }

    /// End a live grant. Never removes an existing pin, a committed pairing or a route.
    pub fn cancel(&self, ceremony: &CeremonyId) -> Result<(), JournalError> {
        self.transact(|ledger| {
            ledger.cancel(ceremony);
            Ok(())
        })
    }

    /// The operator's own pin, under the roster lock, **after** every owed revoke is
    /// settled (an owed revoke removes by alias and key: one still owed when an operator
    /// re-admits the same peer would otherwise erase that later decision at its next
    /// recovery) and after the union is checked: an alias that a pairing or a held
    /// migration entry names as another key, or a key it names under another alias, is
    /// refused. The same alias and key as a pairing's is accepted: two independent owners.
    ///
    /// # Errors
    ///
    /// The state cannot be read or confirmed durable, a source names the alias or key
    /// differently, or the roster refuses the pin. Nothing was written.
    pub fn pin_operator(&self, alias: &str, key: &PinnedKey) -> Result<(), JournalError> {
        let identity = key.peer_id().map_err(|error| {
            JournalError::Unreadable(format!("invalid offered transport key: {error}"))
        })?;
        if alias.trim().is_empty() {
            return Err(JournalError::Write(
                "transport peer alias must not be empty or whitespace".to_owned(),
            ));
        }
        let lock = P2pConfigWriteLock::acquire(&self.config_path).map_err(JournalError::Write)?;
        migration::ensure_applied(self, &lock)?;
        let ledger = if self.path.exists() {
            // A manual pin consumes the owed revokes the ledger records: it reads them only
            // after the barrier (an explicit revoke, by contrast, never waits for one).
            self.barrier()?;
            let mut ledger = self.load()?;
            self.settle_revokes(&mut ledger, &lock)?;
            ledger
        } else {
            EndpointLedger::fresh()
        };
        if let Some(reason) =
            identity_collision(&self.config_path, &ledger, None, alias, identity.as_str())?
        {
            return Err(JournalError::Conflict(reason));
        }
        pin_peer_locked(&self.config_path, alias, key, &lock).map_err(JournalError::Write)
    }

    /// The whole revoke of `target` (an alias or a peer identity) under one roster lock,
    /// resolved against the **union** of the operator roster and the pairing journal as
    /// they are under that lock: the fence is durable before anything is removed (so no
    /// recorded grant can become authority afterwards, a first ceremony racing this
    /// revoke included), then the operator pin, the held migration entries and the
    /// pairing's persisted route go together and the removal is marked done. A crash
    /// anywhere leaves the removal owed and the fence in place; the next transition
    /// completes it before any finalizer. A source that cannot be read, or a target that
    /// names two peers, refuses without writing.
    pub fn revoke(&self, target: &str) -> Result<RevokeOutcome, JournalError> {
        // A directory nobody ever wrote has nothing to revoke (every writer creates it before
        // it takes the lock, so this precedes every mutation) and creates nothing.
        if !self.config_path.parent().is_some_and(Path::exists) {
            return Ok(RevokeOutcome::NothingRecorded);
        }
        let lock = P2pConfigWriteLock::acquire(&self.config_path).map_err(JournalError::Write)?;
        migration::ensure_applied(self, &lock)?;
        // Read without the barrier: a revoke never waits for the barrier it exists to
        // bypass, and its own fence write ends in the directory sync that makes every
        // earlier rename of the directory durable with it. When that sync keeps failing the
        // revoke fails at its own write, and reports it.
        let snapshot = self.read_locked(&lock);
        if let LedgerState::Unreadable(reason) = &snapshot.ledger {
            return Ok(RevokeOutcome::Refused(format!(
                "the pairing journal cannot be read ({reason})"
            )));
        }
        if let P2pConfigState::Malformed { reason } = &snapshot.config {
            return Ok(RevokeOutcome::Refused(format!(
                "the operator roster cannot be read ({reason})"
            )));
        }
        if let MigrationState::Unreadable(reason) = &snapshot.migration {
            return Ok(RevokeOutcome::Refused(format!(
                "the migration record cannot be read ({reason})"
            )));
        }
        let mut ledger = self.load()?;
        // Every identity the target names, whichever source names it: the roster's entries
        // (pinned or not), the pairings, the migration's held entries and the removals an
        // earlier revoke still owes.
        let mut named: Vec<(String, Option<String>, Source)> = Vec::new();
        if let P2pConfigState::Present(peers) = &snapshot.config {
            for peer in peers {
                named.push((
                    peer.id.clone(),
                    peer.pinned_identity().map(|id| id.as_str().to_owned()),
                    Source::Operator,
                ));
            }
        }
        for grant in ledger.grants().filter(|g| g.state != GrantState::Cancelled) {
            named.push((
                grant.alias.clone(),
                Some(grant.remote.clone()),
                Source::Pairing,
            ));
        }
        for held in snapshot.migration.held() {
            named.push((held.alias.clone(), Some(held.peer.clone()), Source::Held));
        }
        for fence in ledger.revoking() {
            named.push((
                fence.alias.clone().unwrap_or_default(),
                fence.peer.clone(),
                Source::Owed,
            ));
        }
        let hits: Vec<&(String, Option<String>, Source)> = named
            .iter()
            .filter(|(alias, key, _)| alias == target || key.as_deref() == Some(target))
            .collect();
        let Some(first) = hits
            .iter()
            .find(|hit| hit.2 == Source::Operator)
            .or_else(|| hits.iter().find(|hit| hit.2 != Source::Owed))
            .or_else(|| hits.first())
        else {
            // "Nothing is recorded" is a claim about the durable state: what this read saw
            // may be an earlier revoke's last rename (its completion marker included) whose
            // directory sync failed, so it is said only after a barrier.
            self.barrier()?;
            return Ok(RevokeOutcome::NothingRecorded);
        };
        let by_alias = hits.iter().any(|hit| hit.0 == target);
        let by_key = hits.iter().any(|hit| hit.1.as_deref() == Some(target));
        if by_alias
            && by_key
            && hits
                .iter()
                .any(|hit| (hit.0 == target) != (hit.1.as_deref() == Some(target)))
        {
            return Ok(RevokeOutcome::Refused(format!(
                "{target:?} is the alias of one peer and the key of another, so which is meant \
                 cannot be told; revoke by the other form (alias or full key) of the one you mean"
            )));
        }
        // An alias that names two different identities (two keys, or a key and none, across
        // the operator roster, the pairings and the held entries) is refused before anything
        // is written: the operator names the one meant by its full key. The same alias and key
        // in two owners is one identity, and goes whole.
        let mut identities: Vec<&Option<String>> = hits
            .iter()
            .filter(|hit| hit.0 == target && hit.2 != Source::Owed)
            .map(|hit| &hit.1)
            .collect();
        identities.sort();
        identities.dedup();
        if identities.len() > 1 {
            return Ok(RevokeOutcome::Refused(format!(
                "{target:?} names more than one peer ({}); revoke the one you mean by its full \
                 key",
                identities
                    .iter()
                    .map(|key| key.as_deref().unwrap_or("an entry with no pinned key"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        let alias = if first.0.is_empty() {
            target.to_owned()
        } else {
            first.0.clone()
        };
        let peer = first.1.as_deref().and_then(|key| PeerId::parse(key).ok());
        let operator_pin = hits.iter().any(|hit| hit.2 == Source::Operator);
        let pairing = hits.iter().any(|hit| hit.2 == Source::Pairing);
        if hits.iter().all(|hit| hit.2 == Source::Owed) {
            // A retry: what an earlier revoke fenced and could not finish. No new fence;
            // the owed removals are settled.
            self.settle_revokes(&mut ledger, &lock)?;
            return Ok(RevokeOutcome::Completed { alias, peer });
        }
        // The fence names what the target named, and nothing else: an alias covers every
        // identity under it, a key covers that one key under whatever alias.
        if by_alias {
            ledger.revoke(Some(target), None);
        } else {
            ledger.revoke(None, Some(target));
        }
        if matches!(snapshot.ledger, LedgerState::Absent)
            && matches!(snapshot.migration, MigrationState::Absent)
        {
            // No pairing state was ever written, so there is no ceremony to fence (under
            // this lock none can be in flight, and one that begins later is a new
            // decision): the operator's removal is a roster write, and nothing is created
            // for a workspace that never paired, nor is the route store consulted.
            let doomed: Vec<&str> = hits
                .iter()
                .filter(|hit| hit.2 == Source::Operator)
                .map(|hit| hit.0.as_str())
                .collect();
            for alias in doomed {
                remove_peer_locked(&self.config_path, alias, &lock).map_err(JournalError::Write)?;
            }
            // The removal is reported only once its rename is durable.
            self.barrier()?;
        } else {
            // Durable first: the fence precedes every removal, and is written under this
            // lock, so a ceremony cannot slip in between.
            self.save(&ledger)?;
            self.settle_revokes(&mut ledger, &lock)?;
        }
        Ok(RevokeOutcome::Removed {
            alias,
            peer,
            operator_pin,
            pairing,
        })
    }

    /// One grant, for status.
    pub fn grant(&self, ceremony: &CeremonyId) -> Result<Option<Grant>, JournalError> {
        Ok(self.load()?.grant(ceremony).cloned())
    }
}

/// Parse the ledger file's text, refusing a format a newer build wrote.
fn parse_ledger(text: &str) -> Result<EndpointLedger, String> {
    let ledger: EndpointLedger = serde_json::from_str(text).map_err(|error| error.to_string())?;
    if ledger.format() > LEDGER_FORMAT {
        return Err(format!(
            "the pairing journal is format {} and this build reads up to {LEDGER_FORMAT}: a \
             newer build wrote it, and nothing is authorised from it",
            ledger.format()
        ));
    }
    Ok(ledger)
}

/// Whether an `(alias, key)` identity is named differently by another source: the
/// operator roster, another pairing's committed authority (a different ceremony), or a
/// held migration entry. Identical alias and key in another source is not a collision.
fn identity_collision(
    config_path: &Path,
    ledger: &EndpointLedger,
    ceremony: Option<&CeremonyId>,
    alias: &str,
    remote: &str,
) -> Result<Option<String>, JournalError> {
    match load_workspace_p2p_config(config_path) {
        P2pConfigState::Malformed { reason } => return Err(JournalError::Unreadable(reason)),
        P2pConfigState::Absent => {}
        P2pConfigState::Present(peers) => {
            for peer in &peers {
                let Some(identity) = peer.pinned_identity() else {
                    continue;
                };
                if (peer.id == alias) != (identity.as_str() == remote) {
                    return Ok(Some(format!(
                        "the operator roster pins {:?} to {identity}: {alias:?} and {remote} \
                         would name two peers across sources",
                        peer.id
                    )));
                }
            }
        }
    }
    for other in ledger.committed() {
        if Some(&other.ceremony) != ceremony && (other.alias == alias) != (other.remote == remote) {
            return Ok(Some(format!(
                "a pairing already names {:?} as {}: {alias:?} and {remote} would name two \
                 peers across sources",
                other.alias, other.remote
            )));
        }
    }
    match migration::load(&migration::path_for(config_path)) {
        MigrationState::Unreadable(reason) => return Err(JournalError::Unreadable(reason)),
        state => {
            if let Some(held) = state.held_naming(Some(alias), Some(remote)) {
                return Ok(Some(format!(
                    "an earlier pairing of {:?} is held for your decision ({}); \
                     `rustain peer revoke {}` resolves it first",
                    held.alias, held.reason, held.alias
                )));
            }
        }
    }
    Ok(None)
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
#[path = "migration_apply_tests.rs"]
mod migration_apply_tests;

#[cfg(all(test, feature = "p2p"))]
#[path = "pair_journal_round4_tests.rs"]
mod round4_tests;

#[cfg(all(test, feature = "p2p"))]
#[path = "peer_authority_round6_tests.rs"]
mod round6_tests;

#[cfg(all(test, feature = "p2p"))]
#[path = "peer_authority_round8_tests.rs"]
pub(crate) mod round8_tests;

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

    use base64::Engine as _;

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

        /// The aliases the **operator roster** pins (a pairing never writes it).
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

        /// The aliases that are authority now: the operator's pins and the pairings that
        /// are joined, one confirmed snapshot (the union).
        fn authorised_aliases(&self) -> Vec<String> {
            let Ok(snapshot) = self.journal.snapshot() else {
                return Vec::new();
            };
            let mut aliases: Vec<String> = snapshot.promoted_aliases().into_iter().collect();
            if let P2pConfigState::Present(peers) = &snapshot.config {
                aliases.extend(
                    peers
                        .iter()
                        .filter(|peer| peer.pinned_identity().is_some())
                        .map(|peer| peer.id.clone()),
                );
            }
            aliases.sort();
            aliases.dedup();
            aliases
        }

        /// An owed revoke, as a crash between the fence and the removal leaves it.
        fn owe_revoke(&self, alias: &str, seed: u8) {
            let mut ledger = self.journal.load().unwrap();
            ledger.revoke(Some(alias), Some(peer_of(seed).as_str()));
            self.journal.save(&ledger).unwrap();
        }
    }

    #[test]
    fn a_pending_grant_is_authority_only_when_committed_and_never_writes_the_roster() {
        let ws = Workspace::new();
        ws.journal
            .begin_pending(id(1), "srv", key_bytes(3))
            .unwrap();
        assert!(ws.authorised_aliases().is_empty(), "pending is not trust");
        assert_eq!(ws.journal.commit(&id(1)).unwrap(), GrantState::Committed);
        assert_eq!(ws.authorised_aliases(), ["srv"]);
        assert!(
            ws.pinned_aliases().is_empty() && !ws.config().exists(),
            "the pairing is the journal's: the operator roster was never written"
        );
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

    /// Crash after the durable intent, before the marker: the next start finishes it.
    #[test]
    fn an_interrupted_commit_is_completed_exactly_once_on_recovery() {
        let ws = Workspace::new();
        ws.journal
            .begin_pending(id(1), "srv", key_bytes(3))
            .unwrap();
        ws.journal.stage_commit(&id(1)).unwrap();
        assert!(
            ws.authorised_aliases().is_empty(),
            "the crash left no authority"
        );
        let restarted = ws.restarted();
        restarted.recover().unwrap();
        assert_eq!(ws.authorised_aliases(), ["srv"]);
        assert_eq!(
            restarted.grant(&id(1)).unwrap().unwrap().state,
            GrantState::Committed
        );
        restarted.recover().unwrap();
        assert_eq!(ws.authorised_aliases(), ["srv"], "idempotent");
        assert!(ws.pinned_aliases().is_empty(), "the roster is not written");
    }

    /// AC8 `revoke_precedes_late_finalizer` (component form): the revoke names an
    /// alias or key that has no authority yet; after a restart the old commit gets
    /// nothing. Protects RR-262-4 (stale regrant).
    #[test]
    fn a_revoke_of_a_staged_but_unauthorised_alias_beats_the_late_finalizer() {
        let identity = PeerId::from_public_key(&key_bytes(3).0)
            .unwrap()
            .as_str()
            .to_owned();
        for target in ["srv", identity.as_str()] {
            let ws = Workspace::new();
            ws.journal
                .begin_pending(id(1), "srv", key_bytes(3))
                .unwrap();
            assert!(matches!(
                ws.journal.revoke(target),
                Ok(RevokeOutcome::Removed {
                    operator_pin: false,
                    pairing: true,
                    ..
                })
            ));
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
            assert!(ws.authorised_aliases().is_empty(), "no pin and no route");
            // A ceremony that begins after the revoke is fresh and may commit.
            ws.restarted()
                .begin_pending(id(2), "srv", key_bytes(3))
                .unwrap();
            assert_eq!(
                ws.restarted().commit(&id(2)).unwrap(),
                GrantState::Committed
            );
        }
    }

    /// Crash between the fence and the removal: the fence already refuses the pin (an owed
    /// removal is unknown, never admitted), recovery removes it before anything else, and
    /// an unrelated pin survives. Protects RR-262-4.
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
        ws.owe_revoke("srv", 3);
        // Crash here: the pin is still in the roster, the removal is owed, and it admits
        // nobody meanwhile.
        assert_eq!(ws.pinned_aliases(), ["keep", "srv"]);
        assert!(matches!(
            crate::adapters::peer_authority::standing(ws.dir.path(), &peer_of(3)),
            crate::adapters::peer_authority::Standing::Unknown(_)
        ));
        assert!(
            crate::adapters::peer_authority::admission(ws.dir.path(), &peer_of(4))
                == crate::domain::services::peer_dial::PeerDialVerdict::Admit,
            "an unrelated pin is decided on its own"
        );
        let restarted = ws.restarted();
        // The first thing a restarted process does for another ceremony recovers.
        restarted.stage_commit(&id(2)).unwrap();
        assert_eq!(ws.pinned_aliases(), ["keep"], "the revoke completed first");
        restarted.recover().unwrap();
        assert_eq!(ws.authorised_aliases(), ["keep", "new"]);
        assert_eq!(
            ws.pinned_aliases(),
            ["keep"],
            "the pairing is not a roster pin"
        );
        assert!(restarted.commit(&id(1)).is_err());
    }

    /// Aborting an attempt keeps an independent pre-existing pin and a committed pairing;
    /// only an explicit revoke removes them, both.
    #[test]
    fn aborting_keeps_both_owners_and_only_revoke_removes_them() {
        let ws = Workspace::new();
        pin_peer_in_workspace_config(&ws.config(), "srv", &pinned(3)).unwrap();
        ws.journal
            .begin_pending(id(1), "srv", key_bytes(3))
            .unwrap();
        ws.journal.cancel(&id(1)).unwrap();
        assert_eq!(ws.pinned_aliases(), ["srv"]);
        // The same alias and key in both owners is two independent owners.
        ws.journal
            .begin_pending(id(2), "srv", key_bytes(3))
            .unwrap();
        assert_eq!(ws.journal.commit(&id(2)).unwrap(), GrantState::Committed);
        assert!(ws.journal.is_paired("srv"));
        // A later ceremony that is abandoned retires nothing of either owner.
        ws.journal
            .begin_pending(id(3), "srv", key_bytes(3))
            .unwrap();
        ws.journal.cancel(&id(3)).unwrap();
        assert!(ws.journal.is_paired("srv") && ws.pinned_aliases() == ["srv"]);
        assert!(matches!(
            ws.journal.revoke("srv"),
            Ok(RevokeOutcome::Removed {
                operator_pin: true,
                pairing: true,
                ..
            })
        ));
        assert!(ws.pinned_aliases().is_empty() && !ws.journal.is_paired("srv"));
        assert!(ws.authorised_aliases().is_empty());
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
        // The same key under another alias is refused the same way.
        pin_peer_in_workspace_config(&ws.config(), "other", &pinned(5)).unwrap();
        ws.journal
            .begin_pending(id(2), "srv-2", key_bytes(5))
            .unwrap();
        assert_eq!(ws.journal.commit(&id(2)).unwrap(), GrantState::Cancelled);
        assert!(!ws.journal.is_paired("srv-2"));
        let identity = PeerId::from_public_key(&key_bytes(9).0).unwrap();
        let on_file = match load_workspace_p2p_config(&ws.config()) {
            P2pConfigState::Present(peers) => peers
                .iter()
                .find(|peer| peer.id == "srv")
                .and_then(|peer| peer.pinned_identity()),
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
        ws.owe_revoke("srv", 3);
        crate::adapters::peer_authority::p2p_config::remove_peer_from_workspace_config(
            &ws.config(),
            "srv",
        )
        .unwrap();
        // Crash here: the pin is gone, the revoke is still owed.
        ws.restarted().pin_operator("srv", &pinned(3)).unwrap();
        ws.restarted().recover().unwrap();
        assert_eq!(
            ws.pinned_aliases(),
            ["srv"],
            "the older revoke erased the operator's later pin"
        );
    }

    /// Off check: a workspace that never paired is untouched by a revoke: the journal's
    /// absence is established under the lock, and nothing is created.
    #[test]
    fn a_revoke_in_a_workspace_that_never_paired_creates_nothing() {
        let ws = Workspace::new();
        assert_eq!(ws.journal.revoke("srv"), Ok(RevokeOutcome::NothingRecorded));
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
            ws.journal.revoke("srv"),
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
        crate::adapters::peer_authority::admission(ws.dir.path(), &peer_of(seed))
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
            ws.authorised_aliases(),
            ["srv"],
            "control: the exact evidence promotes"
        );
        assert!(ws.journal.is_paired("srv") && ws.pinned_aliases().is_empty());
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

    /// RR-262-37: "paired" is the promoted grant **joined** to its own exact saved route
    /// (when a relay was agreed), with no source naming its alias or key differently. An
    /// operator pin that names the alias with another key (or the key under another
    /// alias) is a conflict: it fails closed for exactly those identities until it is
    /// gone, and the pairing stands again then.
    #[test]
    fn a_promoted_grant_is_paired_only_while_no_source_names_its_alias_or_key_differently() {
        let ws = Workspace::new();
        routed(&ws, 1, "srv", 3);
        ws.journal.commit(&id(1)).unwrap();
        assert!(ws.journal.is_paired("srv") && ws.journal.any_paired());
        let (alias, _generation) = ws.journal.paired_with(&peer_of(3)).expect("paired");
        assert_eq!(alias, "srv");
        // The operator pins the alias with another key: the owners disagree.
        pin_peer_in_workspace_config(&ws.config(), "srv", &pinned(9)).unwrap();
        assert!(
            !ws.journal.is_paired("srv")
                && !ws.journal.any_paired()
                && ws.journal.paired_with(&peer_of(3)).is_none()
                && ws.journal.paired_with(&peer_of(9)).is_none(),
            "a conflicting pin inherits nothing and the pairing grants nothing"
        );
        for seed in [3, 9] {
            assert!(
                matches!(
                    crate::adapters::peer_authority::standing(ws.dir.path(), &peer_of(seed)),
                    crate::adapters::peer_authority::Standing::Unknown(_)
                ),
                "both sources fail closed for the identities they name (seed {seed})"
            );
        }
        // Control: removing the conflicting pin restores the pairing and nothing else.
        crate::adapters::peer_authority::p2p_config::remove_peer_from_workspace_config(
            &ws.config(),
            "srv",
        )
        .unwrap();
        assert!(ws.journal.is_paired("srv"));
        assert!(ordinarily_admitted(&ws, 3) && !ordinarily_admitted(&ws, 9));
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
        assert!(
            ws.authorised_aliases().is_empty(),
            "crashed before the marker"
        );
        assert!(
            !ws.restarted().any_paired(),
            "control: asked without recovering, nothing is paired yet"
        );
        assert!(
            ws.restarted().recover_at_start(),
            "recovery came first, so the promotion is finished"
        );
        assert_eq!(ws.authorised_aliases(), ["srv"]);
    }
}

/// Story 26.2 slice 4: a confirmed pairing stages its peer-scoped route **with** its
/// pin, and the two are the only thing "paired" means.
#[cfg(all(test, feature = "p2p"))]
mod route_tests {
    use base64::Engine as _;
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

    /// The operator's pin of the key seeded `seed`.
    fn pin_of(seed: u8) -> PinnedKey {
        let x = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key_bytes(seed).0);
        PinnedKey::parse("EdDSA", x, None).unwrap()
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
    fn a_confirmed_pairing_persists_a_relay_only_route_and_writes_no_roster_pin() {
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
        assert!(
            !f.config_path().exists(),
            "the operator roster is not the pairing's: it was never written"
        );
    }

    #[test]
    fn a_pairing_that_names_no_relay_stages_no_route_and_is_still_authority() {
        let f = Fixture::new();
        f.journal.begin_pending(id(1), "srv", key_bytes(3)).unwrap();
        assert_eq!(f.journal.commit(&id(1)).unwrap(), GrantState::Committed);
        assert!(!f.reach_path().exists(), "no route, no reach file");
        assert!(!f.dialable(3, &RelaySet::empty()));
        assert!(
            crate::adapters::peer_authority::admission(f.dir.path(), &peer(3))
                == crate::domain::services::peer_dial::PeerDialVerdict::Admit
        );
    }

    /// RR-262-7: the route lands before the marker can, so a route that cannot be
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

    /// SEC-B-02: the route is staged before the marker can be written. A route that
    /// cannot be written leaves nobody admitted, not an admitted peer with an unfinished
    /// pairing.
    #[test]
    fn a_route_that_cannot_be_staged_leaves_nobody_admitted() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.reach_path().parent().unwrap()).unwrap();
        std::fs::write(f.reach_path(), "not json").unwrap();
        f.journal
            .begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()))
            .unwrap();
        assert!(f.journal.commit(&id(1)).is_err());
        assert!(
            crate::adapters::peer_authority::admission(f.dir.path(), &peer(3))
                != crate::domain::services::peer_dial::PeerDialVerdict::Admit,
            "a peer was admitted while its pairing was unresolved"
        );
    }

    /// A route agreed for one key is not dialable for another key pinned later
    /// under the same alias (SEC-B-03 / CE-05): the owners disagree about the alias, and
    /// both fail closed.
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
        // Another peer, pinned by the operator and reached through the same relay, but by
        // ticket.
        crate::adapters::peer_authority::p2p_config::pin_peer_in_workspace_config(
            &f.config_path(),
            "other",
            &pin_of(5),
        )
        .unwrap();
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

    /// A pin of the operator's beside a same-key pairing is two owners, and only the
    /// pairing's route carries the pairing's relay: the pin never gains the exception, and
    /// ending the pairing leaves the pin and its ordinary policy.
    #[test]
    fn a_matching_operator_pin_never_gains_the_pairing_relay_exception() {
        let f = Fixture::new();
        crate::adapters::peer_authority::p2p_config::pin_peer_in_workspace_config(
            &f.config_path(),
            "srv",
            &pin_of(3),
        )
        .unwrap();
        // The operator's pin alone: no route, nothing dialable, relay not configured.
        assert!(!f.dialable(3, &RelaySet::empty()));
        f.journal
            .begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()))
            .unwrap();
        assert_eq!(f.journal.commit(&id(1)).unwrap(), GrantState::Committed);
        assert!(
            f.dialable(3, &RelaySet::empty()),
            "the pairing's own route is dialable through its own relay"
        );
        // The pairing ends (a replacement ceremony cancelled is not it; a revoke is both).
        // Remove only the pairing's route and ledger standing, as a pairing-only end would:
        crate::adapters::peer_authority::p2p_reach::clear_paired_reach(
            &f.reach_path(),
            &f.config_path(),
            &["srv".to_owned()],
            None,
        )
        .unwrap();
        assert!(
            crate::adapters::peer_authority::admission(f.dir.path(), &peer(3))
                == crate::domain::services::peer_dial::PeerDialVerdict::Admit,
            "the operator's pin still admits"
        );
        assert!(
            !f.dialable(3, &RelaySet::empty()),
            "and has no pairing relay exception of its own"
        );
    }

    #[test]
    fn revoking_a_paired_peer_ends_its_route_with_its_authority() {
        let f = Fixture::new();
        f.journal
            .begin_pending_routed(id(1), "srv", key_bytes(3), Some(RELAY.to_owned()))
            .unwrap();
        f.journal.commit(&id(1)).unwrap();
        assert!(f.dialable(3, &RelaySet::empty()));
        assert!(matches!(
            f.journal.revoke("srv"),
            Ok(RevokeOutcome::Removed { pairing: true, .. })
        ));
        assert!(!f.dialable(3, &RelaySet::empty()), "no authority, no route");
        assert!(
            !matches!(
                load_workspace_p2p_reach(&f.reach_path()),
                PeerReachState::Present(store) if store.peer("srv").is_some_and(|r| r.paired)
            ),
            "and the pairing's saved route is gone"
        );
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
        // The operator pins the same key and imports an address by ticket.
        crate::adapters::peer_authority::p2p_config::pin_peer_in_workspace_config(
            &f.config_path(),
            "srv",
            &pin_of(3),
        )
        .unwrap();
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
            crate::adapters::peer_authority::admission(f.dir.path(), &peer(3))
                != crate::domain::services::peer_dial::PeerDialVerdict::Admit,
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
