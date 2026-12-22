//! The one current-authority accessor (Story 26.2, R8).
//!
//! Every production consumer that needs to know **what a peer may do right now** — the
//! receiver's per-frame admission, the sender's dial and batch checks, relay scope and
//! lazy binding, readiness, probe and ping, notices, the proof and revoke readers, startup,
//! legacy migration and import — learns it here and nowhere else. Raw reads of the roster
//! pin, the saved routes (the relay map's source) and the reach store live only in this
//! module and in the three storage files it fronts (`p2p_config`, `p2p_reach`,
//! `pair_journal`); the structural gate `conformance_26_2_peer_authority_gate` fails the
//! build for a read anywhere else, and for a writer that does not enter through the
//! transaction functions below.
//!
//! # What an answer is
//!
//! [`Standing`] is a typed, lock-held, barrier-confirmed join of the pairing ledger, the
//! roster pin and the saved route:
//!
//! * [`Standing::Pairing`]: the exact current pairing tuple, whose marker, pin and route
//!   revision joined in one snapshot;
//! * [`Standing::Independent`]: a pin (and perhaps a route) that no ceremony claims: the
//!   operator's own, usable within its own scope;
//! * [`Standing::Absent`]: confirmed absence, with the reason;
//! * [`Standing::Unknown`]: a component that cannot be read, or whose durability cannot
//!   be confirmed, or a ceremony that wrote its pin and has not durably committed. It
//!   denies use and credit. It is **never** turned into absence, into an independent pin
//!   or into a prior snapshot.
//!
//! # The hot path
//!
//! A frame's admission does not re-read and re-parse three files and re-take the barrier:
//! a confirmed snapshot is kept in memory, keyed by the workspace and by the identity of
//! the three files it was read from (device, inode, length, modification and change times
//! to the nanosecond). Every lookup first re-takes that identity (a `stat` of each file,
//! no read, no parse, no lock, no sync); any difference, any file that cannot be
//! identified, and any snapshot read within [`RACY_WINDOW`] of a file's change time (a
//! second write could still land inside the same clock tick) is a miss, and a miss is a
//! fresh locked, barrier-confirmed join. An unconfirmed result is never kept. A restart
//! starts with an empty cache, and no clock, timer or watcher decides anything.
//!
//! Writers need not coordinate with the cache: they replace files by rename, so their
//! write changes the identity the next lookup compares. The coherence fence is therefore
//! check-at-use, not a writer-side epoch.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use crate::adapters::p2p_config::P2pConfigWriteLock;
use crate::adapters::pair_journal::{JournalError, LedgerState, PairJournal, Snapshot};
use crate::domain::models::{P2pConfigState, PeerId, PeerReachState, PinnedKey, RelaySet};
use crate::domain::ports::PeerAddress;
use crate::domain::services::pairing::{AuthorityTuple, GrantState};
use crate::domain::services::peer_dial::{PeerDialRefusal, PeerDialVerdict, peer_dial_verdict};
use crate::infrastructure::paths::{workspace_p2p_config_path, workspace_p2p_reach_path};

pub use crate::adapters::p2p_reach::{OwnerRouting, PeerDialMap};

/// How long a reader on a worker thread waits for the roster lock before it answers
/// *unknown*: a holder across an await (the owner's handoff) can only make a frame
/// refused for a moment, never stall the worker.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// A file changed this recently when it was read may change again inside the same clock
/// tick: a snapshot that recent is used once and not kept.
pub(crate) const RACY_WINDOW: Duration = Duration::from_millis(250);

/// The most workspaces the cache keeps (a daemon has one; tests make many).
const CACHE_LIMIT: usize = 64;

/// Which component an answer could not establish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    /// The pairing ledger.
    Ledger,
    /// The roster (`p2p.json`).
    Roster,
    /// The saved routes.
    Routes,
    /// The durability barrier (a directory sync) failed.
    Barrier,
    /// The roster lock could not be taken in time.
    Lock,
    /// A ceremony wrote this peer's pin and its committed marker is not confirmed.
    Marker,
}

/// Why an answer is unknown, and what it concerns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unconfirmed {
    /// The component that could not be established.
    pub component: Component,
    /// The reason, in words for an operator.
    pub reason: String,
}

impl std::fmt::Display for Unconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.reason)
    }
}

impl Unconfirmed {
    fn new(component: Component, reason: impl Into<String>) -> Self {
        Self {
            component,
            reason: reason.into(),
        }
    }

    fn of_journal(error: &JournalError) -> Self {
        let component = match error {
            JournalError::DurabilityUnknown(_) => Component::Barrier,
            JournalError::Unreadable(_) => Component::Ledger,
            _ => Component::Lock,
        };
        Self::new(component, error.to_string())
    }
}

/// What a peer's authority stands at, from one confirmed join.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    /// The peer is a promoted pairing, joined to its pin and its exact route revision.
    Pairing {
        /// The alias the roster gives it.
        alias: String,
        /// The exact current tuple.
        tuple: Box<AuthorityTuple>,
    },
    /// The roster pins the peer and no ceremony claims the pin: the operator's own.
    Independent {
        /// The alias the roster gives it.
        alias: String,
    },
    /// Confirmed: nothing admits this peer.
    Absent(PeerDialRefusal),
    /// Not established: use and credit are denied.
    Unknown(Unconfirmed),
}

impl Standing {
    /// The transport verdict this standing comes to: unknown refuses.
    #[must_use]
    pub fn verdict(&self) -> PeerDialVerdict {
        match self {
            Self::Pairing { .. } | Self::Independent { .. } => PeerDialVerdict::Admit,
            Self::Absent(refusal) => PeerDialVerdict::Refuse(refusal.clone()),
            Self::Unknown(why) => PeerDialVerdict::Refuse(PeerDialRefusal::MalformedConfig {
                reason: format!("pairing state is not confirmed: {why}"),
            }),
        }
    }
}

/// One confirmed join: the three files read together under the roster lock after the
/// durability barrier (or, for a workspace that never paired, read as they are: there is
/// no ceremony to claim anything).
#[derive(Debug)]
pub(crate) struct Confirmed {
    /// The ledger, the roster and the saved routes.
    pub(crate) snapshot: Snapshot,
}

/// What reading the join came to.
pub(crate) enum Gathered {
    /// A barrier-confirmed join.
    Confirmed(Arc<Confirmed>),
    /// The barrier or a lock failed: nothing is confirmed. `visible` is what could be
    /// read anyway (never a basis for admitting a claimed peer), when anything could.
    Unconfirmed {
        why: Unconfirmed,
        visible: Option<Box<Snapshot>>,
    },
}

/// The identity of one file as one `stat` read it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FileId {
    Absent,
    Present {
        device: u64,
        inode: u64,
        length: u64,
        modified: (i64, i64),
        changed: (i64, i64),
    },
}

/// The identity of the three files a join is read from.
type Fingerprint = [FileId; 3];

struct Cached {
    fingerprint: Fingerprint,
    confirmed: Arc<Confirmed>,
}

static CACHE: LazyLock<parking_lot::Mutex<HashMap<PathBuf, Cached>>> =
    LazyLock::new(Default::default);

/// Joins read from disk, per workspace (test builds), so a test can tell a hit from a
/// fill.
#[cfg(test)]
type FillCounts = parking_lot::Mutex<HashMap<PathBuf, usize>>;

#[cfg(test)]
static FILLS: LazyLock<FillCounts> = LazyLock::new(Default::default);

/// How many fresh joins `workspace` has read (test builds).
#[cfg(test)]
pub(crate) fn fills(workspace: &Path) -> usize {
    FILLS
        .lock()
        .get(&workspace_p2p_config_path(workspace))
        .copied()
        .unwrap_or(0)
}

/// Forget every kept join (test builds): the state of a restarted process.
#[cfg(test)]
pub(crate) fn forget_all() {
    CACHE.lock().clear();
}

#[cfg(unix)]
fn identify(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt as _;
    match std::fs::metadata(path) {
        Ok(meta) => Some(FileId::Present {
            device: meta.dev(),
            inode: meta.ino(),
            length: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(FileId::Absent),
        Err(_) => None,
    }
}

#[cfg(not(unix))]
fn identify(_path: &Path) -> Option<FileId> {
    None
}

fn paths_of(workspace: &Path) -> [PathBuf; 3] {
    [
        crate::infrastructure::paths::workspace_p2p_pairing_path(workspace),
        workspace_p2p_config_path(workspace),
        workspace_p2p_reach_path(workspace),
    ]
}

fn fingerprint(paths: &[PathBuf; 3]) -> Option<Fingerprint> {
    Some([
        identify(&paths[0])?,
        identify(&paths[1])?,
        identify(&paths[2])?,
    ])
}

/// Whether any file of `fingerprint` changed within [`RACY_WINDOW`] of `now`.
fn racy(fingerprint: &Fingerprint, now: std::time::SystemTime) -> bool {
    let now = now
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    fingerprint.iter().any(|file| match file {
        FileId::Absent => false,
        FileId::Present {
            modified, changed, ..
        } => [modified, changed].iter().any(|(secs, nanos)| {
            let at = u128::try_from(*secs).unwrap_or(0) * 1_000_000_000
                + u128::try_from(*nanos).unwrap_or(0);
            now.saturating_sub(at) < RACY_WINDOW.as_nanos()
        }),
    })
}

/// The join of the pairing ledger, the roster and the saved routes for `workspace`:
/// from the kept one when the files are the very ones it was read from, otherwise from a
/// fresh locked, barrier-confirmed read.
pub(crate) fn gather(workspace: &Path) -> Gathered {
    let paths = paths_of(workspace);
    let key = paths[1].clone();
    let before = fingerprint(&paths);
    if let Some(print) = &before
        && let Some(hit) = CACHE
            .lock()
            .get(&key)
            .filter(|cached| &cached.fingerprint == print)
            .map(|cached| Arc::clone(&cached.confirmed))
    {
        return Gathered::Confirmed(hit);
    }
    let journal = PairJournal::for_workspace(workspace);
    #[cfg(test)]
    {
        *FILLS.lock().entry(key.clone()).or_default() += 1;
    }
    let snapshot = if journal.exists() {
        let lock = match P2pConfigWriteLock::acquire_within(&paths[1], LOCK_WAIT) {
            Ok(Some(lock)) => lock,
            Ok(None) => {
                return Gathered::Unconfirmed {
                    why: Unconfirmed::new(Component::Lock, "the roster is being changed right now"),
                    visible: None,
                };
            }
            Err(reason) => {
                return Gathered::Unconfirmed {
                    why: Unconfirmed::new(Component::Lock, reason),
                    visible: None,
                };
            }
        };
        match journal.snapshot_locked(&lock) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return Gathered::Unconfirmed {
                    why: Unconfirmed::of_journal(&error),
                    visible: Some(Box::new(journal.read_locked(&lock))),
                };
            }
        }
    } else {
        // Never paired: no ceremony exists to claim a pin, so the roster and the routes
        // are read as the operator wrote them.
        Snapshot {
            ledger: LedgerState::Absent,
            config: crate::adapters::p2p_config::load_workspace_p2p_config(&paths[1]),
            reach: crate::adapters::p2p_reach::load_workspace_p2p_reach(&paths[2]),
        }
    };
    let confirmed = Arc::new(Confirmed { snapshot });
    // Kept only when the files are still the ones just read, and not so fresh that a
    // second write could hide inside the same clock tick.
    if let Some(print) = before
        && fingerprint(&paths).as_ref() == Some(&print)
        && !racy(&print, std::time::SystemTime::now())
    {
        let mut cache = CACHE.lock();
        if cache.len() >= CACHE_LIMIT && !cache.contains_key(&key) {
            cache.clear();
        }
        cache.insert(
            key,
            Cached {
                fingerprint: print,
                confirmed: Arc::clone(&confirmed),
            },
        );
    }
    Gathered::Confirmed(confirmed)
}

/// Whether a recorded ceremony claims the pin of `alias` for `peer` in any state past
/// `Proving`: its commit marker (or its intent) then decides whether that pin is the
/// roster's own or a ceremony's.
fn claims(snapshot: &Snapshot, alias: &str, peer: &PeerId) -> bool {
    let LedgerState::Present(ledger) = &snapshot.ledger else {
        return false;
    };
    ledger.grants().any(|grant| {
        grant.alias == alias
            && grant.remote == peer.as_str()
            && matches!(grant.state, GrantState::Committing | GrantState::Committed)
    })
}

/// The alias the roster pins `peer` under, when it does.
fn pinned_alias(config: &P2pConfigState, peer: &PeerId) -> Option<String> {
    let P2pConfigState::Present(peers) = config else {
        return None;
    };
    peers
        .iter()
        .find(|entry| entry.pinned_identity().as_ref() == Some(peer))
        .map(|entry| entry.id.clone())
}

/// What `snapshot` says `peer` stands at (the snapshot was confirmed).
pub(crate) fn judge(snapshot: &Snapshot, peer: &PeerId) -> Standing {
    if let P2pConfigState::Malformed { reason } = &snapshot.config {
        return Standing::Unknown(Unconfirmed::new(Component::Roster, reason.clone()));
    }
    if let PeerDialVerdict::Refuse(refusal) = peer_dial_verdict(peer, &snapshot.config) {
        return Standing::Absent(refusal);
    }
    let Some(alias) = pinned_alias(&snapshot.config, peer) else {
        return Standing::Absent(PeerDialRefusal::NotAllowlisted {
            peer_id: peer.clone(),
        });
    };
    let ledger = match &snapshot.ledger {
        LedgerState::Absent => return Standing::Independent { alias },
        LedgerState::Unreadable(reason) => {
            return Standing::Unknown(Unconfirmed::new(Component::Ledger, reason.clone()));
        }
        LedgerState::Present(ledger) => ledger,
    };
    // A ceremony that wrote this pin and has not recorded its committed marker has not
    // made the pin ordinary authority: the pin is visible, the commit point is not.
    if ledger.grants().any(|grant| {
        grant.alias == alias
            && grant.remote == peer.as_str()
            && grant.state == GrantState::Committing
    }) {
        return Standing::Unknown(Unconfirmed::new(
            Component::Marker,
            format!(
                "a pairing with {alias} wrote its pin but has not recorded its committed \
                 marker; the pin does not admit until it does"
            ),
        ));
    }
    match snapshot
        .promoted()
        .filter(|grant| grant.alias == alias && grant.remote == peer.as_str())
        .max_by_key(|grant| grant.generation)
    {
        Some(grant) => Standing::Pairing {
            alias,
            tuple: Box::new(grant.tuple()),
        },
        None => Standing::Independent { alias },
    }
}

/// [`judge`] for a snapshot whose barrier could **not** be taken: a peer no ceremony
/// claims is judged as the operator's own pin (what the roster says, which every writer
/// of it syncs itself); a peer a ceremony claims in any recorded state is unknown.
pub(crate) fn judge_unconfirmed(why: &Unconfirmed, visible: &Snapshot, peer: &PeerId) -> Standing {
    if let LedgerState::Unreadable(reason) = &visible.ledger {
        return Standing::Unknown(Unconfirmed::new(Component::Ledger, reason.clone()));
    }
    if let Some(alias) = pinned_alias(&visible.config, peer)
        && claims(visible, &alias, peer)
    {
        return Standing::Unknown(why.clone());
    }
    if let P2pConfigState::Malformed { reason } = &visible.config {
        return Standing::Unknown(Unconfirmed::new(Component::Roster, reason.clone()));
    }
    match (
        peer_dial_verdict(peer, &visible.config),
        pinned_alias(&visible.config, peer),
    ) {
        (PeerDialVerdict::Refuse(refusal), _) => Standing::Absent(refusal),
        (PeerDialVerdict::Admit, Some(alias)) => Standing::Independent { alias },
        (PeerDialVerdict::Admit, None) => Standing::Unknown(why.clone()),
    }
}

/// What `peer` stands at in `workspace` right now.
#[must_use]
pub fn standing(workspace: &Path, peer: &PeerId) -> Standing {
    let gathered = gather(workspace);
    match gathered.view() {
        Ok(view) => view.standing(peer),
        Err(why) => Standing::Unknown(why.clone()),
    }
}

/// What a join says: the confirmed one, or the visible one a failed barrier left, which
/// can only ever speak for a peer no ceremony claims.
pub(crate) enum View<'a> {
    /// A barrier-confirmed join.
    Confirmed(&'a Snapshot),
    /// The barrier or a lock failed; this is what was readable anyway.
    Unconfirmed {
        why: &'a Unconfirmed,
        visible: &'a Snapshot,
    },
}

impl View<'_> {
    pub(crate) fn snapshot(&self) -> &Snapshot {
        match self {
            Self::Confirmed(snapshot) => snapshot,
            Self::Unconfirmed { visible, .. } => visible,
        }
    }

    /// What `peer` stands at in this view.
    pub(crate) fn standing(&self, peer: &PeerId) -> Standing {
        match self {
            Self::Confirmed(snapshot) => judge(snapshot, peer),
            Self::Unconfirmed { why, visible } => judge_unconfirmed(why, visible, peer),
        }
    }
}

impl Gathered {
    /// The join to judge on, or why there is none at all (not even a visible one).
    pub(crate) fn view(&self) -> Result<View<'_>, &Unconfirmed> {
        match self {
            Self::Confirmed(confirmed) => Ok(View::Confirmed(&confirmed.snapshot)),
            Self::Unconfirmed {
                why,
                visible: Some(visible),
            } => Ok(View::Unconfirmed { why, visible }),
            Self::Unconfirmed { why, visible: None } => Err(why),
        }
    }
}

/// Whether `peer` may use the transport now: the receiver's per-frame decision and the
/// sender's. Unknown refuses.
#[must_use]
pub fn admission(workspace: &Path, peer: &PeerId) -> PeerDialVerdict {
    standing(workspace, peer).verdict()
}

/// The route `peer` is reached by now, and whether it is a pairing's: the identity (the
/// write revision) of the saved route for the alias the roster pins `peer` under, from
/// the confirmed join. `None` when the peer is not admitted, the routes cannot be read,
/// or nothing is saved for it.
#[must_use]
pub fn current_route(workspace: &Path, peer: &PeerId) -> Option<CurrentRoute> {
    let gathered = gather(workspace);
    route_in(&gathered.view().ok()?, peer)
}

/// One peer's current saved route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentRoute {
    /// The identity of the write that made it.
    pub rev: String,
    /// It is a promoted pairing's route (the pairing's relay exception applies).
    pub pairing: bool,
}

pub(crate) fn route_in(view: &View<'_>, peer: &PeerId) -> Option<CurrentRoute> {
    let snapshot = view.snapshot();
    let standing = view.standing(peer);
    let (alias, pairing) = match &standing {
        Standing::Pairing { alias, .. } => (alias.as_str(), true),
        Standing::Independent { alias } => (alias.as_str(), false),
        _ => return None,
    };
    let PeerReachState::Present(store) = &snapshot.reach else {
        return None;
    };
    let reach = store.peer(alias)?;
    // A paired route names the endpoint it was agreed with: if the alias now pins another
    // key it belongs to nobody pinned here.
    if reach.paired && !crate::domain::services::peer_reach_filter::names_peer(&reach.address, peer)
    {
        return None;
    }
    Some(CurrentRoute {
        rev: crate::adapters::p2p_reach::route_revision(reach),
        pairing: pairing && reach.paired,
    })
}

/// The revision of the route that is `peer`'s **pairing** route right now, when a
/// promoted pairing joined to that exact route stands: what the transport compares a
/// pairing-scoped relay's staged identity with. Anything else (unknown, absent,
/// independent, replaced) is `None`, and a relay only a pairing named then carries nothing.
#[must_use]
pub fn pairing_route_rev(workspace: &Path, peer: &PeerId) -> Option<String> {
    current_route(workspace, peer)
        .filter(|route| route.pairing)
        .map(|route| route.rev)
}

/// The exact tuple of every promoted pairing joined to its pin and route now, from one
/// confirmed read; `None` when the state cannot be confirmed (nothing is then assumed).
/// A restarted owner restores what its transport already holds from this.
#[cfg(feature = "p2p")]
#[must_use]
pub fn promoted_tuples(workspace: &Path) -> Option<Vec<AuthorityTuple>> {
    off_the_worker(|| match gather(workspace) {
        Gathered::Confirmed(confirmed) => Some(
            confirmed
                .snapshot
                .promoted()
                .map(crate::domain::services::pairing::Grant::tuple)
                .collect(),
        ),
        Gathered::Unconfirmed { .. } => None,
    })
}

/// [`PeerDialMap`]: what this host may dial, from one confirmed join.
#[must_use]
pub fn dial_map(workspace: &Path, relays: &RelaySet) -> PeerDialMap {
    crate::adapters::p2p_reach::peer_dial_map_from_workspace(workspace, relays)
}

/// How `alias` routes: the owner's, the ordinary path, or unreadable.
#[must_use]
pub fn owner_route(workspace: &Path, alias: &str) -> OwnerRouting {
    crate::adapters::p2p_reach::owner_routing(workspace, alias)
}

/// The roster as a **view**: its entries, for listing, showing and alias lookup. Never
/// a basis for admitting, routing or crediting anyone: that is [`standing`].
#[must_use]
pub fn roster(workspace: &Path) -> P2pConfigState {
    roster_at(&workspace_p2p_config_path(workspace))
}

/// [`roster`] for a caller that names the file.
#[must_use]
pub fn roster_at(config_path: &Path) -> P2pConfigState {
    crate::adapters::p2p_config::load_workspace_p2p_config(config_path)
}

/// The saved routes as a **view** (see [`roster`]).
#[must_use]
pub fn saved_routes(workspace: &Path) -> PeerReachState {
    saved_routes_at(&workspace_p2p_reach_path(workspace))
}

/// [`saved_routes`] for a caller that names the file.
#[must_use]
pub fn saved_routes_at(reach_path: &Path) -> PeerReachState {
    crate::adapters::p2p_reach::load_workspace_p2p_reach(reach_path)
}

/// Whether a promoted pairing joined to its pin and route stands for `alias`. Never
/// true when the join cannot be confirmed.
#[must_use]
pub fn is_paired(workspace: &Path, alias: &str) -> bool {
    matches!(gather(workspace), Gathered::Confirmed(confirmed)
        if confirmed.snapshot.alias_is_paired(alias))
}

/// The promoted pairing with `peer` as `(alias, generation)`.
#[must_use]
pub fn paired_with(workspace: &Path, peer: &PeerId) -> Option<(String, u64)> {
    match gather(workspace) {
        Gathered::Confirmed(confirmed) => confirmed.snapshot.paired_with(peer),
        Gathered::Unconfirmed { .. } => None,
    }
}

/// Whether the promoted pairing named by exactly `tuple` stands now.
#[must_use]
pub fn is_current(workspace: &Path, tuple: &AuthorityTuple) -> bool {
    matches!(gather(workspace), Gathered::Confirmed(confirmed)
        if confirmed.snapshot.current(tuple).is_some())
}

/// Whether any promoted pairing stands in `workspace`.
#[must_use]
pub fn any_paired(workspace: &Path) -> bool {
    matches!(gather(workspace), Gathered::Confirmed(confirmed)
        if confirmed.snapshot.promoted().next().is_some())
}

/// The live probe-only grant of `ceremony` and its original deadline, read after the
/// durability barrier (the proof reader): a grant whose record is not confirmed durable
/// answers no proof.
///
/// # Errors
///
/// The journal could not be read or confirmed.
pub fn proving_lease(
    workspace: &Path,
    ceremony: &crate::domain::services::pairing::CeremonyId,
) -> Result<
    Option<(
        crate::domain::services::pairing::Grant,
        crate::domain::services::pairing::Deadline,
    )>,
    JournalError,
> {
    PairJournal::for_workspace(workspace).proving_lease(ceremony)
}

/// The live probe-only grant of `ceremony`.
///
/// # Errors
///
/// The journal could not be read or confirmed.
pub fn proving_grant(
    workspace: &Path,
    ceremony: &crate::domain::services::pairing::CeremonyId,
) -> Result<Option<crate::domain::services::pairing::Grant>, JournalError> {
    PairJournal::for_workspace(workspace).proving_grant(ceremony)
}

/// Whether a live probe-only grant names `peer` (a liveness probe may be answered; no
/// frame is admitted by it).
#[must_use]
pub fn proving_peer(workspace: &Path, peer: &PeerId) -> bool {
    PairJournal::for_workspace(workspace).proving_peer(peer)
}

/// The one operator notice about an earlier build's unresolved pairing, if any.
#[must_use]
pub fn legacy_notice(workspace: &Path) -> Option<String> {
    PairJournal::for_workspace(workspace).legacy_notice()
}

/// What a ceremony has durably left on this machine, from one confirmed join.
#[must_use]
pub fn saved(
    journal: &PairJournal,
    grant: &crate::domain::services::pairing::Grant,
) -> crate::adapters::pair_journal::Saved {
    journal.saved(grant)
}

/// The roster lock **and** one confirmed join taken under it, for a caller that must keep
/// the lock until it has acted on what it read (the owner's handoff).
pub(crate) fn hold_join(workspace: &Path) -> Result<(P2pConfigWriteLock, Snapshot), JournalError> {
    PairJournal::for_workspace(workspace).hold_snapshot()
}

/// The identity of `alias`'s saved route as it is now (a revision, a tombstone's, an
/// earlier build's digest or absence): what a caller that means to clear a stale entry
/// later takes before it decides anything.
///
/// # Errors
///
/// The reason the saved routes cannot be read.
pub fn route_stamp(reach_path: &Path, alias: &str) -> Result<String, String> {
    crate::adapters::p2p_reach::route_identity(reach_path, alias)
}

// ── transactions: the writers, entered only here ─────────────────────────────

/// Pin `key` under `alias` in the roster at `config_path`, under the roster lock.
///
/// # Errors
///
/// The reason; nothing was written.
pub fn pin(config_path: &Path, alias: &str, key: &PinnedKey) -> Result<(), String> {
    crate::adapters::p2p_config::pin_peer_in_workspace_config(config_path, alias, key)
}

/// Remove `alias`'s pin, under the roster lock.
///
/// # Errors
///
/// The reason; nothing was written.
pub fn unpin(config_path: &Path, alias: &str) -> Result<(), String> {
    crate::adapters::p2p_config::remove_peer_from_workspace_config(config_path, alias)
}

/// Record an imported peer's reach under `alias`, re-checking the pin inside the
/// transaction.
///
/// # Errors
///
/// The reason; nothing was written.
pub fn record_route(
    reach_path: &Path,
    config_path: &Path,
    alias: &str,
    expected: &PeerId,
    address: &PeerAddress,
    captured_at: i64,
) -> Result<(), String> {
    crate::adapters::p2p_reach::record_peer_reach(
        reach_path,
        config_path,
        alias,
        expected,
        address,
        captured_at,
    )
}

/// Drop `alias`'s saved route only if the alias still pins `key` and the route is still
/// the write `identity` names: one transaction, a typed outcome.
///
/// # Errors
///
/// The reason; nothing was written.
pub fn clear_route_if(
    reach_path: &Path,
    config_path: &Path,
    alias: &str,
    key: &PeerId,
    identity: &str,
) -> Result<crate::adapters::p2p_reach::RouteClear, String> {
    crate::adapters::p2p_reach::clear_peer_reach_if(reach_path, config_path, alias, key, identity)
}

/// Drop every pairing route that belongs to `aliases` or names `peer`.
///
/// # Errors
///
/// The reason; nothing was written.
pub fn clear_pairing_routes(
    reach_path: &Path,
    config_path: &Path,
    aliases: &[String],
    peer: Option<&PeerId>,
) -> Result<(), String> {
    crate::adapters::p2p_reach::clear_paired_reach(reach_path, config_path, aliases, peer)
}

/// Record this host's own bound address.
///
/// # Errors
///
/// The reason; nothing was written.
pub fn publish_own_address(
    reach_path: &Path,
    address: &PeerAddress,
    captured_at: i64,
) -> Result<(), String> {
    crate::adapters::p2p_reach::publish_self_reach(reach_path, address, captured_at)
}

/// Re-record this host's own address only when it changed.
///
/// # Errors
///
/// The reason; nothing was written.
pub fn publish_own_address_on_change(
    reach_path: &Path,
    address: &PeerAddress,
    captured_at: i64,
) -> Result<bool, String> {
    crate::adapters::p2p_reach::publish_self_reach_on_change(reach_path, address, captured_at)
}

/// Create a run's private, empty roster (`0600`, exclusively: an existing file is an
/// error, never replaced) in `workspace`'s `.rustain` directory, and sync it.
///
/// # Errors
///
/// The file exists, or could not be created or synced.
#[cfg(unix)]
pub fn create_private_roster(workspace: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(workspace_p2p_config_path(workspace))?;
    file.write_all(b"{\"agents\":{}}\n")?;
    file.sync_all()
}

/// The roster lock held by a caller that keeps it across a read it then acts on.
pub(crate) type RosterGuard = P2pConfigWriteLock;

/// Write `body` to `path` atomically with the roster's durability discipline.
///
/// # Errors
///
/// The reason; nothing was replaced.
pub fn write_atomically(path: &Path, prefix: &str, body: &str) -> Result<(), String> {
    crate::adapters::p2p_config::write_config_atomically(path, prefix, body)
}

/// Run a lookup that may, on a miss, wait up to [`LOCK_WAIT`] for the roster lock and take the
/// durability barrier, without holding an async worker: on a multi-thread runtime the worker
/// is handed over (`block_in_place`) while it waits. A hit (the file-identity check) costs
/// nothing extra. Where no such runtime exists (a current-thread test runtime, a plain
/// thread) it runs in place; an answer that cannot be had in time is still `None`, which
/// denies.
#[cfg(feature = "p2p")]
fn off_the_worker<T>(lookup: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(lookup)
        }
        _ => lookup(),
    }
}

/// The transport's view of current authority: what a staged route and a pairing-scoped
/// relay are compared with at every use.
#[cfg(feature = "p2p")]
#[derive(Debug, Clone)]
pub struct WorkspaceRouteAuthority {
    workspace: PathBuf,
}

#[cfg(feature = "p2p")]
impl WorkspaceRouteAuthority {
    /// The authority of `workspace`.
    #[must_use]
    pub fn new(workspace: &Path) -> Self {
        Self {
            workspace: workspace.to_path_buf(),
        }
    }
}

#[cfg(feature = "p2p")]
impl crate::adapters::iroh::RouteAuthority for WorkspaceRouteAuthority {
    fn route_rev(&self, peer: &PeerId) -> Option<String> {
        off_the_worker(|| current_route(&self.workspace, peer).map(|route| route.rev))
    }

    fn pairing_route_rev(&self, peer: &PeerId) -> Option<String> {
        off_the_worker(|| pairing_route_rev(&self.workspace, peer))
    }

    fn proof_tuple_current(&self, tuple: &AuthorityTuple) -> bool {
        off_the_worker(|| {
            proving_lease(&self.workspace, &tuple.ceremony)
                .ok()
                .flatten()
                .is_some_and(|(grant, _)| grant.tuple() == *tuple)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A join is read from disk once while the three files are unchanged, and again
    /// after any of them changes: the lookup the hot path does is a file identity check,
    /// never a read.
    #[test]
    fn an_unchanged_join_is_kept_and_a_changed_one_is_read_again() {
        forget_all();
        let dir = tempfile::tempdir().expect("tempdir");
        let key = PinnedKey::parse(
            "EdDSA",
            base64::Engine::encode(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                ed25519_dalek::SigningKey::from_bytes(&[4; 32])
                    .verifying_key()
                    .to_bytes(),
            ),
            None,
        )
        .expect("key");
        let peer = key.peer_id().expect("peer");
        pin(&workspace_p2p_config_path(dir.path()), "kept", &key).expect("pin");
        // Past the racy window, so the join may be kept.
        std::thread::sleep(RACY_WINDOW + Duration::from_millis(50));
        let first = fills(dir.path());
        for _ in 0..5 {
            assert_eq!(admission(dir.path(), &peer), PeerDialVerdict::Admit);
        }
        assert_eq!(
            fills(dir.path()),
            first + 1,
            "five lookups on unchanged files read the files once"
        );
        unpin(&workspace_p2p_config_path(dir.path()), "kept").expect("unpin");
        assert!(matches!(
            admission(dir.path(), &peer),
            PeerDialVerdict::Refuse(_)
        ));
        assert_eq!(
            fills(dir.path()),
            first + 2,
            "a changed roster is read again, and the removal takes effect"
        );
    }
}
