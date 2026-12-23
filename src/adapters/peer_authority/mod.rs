//! The one current-authority accessor (Story 26.2, R8).
//!
//! Every production consumer that needs to know **what a peer may do right now** — the
//! receiver's per-frame admission, the sender's dial and batch checks, relay scope and
//! lazy binding, readiness, probe and ping, notices, the proof and revoke readers, startup,
//! legacy migration and import — learns it here and nowhere else. Raw reads of the roster
//! pin, the saved routes (the relay map's source) and the reach store live only in this
//! module and in the storage modules it fronts (`p2p_config`, `p2p_reach`, `pair_journal`,
//! `pin_provenance`, `migration_plan`). Those are **private modules of this one**: the
//! compiler refuses any import, alias or path to them from the rest of the crate and from
//! other crates (`tests/trybuild/peer_authority/`), and only the typed decisions,
//! transactions and plan types re-exported below leave. What the compiler cannot see (a
//! hand-built file path, an `include!` or `#[path]` of the storage) the structural gate
//! `conformance_26_2_peer_authority_gate` fails the build for, as it does for a writer that
//! does not enter through the transaction functions below.
//!
//! # What an answer is
//!
//! [`Standing`] is a typed, lock-held, barrier-confirmed join of the pairing ledger, the
//! roster pin and the saved route:
//!
//! * [`Standing::Pairing`]: the exact current pairing tuple, whose marker, pin and route
//!   revision joined in one snapshot;
//! * [`Standing::Independent`]: a pin (and perhaps a route) the operator owns: an explicit
//!   `peer add` or `peer reaffirm`, a pin stamped when provenance was first initialized,
//!   or, while no pairing journal exists, one nothing could have claimed (a hand-edited
//!   roster, an older writer). Usable within its own scope. Who owns a pin is the durable
//!   provenance record (`pin_provenance`); beside a journal a pin without an owner is
//!   `Unknown` until a current joined committed tuple or `peer reaffirm` establishes it;
//! * [`Standing::Absent`]: confirmed absence, with the reason;
//! * [`Standing::Unknown`]: a component that cannot be read, or whose durability cannot
//!   be confirmed, or a ceremony that wrote its pin and has not durably committed. It
//!   denies use and credit. It is **never** turned into absence, into an independent pin
//!   or into a prior snapshot.
//!
//! # The decision fence (R8a)
//!
//! Every authority decision is a **fresh** join taken under the stable `p2p.json.lock`:
//! the ledger, the roster and the saved routes are read together while the lock is held,
//! the ledger's absence is established by that same read (never by a check before the
//! lock), and the durability barrier is confirmed when a ledger exists, all before the
//! lock is released. Every cooperating writer takes the same lock and finishes its
//! durable mutation before it returns, so a decision made after a successful revoke or
//! replacement command returned sees that mutation, or fails closed on state it cannot
//! establish. A frame authorized before the command returned may still be delivered
//! after it; the receiver's next decision observes the command.
//!
//! Nothing is cached: no file fingerprint, no timer and no watcher supplies correctness.
//! The cost is one cross-process lock acquisition, one read of the three files and (once
//! a pairing exists) one directory sync per decision, with no fixed latency bound. A
//! caller on an async worker takes the decision on a blocking worker (see
//! `off_the_worker`, and the ingress' own `spawn_blocking`), never on the executor.

use std::path::{Path, PathBuf};
use std::time::Duration;

// The private storage this module fronts. Nothing outside `peer_authority` can name these
// modules, their types, their paths or their functions: the compiler refuses the import
// (see `tests/trybuild/peer_authority/`). What leaves is re-exported below, by name, and
// is either a typed decision or a lock-scoped transaction.
//
// Under `cfg(test)` they are crate-visible so this crate's unit tests can reach them through
// `raw`; in every other build they are private.
// Read-only planning of the move to journal-owned pairing authority.
mod migration_plan;
#[cfg(not(test))]
mod p2p_config;
#[cfg(not(test))]
mod p2p_reach;
#[cfg(not(test))]
mod pair_journal;
#[cfg(not(test))]
mod pin_provenance;
#[cfg(test)]
pub(crate) mod p2p_config;
#[cfg(test)]
pub(crate) mod p2p_reach;
#[cfg(test)]
pub(crate) mod pair_journal;
#[cfg(test)]
pub(crate) mod pin_provenance;

use self::p2p_config::{DecisionLock, P2pConfigWriteLock};
use self::pair_journal::LedgerState;
use self::pin_provenance::ProvenanceState;
use crate::domain::models::{P2pConfigState, PeerId, PeerReachState, PinnedKey, RelaySet};
use crate::domain::ports::PeerAddress;
use crate::domain::services::pairing::{AuthorityTuple, GrantState};
use crate::domain::services::peer_dial::{PeerDialRefusal, PeerDialVerdict, peer_dial_verdict};
use crate::infrastructure::paths::{workspace_p2p_config_path, workspace_p2p_reach_path};

pub use self::p2p_reach::{OwnerRouting, PeerDialMap, RouteClear};
pub use self::pair_journal::{
    BoottimeClock, JournalError, Known, PairJournal, ReaffirmOutcome, RegistrarStore,
    RevokeOutcome, Saved,
};
pub use self::migration_plan::{
    LeftAlone, MigrationPlan, MigrationStep, PinOwnership, PlanStatus, PlannedPairing,
    RosterAfter, RouteStanding,
};
pub(crate) use self::pair_journal::{Snapshot, monotonic_reading};

/// The raw storage, by module, **for this crate's unit tests only**: a test seeds or
/// corrupts the files and locks the production boundary hides. It does not exist in any
/// build that is not `cfg(test)`, and the structural gate checks that.
#[cfg(test)]
pub(crate) mod raw {
    pub(crate) use super::{p2p_config, p2p_reach, pair_journal, pin_provenance};
}

/// What moving this workspace's pairings to journal-owned authority would do, read under the
/// roster lock after the durability barrier and **without writing anything** (batch 1 of
/// owner decision 46=A: planning only; nothing applies the plan yet).
#[must_use]
pub fn migration_plan(workspace: &Path) -> MigrationPlan {
    self::migration_plan::plan_migration(workspace)
}

/// Whether the roster asks for the p2p listener. A failed read is an error, never "off".
pub fn listener_requested(config_path: &Path) -> Result<bool, String> {
    self::p2p_config::p2p_listener_requested(config_path)
}

/// The roster's **file format** (parse, emit, ordered capped read, the pin plan) for the
/// relay server's own admission roster, whose publisher writes the same format under its
/// own workspace and lock. It names no workspace path and takes no endpoint authority
/// decision; the endpoint's roster is read only through the decisions above.
pub(crate) mod roster_codec {
    pub(crate) use super::p2p_config::{
        AgentEntry, PinConflict, PinDecision, SourceFacts, apply_pin, decide_pin, emit_p2p_config,
        parse_workspace_p2p_config, plan_write, read_ordered,
    };
}

/// How long a reader on a worker thread waits for the roster lock before it answers
/// *unknown*: a holder across an await (the owner's handoff) can only make a frame
/// refused for a moment, never stall the worker.
const LOCK_WAIT: Duration = Duration::from_secs(2);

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
    /// Who owns the pin cannot be established (R8b): the provenance record is unreadable
    /// or not initialized, the pin carries none and a pairing journal exists, or only a
    /// pairing that is no longer current ever claimed it.
    Provenance,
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
            JournalError::Provenance(_) => Component::Provenance,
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
    /// The roster pins the peer and the operator owns that exact pin (or, with no pairing
    /// journal, nothing could have claimed it): the operator's own.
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
    Confirmed(Box<Confirmed>),
    /// The barrier or a lock failed: nothing is confirmed. `visible` is what could be
    /// read anyway (never a basis for admitting a claimed peer), when anything could.
    Unconfirmed {
        why: Unconfirmed,
        visible: Option<Box<Snapshot>>,
    },
}

/// Test builds: counters and pause points on the decision, so a witness can tell one lock
/// and one fresh join per decision from a cached answer, and hold a decision still at the
/// two points that matter (before the lock; after the lock is released).
#[cfg(test)]
pub(crate) mod trace {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, LazyLock};

    /// What one workspace's decisions cost so far.
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct Counts {
        /// Decisions begun.
        pub(crate) decisions: usize,
        /// Roster-lock acquisitions by decisions.
        pub(crate) locks: usize,
        /// Reads of the three files (ledger, roster, routes) as one join.
        pub(crate) joins: usize,
    }

    pub(crate) type Hook = Arc<dyn Fn() + Send + Sync>;

    static COUNTS: LazyLock<parking_lot::Mutex<HashMap<PathBuf, Counts>>> =
        LazyLock::new(Default::default);
    static BEFORE_LOCK: LazyLock<parking_lot::Mutex<HashMap<PathBuf, Hook>>> =
        LazyLock::new(Default::default);
    static AFTER_DECISION: LazyLock<parking_lot::Mutex<HashMap<PathBuf, Hook>>> =
        LazyLock::new(Default::default);

    fn key(workspace: &Path) -> PathBuf {
        crate::infrastructure::paths::workspace_p2p_config_path(workspace)
    }

    pub(crate) fn counts(workspace: &Path) -> Counts {
        COUNTS
            .lock()
            .get(&key(workspace))
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn bump(config_path: &Path, step: impl FnOnce(&mut Counts)) {
        step(COUNTS.lock().entry(config_path.to_path_buf()).or_default());
    }

    /// A join was read under a lock held for `config_path`.
    pub(crate) fn note_join(config_path: &Path) {
        bump(config_path, |counts| counts.joins += 1);
    }

    /// Run `hook` (once) at the next decision on `workspace`, before it takes the lock.
    pub(crate) fn before_lock(workspace: &Path, hook: impl Fn() + Send + Sync + 'static) {
        BEFORE_LOCK.lock().insert(key(workspace), Arc::new(hook));
    }

    /// Run `hook` (once) at the next decision on `workspace`, after its lock was released.
    pub(crate) fn after_decision(workspace: &Path, hook: impl Fn() + Send + Sync + 'static) {
        AFTER_DECISION.lock().insert(key(workspace), Arc::new(hook));
    }

    pub(super) fn run_before_lock(config_path: &Path) {
        let hook = BEFORE_LOCK.lock().remove(config_path);
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(super) fn run_after_decision(config_path: &Path) {
        let hook = AFTER_DECISION.lock().remove(config_path);
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// One authority decision's join (R8a): under the roster lock, taken fresh for this
/// decision, read the ledger, the roster and the saved routes together; the ledger's
/// absence is what that read found, not what a check before the lock found; confirm the
/// durability barrier when a ledger exists; release the lock. Nothing is kept.
pub(crate) fn gather(workspace: &Path) -> Gathered {
    let journal = PairJournal::for_workspace(workspace);
    let config_path = workspace_p2p_config_path(workspace);
    #[cfg(test)]
    {
        trace::bump(&config_path, |counts| counts.decisions += 1);
        trace::run_before_lock(&config_path);
    }
    let gathered = match P2pConfigWriteLock::acquire_for_decision(&config_path, LOCK_WAIT) {
        Ok(DecisionLock::NothingWritten) => Gathered::Confirmed(Box::new(Confirmed {
            snapshot: Snapshot {
                ledger: LedgerState::Absent,
                config: P2pConfigState::Absent,
                reach: PeerReachState::Absent,
                provenance: ProvenanceState::Absent,
            },
        })),
        Ok(DecisionLock::Held(lock)) => {
            #[cfg(test)]
            trace::bump(&config_path, |counts| counts.locks += 1);
            match journal.decide_locked(&lock) {
                Ok(snapshot) => Gathered::Confirmed(Box::new(Confirmed { snapshot })),
                Err((error, visible)) => Gathered::Unconfirmed {
                    why: Unconfirmed::of_journal(&error),
                    visible: Some(visible),
                },
            }
        }
        Ok(DecisionLock::Busy) => Gathered::Unconfirmed {
            why: Unconfirmed::new(Component::Lock, "the roster is being changed right now"),
            visible: None,
        },
        Err(reason) => Gathered::Unconfirmed {
            why: Unconfirmed::new(Component::Lock, reason),
            visible: None,
        },
    };
    #[cfg(test)]
    trace::run_after_decision(&config_path);
    gathered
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

/// The words for a pin whose owner is not established: they name the one command that
/// establishes it.
fn unowned(alias: &str, why: &str) -> Unconfirmed {
    Unconfirmed::new(
        Component::Provenance,
        format!(
            "the pin for {alias} has no recorded operator owner ({why}), so it does not admit.              If it is yours, confirm it with `rustain peer reaffirm {alias}`"
        ),
    )
}

/// Whether the operator owns exactly this pin, and whether any pairing has claimed it, from
/// the provenance the snapshot read.
fn owners(snapshot: &Snapshot, alias: &str, peer: &PeerId) -> (bool, bool) {
    snapshot
        .provenance
        .owners(alias, peer.as_str())
        .map_or((false, false), |owners| {
            (owners.operator, !owners.ceremonies.is_empty())
        })
}

/// What `snapshot` says `peer` stands at (the snapshot was confirmed).
///
/// A pin is admitted as the operator's own only when the operator owns that exact alias and
/// key (R8b), or when nothing could ever have claimed it: no provenance entry and no pairing
/// journal. With a journal present, a pin without an owner is unknown unless a current,
/// fully joined, committed tuple establishes it as a pairing's.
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
    if let ProvenanceState::Unreadable(reason) = &snapshot.provenance {
        return Standing::Unknown(Unconfirmed::new(
            Component::Provenance,
            format!("pin provenance is not readable ({reason}); nothing is admitted on it"),
        ));
    }
    let (operator, claimed) = owners(snapshot, &alias, peer);
    let ledger = match &snapshot.ledger {
        // No journal: a pin nobody's ceremony can have claimed is the operator's own (a
        // hand-edited roster, an older `peer add`). One a pairing recorded a claim on, whose
        // journal is gone, is not independent.
        LedgerState::Absent if operator || !claimed => return Standing::Independent { alias },
        LedgerState::Absent => {
            return Standing::Unknown(unowned(&alias, "its pairing's record is gone"));
        }
        LedgerState::Unreadable(reason) => {
            return Standing::Unknown(Unconfirmed::new(Component::Ledger, reason.clone()));
        }
        LedgerState::Present(ledger) => ledger,
    };
    // A ceremony that wrote this pin and has not recorded its committed marker has not
    // made the pin ordinary authority: the pin is visible, the commit point is not. The
    // operator's own pin of the same key is not suppressed by it.
    if !operator
        && ledger.grants().any(|grant| {
            grant.alias == alias
                && grant.remote == peer.as_str()
                && grant.state == GrantState::Committing
        })
    {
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
        None if operator => Standing::Independent { alias },
        None if claimed => Standing::Unknown(unowned(
            &alias,
            "the pairing that wrote it is revoked, cancelled or no longer joined to its route",
        )),
        None => Standing::Unknown(unowned(&alias, "no owner was ever recorded for it")),
    }
}

/// [`judge`] for a snapshot whose barrier could **not** be taken: a pin the operator owns
/// (or, with no journal, one nothing could have claimed) is judged as the operator's own
/// (what the roster says, which every writer of it syncs itself); a pin a pairing claims,
/// or one with no recorded owner beside a journal, is unknown.
pub(crate) fn judge_unconfirmed(why: &Unconfirmed, visible: &Snapshot, peer: &PeerId) -> Standing {
    if let LedgerState::Unreadable(reason) = &visible.ledger {
        return Standing::Unknown(Unconfirmed::new(Component::Ledger, reason.clone()));
    }
    if let ProvenanceState::Unreadable(reason) = &visible.provenance {
        return Standing::Unknown(Unconfirmed::new(Component::Provenance, reason.clone()));
    }
    if let Some(alias) = pinned_alias(&visible.config, peer) {
        let (operator, claimed) = owners(visible, &alias, peer);
        if !operator && (claimed || !matches!(visible.ledger, LedgerState::Absent)) {
            return Standing::Unknown(why.clone());
        }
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
        rev: self::p2p_reach::route_revision(reach),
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
    self::p2p_reach::peer_dial_map_from_workspace(workspace, relays)
}

/// How `alias` routes: the owner's, the ordinary path, or unreadable.
#[must_use]
pub fn owner_route(workspace: &Path, alias: &str) -> OwnerRouting {
    self::p2p_reach::owner_routing(workspace, alias)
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
    self::p2p_config::load_workspace_p2p_config(config_path)
}

/// The saved routes as a **view** (see [`roster`]).
#[must_use]
pub fn saved_routes(workspace: &Path) -> PeerReachState {
    saved_routes_at(&workspace_p2p_reach_path(workspace))
}

/// [`saved_routes`] for a caller that names the file.
#[must_use]
pub fn saved_routes_at(reach_path: &Path) -> PeerReachState {
    self::p2p_reach::load_workspace_p2p_reach(reach_path)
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
) -> crate::adapters::peer_authority::pair_journal::Saved {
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
    self::p2p_reach::route_identity(reach_path, alias)
}

// ── transactions: the writers, entered only here ─────────────────────────────

/// Pin `key` under `alias` in the roster at `config_path`, under the roster lock.
///
/// # Errors
///
/// The reason; nothing was written.
pub fn pin(config_path: &Path, alias: &str, key: &PinnedKey) -> Result<(), String> {
    self::p2p_config::pin_peer_in_workspace_config(config_path, alias, key)
}

/// `rustain peer reaffirm`: the operator confirmed that exactly `confirmed` is the pin under
/// `alias` and is theirs. One roster-locked transaction: it revalidates the exact key,
/// settles owed revokes, puts back only that confirmed key if settlement removed it, and
/// records the operator's ownership durably.
///
/// # Errors
///
/// The ledger, roster or provenance cannot be read, or a write failed.
pub fn reaffirm(
    workspace: &Path,
    alias: &str,
    confirmed: &PinnedKey,
) -> Result<ReaffirmOutcome, JournalError> {
    PairJournal::for_workspace(workspace).reaffirm(alias, confirmed)
}

/// Remove `alias`'s pin, under the roster lock.
///
/// # Errors
///
/// The reason; nothing was written.
pub fn unpin(config_path: &Path, alias: &str) -> Result<(), String> {
    self::p2p_config::remove_peer_from_workspace_config(config_path, alias)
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
    self::p2p_reach::record_peer_reach(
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
) -> Result<self::p2p_reach::RouteClear, String> {
    self::p2p_reach::clear_peer_reach_if(reach_path, config_path, alias, key, identity)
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
    self::p2p_reach::clear_paired_reach(reach_path, config_path, aliases, peer)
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
    self::p2p_reach::publish_self_reach(reach_path, address, captured_at)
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
    self::p2p_reach::publish_self_reach_on_change(reach_path, address, captured_at)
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
    self::p2p_config::write_config_atomically(path, prefix, body)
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
