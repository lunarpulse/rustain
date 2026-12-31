//! The one current-authority accessor (Story 26.2, R8; owner decision 46=A).
//!
//! Every production consumer that needs to know **what a peer may do right now**: the
//! receiver's per-frame admission, the sender's dial and batch checks, relay scope and
//! lazy binding, readiness, probe and ping, notices, the proof and revoke readers, startup,
//! migration and import: learns it here and nowhere else. Raw reads of the roster pin, the
//! saved routes (the relay map's source) and the reach store live only in this module and
//! in the storage modules it fronts (`p2p_config`, `p2p_reach`, `pair_journal`, `migration`,
//! `legacy_provenance`, `migration_plan`, `union`). Those are **private modules of this
//! one**: the compiler refuses any import, alias or path to them from the rest of the crate
//! and from other crates (`tests/trybuild/peer_authority/`), and only the typed decisions,
//! transactions and plan types re-exported below leave. What the compiler cannot see (a
//! hand-built file path, an `include!` or `#[path]` of the storage) the structural gate
//! `conformance_26_2_peer_authority_gate` fails the build for.
//!
//! # Two owners, one answer
//!
//! The **operator roster** (`p2p.json`) belongs to the operator: `peer add` writes it,
//! `peer revoke` removes from it, and no pairing ceremony, promotion, cancellation or
//! recovery ever does. **Pairing authority** belongs to the pairing journal: a committed,
//! evidence-proven tuple joined to its own exact saved route. [`Standing`] is the typed,
//! lock-held, barrier-confirmed **union** of the two:
//!
//! * [`Standing::Pairing`]: the exact current pairing tuple, joined to its exact route
//!   revision, key and relay, with no conflict, hold or owed revoke naming it;
//! * [`Standing::Independent`]: an operator pin, usable within its own scope. It never
//!   carries the pairing-specific relay exception, even beside a same-key pairing;
//! * [`Standing::Absent`]: confirmed absence, with the reason;
//! * [`Standing::Unknown`]: a component that cannot be read or whose durability cannot be
//!   confirmed, a cross-source conflict (one alias naming two keys, or one key under two
//!   aliases, across the two owners), a pairing the migration holds for the operator, an
//!   incomplete migration, or a revoke whose removal is still owed. It denies use and
//!   credit. It is **never** turned into absence, into an operator pin or into a prior
//!   snapshot, and it affects exactly the identities it names.
//!
//! The same alias and key in both owners is two independent authorities: ending the
//! pairing leaves the operator pin and its ordinary policy, and a pin alone never gains the
//! pairing exception. `peer revoke` removes both.
//!
//! # The decision fence (R8a)
//!
//! Every authority decision is a **fresh** join taken under the stable `p2p.json.lock`:
//! the ledger, the roster, the saved routes and the migration record are read together
//! while the lock is held, the ledger's absence is established by that same read (never by
//! a check before the lock), and the durability barrier is confirmed when a ledger or a
//! migration record exists, all before the lock is released. Every cooperating writer takes
//! the same lock and finishes its durable mutation before it returns, so a decision made
//! after a successful revoke or replacement command returned sees that mutation, or fails
//! closed on state it cannot establish. A frame authorized before the command returned may
//! still be delivered after it; the receiver's next decision observes the command.
//!
//! Nothing is cached: no file fingerprint, no timer and no watcher supplies correctness.
//! The cost is one cross-process lock acquisition, one read of the files and (once a
//! pairing exists) one directory sync per decision, with no fixed latency bound. A caller
//! on an async worker takes the decision on a blocking worker (see `off_the_worker`, and
//! the ingress' own `spawn_blocking`), never on the executor.
//!
//! # Older builds
//!
//! Once a workspace has paired under this format, older binaries are unsupported there:
//! an older `peer revoke` does not know the journal's fence. This build recognises its own
//! versioned format, refuses a newer or incomplete one, and refuses an incompatible running
//! owner at the IPC handshake. It cannot stop an older executable that ignores the marker
//! and edits the roster. See `docs/p2p.md`.

use std::path::{Path, PathBuf};
use std::time::Duration;

// The private storage this module fronts. Nothing outside `peer_authority` can name these
// modules, their types, their paths or their functions: the compiler refuses the import
// (see `tests/trybuild/peer_authority/`). What leaves is re-exported below, by name, and
// is either a typed decision or a lock-scoped transaction.
//
// Under `cfg(test)` they are crate-visible so this crate's unit tests can reach them through
// `raw`; in every other build they are private.
#[cfg(not(test))]
mod legacy_provenance;
#[cfg(test)]
pub(crate) mod legacy_provenance;
#[cfg(not(test))]
mod migration;
#[cfg(test)]
pub(crate) mod migration;
// Planning of the move to journal-owned pairing authority (applied by `migration`).
mod migration_plan;
#[cfg(not(test))]
mod p2p_config;
#[cfg(test)]
pub(crate) mod p2p_config;
#[cfg(not(test))]
mod p2p_reach;
#[cfg(test)]
pub(crate) mod p2p_reach;
#[cfg(not(test))]
mod pair_journal;
#[cfg(test)]
pub(crate) mod pair_journal;
// The union of the two authority owners.
mod union;

use self::migration::MigrationState;
use self::p2p_config::{DecisionLock, P2pConfigWriteLock};
use self::pair_journal::{LedgerState, PairJournal as Journal};
use crate::domain::models::{P2pConfigState, PeerId, PeerReachState, PinnedKey, RelaySet};
use crate::domain::ports::PeerAddress;
use crate::domain::services::pairing::AuthorityTuple;
use crate::domain::services::peer_admission::RosterSource;
use crate::domain::services::peer_dial::{PeerDialRefusal, PeerDialVerdict, peer_dial_verdict};
use crate::infrastructure::paths::{workspace_p2p_config_path, workspace_p2p_reach_path};

pub use self::p2p_reach::{OwnerRouting, PeerDialMap, RouteClear};
#[cfg(target_os = "linux")]
pub use self::pair_journal::BoottimeClock;
use self::pair_journal::Snapshot;
pub(crate) use self::pair_journal::monotonic_reading;
pub use self::pair_journal::{JournalError, Known, RegistrarStore, RevokeOutcome, Saved};

/// The raw storage, by module, **for this crate's unit tests only**: a test seeds or
/// corrupts the files and locks the production boundary hides. It does not exist in any
/// build that is not `cfg(test)`, and the structural gate checks that.
#[cfg(test)]
pub(crate) mod raw {
    pub(crate) use super::{legacy_provenance, migration, p2p_config, p2p_reach, pair_journal};
}

/// The handle of the unit tests' storage-level journal: in test builds the typed handle
/// is the journal itself (see [`Pairings`]), so a test reaches its fault and clock hooks.
#[cfg(test)]
pub(crate) type PairJournal = Pairings;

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
    /// The migration to journal-owned authority: its record cannot be read, is incomplete
    /// for this identity, or holds it for the operator.
    Migration,
    /// The two owners name one alias with two keys, or one key under two aliases.
    Conflict,
    /// A revoke of this identity is recorded and its removal is still owed.
    Fence,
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
            JournalError::Conflict(_) => Component::Conflict,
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
    static WHILE_LOCKED: LazyLock<parking_lot::Mutex<HashMap<PathBuf, Hook>>> =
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

    /// Run `hook` (once) at the next decision on `workspace`, **while it still holds** the
    /// roster lock, after its join was read: the point at which the kernel's own lock table
    /// can be asked who holds the lock.
    pub(crate) fn while_locked(workspace: &Path, hook: impl Fn() + Send + Sync + 'static) {
        WHILE_LOCKED.lock().insert(key(workspace), Arc::new(hook));
    }

    pub(super) fn run_while_locked(config_path: &Path) {
        let hook = WHILE_LOCKED.lock().remove(config_path);
        if let Some(hook) = hook {
            hook();
        }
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
    let journal = Journal::for_workspace(workspace);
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
                migration: MigrationState::Absent,
            },
        })),
        Ok(DecisionLock::Held(lock)) => {
            #[cfg(test)]
            trace::bump(&config_path, |counts| counts.locks += 1);
            let decided = journal.decide_locked(&lock);
            #[cfg(test)]
            trace::run_while_locked(&config_path);
            match decided {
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

/// What `snapshot` says `peer` stands at (the snapshot was confirmed).
///
/// The union of the two owners: an operator pin of the roster, and a promoted pairing
/// joined to its own exact route. Unreadable components, a cross-source conflict naming the
/// peer, a held or incomplete migration and an owed revoke each answer *unknown*, for
/// exactly the identities they name; a pin or a pairing nothing names is decided on its own.
pub(crate) fn judge(snapshot: &Snapshot, peer: &PeerId) -> Standing {
    if let P2pConfigState::Malformed { reason } = &snapshot.config {
        return Standing::Unknown(Unconfirmed::new(Component::Roster, reason.clone()));
    }
    if let LedgerState::Unreadable(reason) = &snapshot.ledger {
        return Standing::Unknown(Unconfirmed::new(Component::Ledger, reason.clone()));
    }
    if let MigrationState::Unreadable(reason) = &snapshot.migration {
        return Standing::Unknown(Unconfirmed::new(Component::Migration, reason.clone()));
    }
    let operator = snapshot.operator_alias_of(peer);
    // Every identity this peer is named as, in either owner: a pairing's alias (joined to
    // its route or not) and the roster's. An undecided state on any of them is on the peer.
    let mut identities: Vec<String> = operator.iter().cloned().collect();
    if let LedgerState::Present(ledger) = &snapshot.ledger {
        identities.extend(
            ledger
                .grants()
                .filter(|grant| grant.remote == peer.as_str())
                .map(|grant| grant.alias.clone()),
        );
    }
    identities.sort();
    identities.dedup();
    if let Some(why) = snapshot.conflict_naming(peer) {
        return Standing::Unknown(Unconfirmed::new(Component::Conflict, why));
    }
    for alias in &identities {
        if let Some((component, why)) = snapshot.undecided(alias, peer.as_str()) {
            return Standing::Unknown(Unconfirmed::new(component, format!("{alias}: {why}")));
        }
    }
    if operator.is_none()
        && let Some(held) = snapshot.migration.held_naming(None, Some(peer.as_str()))
    {
        return Standing::Unknown(Unconfirmed::new(
            Component::Migration,
            format!(
                "{}: an earlier pairing of it is held for your decision ({})",
                held.alias, held.reason
            ),
        ));
    }
    // A promoted pairing whose agreed relay is saved in a route store that cannot be read
    // is unknown, not absent: its exact route cannot be joined.
    if matches!(snapshot.reach, PeerReachState::Malformed { .. })
        && let LedgerState::Present(ledger) = &snapshot.ledger
        && let Some(grant) = ledger
            .committed()
            .find(|grant| grant.remote == peer.as_str() && grant.relay.is_some())
        && let PeerReachState::Malformed { reason } = &snapshot.reach
    {
        return Standing::Unknown(Unconfirmed::new(
            Component::Routes,
            format!(
                "{}: the saved routes cannot be read ({reason})",
                grant.alias
            ),
        ));
    }
    let pairing = snapshot
        .promoted()
        .filter(|grant| grant.remote == peer.as_str())
        .max_by_key(|grant| grant.generation);
    match (pairing, operator) {
        (Some(grant), _) => Standing::Pairing {
            alias: grant.alias.clone(),
            tuple: Box::new(grant.tuple()),
        },
        (None, Some(alias)) => match peer_dial_verdict(peer, &snapshot.config) {
            PeerDialVerdict::Refuse(refusal) => Standing::Absent(refusal),
            PeerDialVerdict::Admit => Standing::Independent { alias },
        },
        (None, None) => Standing::Absent(match peer_dial_verdict(peer, &snapshot.config) {
            PeerDialVerdict::Refuse(refusal) => refusal,
            PeerDialVerdict::Admit => PeerDialRefusal::NotAllowlisted {
                peer_id: peer.clone(),
            },
        }),
    }
}

/// [`judge`] for a snapshot whose barrier could **not** be taken: nothing visible is
/// durable, so the only answer that can be given from it is a refusal (a peer the visible
/// roster does not admit); every admission, a pin's included, is unknown.
pub(crate) fn judge_unconfirmed(why: &Unconfirmed, visible: &Snapshot, peer: &PeerId) -> Standing {
    if let LedgerState::Unreadable(reason) = &visible.ledger {
        return Standing::Unknown(Unconfirmed::new(Component::Ledger, reason.clone()));
    }
    if let MigrationState::Unreadable(reason) = &visible.migration {
        return Standing::Unknown(Unconfirmed::new(Component::Migration, reason.clone()));
    }
    if let P2pConfigState::Malformed { reason } = &visible.config {
        return Standing::Unknown(Unconfirmed::new(Component::Roster, reason.clone()));
    }
    let alias = visible.operator_alias_of(peer);
    let claimed_by_ledger = match &visible.ledger {
        LedgerState::Present(ledger) => ledger.grants().any(|grant| {
            grant.remote == peer.as_str() || alias.as_deref() == Some(grant.alias.as_str())
        }),
        _ => false,
    };
    let claimed_by_migration = visible
        .migration
        .held_naming(alias.as_deref(), Some(peer.as_str()))
        .is_some()
        || alias
            .as_deref()
            .is_some_and(|alias| visible.migration.names(alias, peer.as_str()));
    if claimed_by_ledger || claimed_by_migration {
        return Standing::Unknown(why.clone());
    }
    // A pin the visible roster shows cannot be admitted on a barrier that failed: the
    // rename that wrote it (or removed another) may not be durable, and a revoke's owed
    // removal is only known from the ledger that could not be confirmed. Only a refusal
    // is safe to give from what is merely visible.
    match peer_dial_verdict(peer, &visible.config) {
        PeerDialVerdict::Refuse(refusal) => Standing::Absent(refusal),
        PeerDialVerdict::Admit => Standing::Unknown(why.clone()),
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

/// Whether the operator roster file carries the top-level key `key`. Names only: nothing the
/// key holds is read as anything, and an unreadable or absent roster has none.
#[must_use]
pub fn roster_has_root_key(workspace: &Path, key: &str) -> bool {
    std::fs::read_to_string(workspace_p2p_config_path(workspace))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|value| value.get(key).is_some())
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

/// The pairing `peer` stands at as `(alias, generation)`: exactly the union decision
/// ([`standing`]) says [`Standing::Pairing`]. A peer that is only the operator's own pin, one
/// whose identity a conflict, a held migration entry or an owed revoke leaves unknown, or one
/// whose exact route is not joined is not a pairing here, and nothing about the answer is
/// cached.
#[must_use]
pub fn paired_with(workspace: &Path, peer: &PeerId) -> Option<(String, u64)> {
    match standing(workspace, peer) {
        Standing::Pairing { alias, tuple } => Some((alias, tuple.generation)),
        _ => None,
    }
}

/// Whether the promoted pairing named by exactly `tuple` stands now.
#[must_use]
pub fn is_current(workspace: &Path, tuple: &AuthorityTuple) -> bool {
    matches!(gather(workspace), Gathered::Confirmed(confirmed)
        if confirmed.snapshot.current(tuple).is_some())
}

/// What, if anything, in `snapshot` could not be read (and so could be hiding a pairing).
fn unreadable_component(snapshot: &Snapshot) -> Option<String> {
    match (
        &snapshot.ledger,
        &snapshot.config,
        &snapshot.reach,
        &snapshot.migration,
    ) {
        (LedgerState::Unreadable(reason), ..) => Some(reason.clone()),
        (_, P2pConfigState::Malformed { reason }, ..) => Some(reason.clone()),
        (.., PeerReachState::Malformed { reason }, _) => Some(reason.clone()),
        (.., MigrationState::Unreadable(reason)) => Some(reason.clone()),
        _ => None,
    }
}

/// Whether `key` is the endpoint key that derives `peer`: the authenticated identity is the key
/// itself, so a workspace-journal grant that names one peer's identity and another's key is not
/// a grant of the protected consent of either.
fn key_derives(key: &crate::domain::services::pairing::PublicKey, peer: &PeerId) -> bool {
    PeerId::from_public_key(&key.0).is_ok_and(|derived| &derived == peer)
}

/// The pairing that is authority now with `peer`, only while its recorded key really is
/// `peer`'s.
fn bound_grant<'a>(
    snapshot: &'a Snapshot,
    peer: &PeerId,
) -> Option<&'a crate::domain::services::pairing::Grant> {
    snapshot
        .promoted_for(peer)
        .filter(|grant| key_derives(&grant.key, peer))
}

/// Whether the operator's conversation consent stands for `peer` in `workspace`: the pairing
/// that is authority now with that peer is a grant of some ceremony, and the tool-protected
/// consent record of **that ceremony, for that exact endpoint key and this workspace**, exists
/// (see [`crate::adapters::conversation::consent`]). The journal alone is never enough: a
/// forged or edited journal names no consent record into being, and a ceremony copied onto
/// another peer's key does not match the key the record was made for.
#[must_use]
pub fn talk_consent(
    workspace: &Path,
    peer: &PeerId,
    store: &crate::adapters::conversation::consent::ConsentStore,
) -> bool {
    match gather(workspace) {
        Gathered::Confirmed(confirmed) => bound_grant(&confirmed.snapshot, peer)
            .is_some_and(|grant| store.holds(workspace, &grant.ceremony, &grant.key)),
        _ => false,
    }
}

/// Whether the pairing record of `peer` is bound and its consent record cannot be read (an
/// I/O error, not absence): the state that asks the operator rather than refuses the peer. It
/// grants nothing: the policy holds the peer's messages and the writer's card is asked.
#[must_use]
pub fn talk_unreadable(
    workspace: &Path,
    peer: &PeerId,
    store: &crate::adapters::conversation::consent::ConsentStore,
) -> bool {
    match gather(workspace) {
        Gathered::Confirmed(confirmed) => {
            bound_grant(&confirmed.snapshot, peer).is_some_and(|grant| {
                matches!(
                    store.record_state(workspace, &grant.ceremony, &grant.key),
                    crate::adapters::conversation::consent::Record::Unreadable(_)
                )
            })
        }
        _ => false,
    }
}

/// Whether the operator's `t` still stands for `peer` in `workspace`: [`talk_consent`], and not
/// withdrawn by `team untrust`. This, and only this, lets the writer's sender-consent card be
/// skipped for the peer's conversation messages.
#[must_use]
pub fn talk_standing(
    workspace: &Path,
    peer: &PeerId,
    store: &crate::adapters::conversation::consent::ConsentStore,
) -> bool {
    match gather(workspace) {
        Gathered::Confirmed(confirmed) => bound_grant(&confirmed.snapshot, peer)
            .is_some_and(|grant| store.stands(workspace, &grant.ceremony, &grant.key)),
        _ => false,
    }
}

/// Whether `workspace` has a pairing, standing or being brought up now, that carries consent:
/// the question that decides whether a daemon composes conversation at all. It names no peer
/// and grants no peer anything.
#[must_use]
pub fn talk_consent_exists(
    workspace: &Path,
    store: &crate::adapters::conversation::consent::ConsentStore,
) -> bool {
    let now = Journal::for_workspace(workspace).clock_reading();
    match gather(workspace) {
        Gathered::Confirmed(confirmed) => confirmed
            .snapshot
            .consent_candidates(&now)
            .iter()
            .filter(|grant| {
                PeerId::parse(&grant.remote).is_ok_and(|peer| key_derives(&grant.key, &peer))
            })
            .any(|grant| {
                !matches!(
                    store.record_state(workspace, &grant.ceremony, &grant.key),
                    crate::adapters::conversation::consent::Record::Absent
                        | crate::adapters::conversation::consent::Record::Invalid
                )
            }),
        _ => false,
    }
}

/// The peers `workspace`'s operator said `t` to at their current pairing and has not withdrawn
/// it for, with their aliases: exactly the peers for which [`talk_standing`] holds. Asked afresh; an unreadable pairing
/// record names none.
#[must_use]
pub fn talk_peers(
    workspace: &Path,
    store: &crate::adapters::conversation::consent::ConsentStore,
) -> Vec<(String, PeerId)> {
    // A read-only command on a workspace that never paired writes nothing, not even the lock.
    if !Pairings::for_workspace(workspace).exists() {
        return Vec::new();
    }
    let Gathered::Confirmed(confirmed) = gather(workspace) else {
        return Vec::new();
    };
    let mut found: Vec<(String, PeerId)> = Vec::new();
    for grant in confirmed.snapshot.promoted() {
        let Ok(peer) = PeerId::parse(&grant.remote) else {
            continue;
        };
        if found.iter().any(|(_, known)| known == &peer) {
            continue;
        }
        if bound_grant(&confirmed.snapshot, &peer)
            .is_some_and(|current| store.stands(workspace, &current.ceremony, &current.key))
        {
            found.push((grant.alias.clone(), peer));
        }
    }
    found
}

/// The peer a promoted pairing of `workspace` names `target` for: its local alias or its peer
/// id. `None` when no pairing stands under that name or the record cannot be read.
#[must_use]
pub fn paired_peer(workspace: &Path, target: &str) -> Option<PeerId> {
    if !Pairings::for_workspace(workspace).exists() {
        return None;
    }
    let Gathered::Confirmed(confirmed) = gather(workspace) else {
        return None;
    };
    confirmed
        .snapshot
        .promoted()
        .find(|grant| grant.alias == target || grant.remote == target)
        .and_then(|grant| PeerId::parse(&grant.remote).ok())
}

/// Withdraw the operator's `t` for `peer` (`team untrust`): the consent record of the pairing
/// that is authority now is replaced by its withdrawal, so the next conversation message of that
/// peer raises the writer's card again. The pairing's policy grant is as `t` gave it. `Ok(true)`
/// when a consent stood and is withdrawn, `Ok(false)` when none stood (nothing changes).
///
/// # Errors
///
/// The pairing record cannot be read, or the consent record still stands after the attempt.
pub fn withdraw_talk_consent(
    workspace: &Path,
    peer: &PeerId,
    store: &crate::adapters::conversation::consent::ConsentStore,
) -> Result<bool, String> {
    if !Pairings::for_workspace(workspace).exists() {
        return Ok(false);
    }
    let Gathered::Confirmed(confirmed) = gather(workspace) else {
        return Err("the pairing record cannot be read".to_owned());
    };
    let Some(grant) = bound_grant(&confirmed.snapshot, peer) else {
        // No pairing is found: that is "nothing stands" only when every component that could
        // hide one was readable. A ledger, roster, route or migration that cannot be read
        // names no pairing, and repairing it would bring an unwithdrawn `t` back.
        return match unreadable_component(&confirmed.snapshot) {
            Some(why) => Err(format!("the pairing record cannot be read ({why})")),
            None => Ok(false),
        };
    };
    store.withdraw(workspace, &grant.ceremony, &grant.key)
}

/// [`withdraw_talk_consent`] against the daemon's standard consent store. With no store there
/// is no consent to withdraw.
///
/// # Errors
///
/// As [`withdraw_talk_consent`].
pub fn withdraw_talk_standard(workspace: &Path, peer: &PeerId) -> Result<bool, String> {
    match crate::adapters::conversation::consent::ConsentStore::standard() {
        Some(store) => withdraw_talk_consent(workspace, peer, &store),
        None => Ok(false),
    }
}

/// [`talk_peers`] against the daemon's standard consent store.
#[must_use]
pub fn talk_peers_standard(workspace: &Path) -> Vec<(String, PeerId)> {
    crate::adapters::conversation::consent::ConsentStore::standard()
        .map(|store| talk_peers(workspace, &store))
        .unwrap_or_default()
}

/// What `team untrust` did, each independent outcome apart: the journaled standing consent it
/// revoked, the conversation consent it withdrew, whether an interaction override in the
/// operator's own policy still grants consent, and what failed.
#[derive(Debug, Default)]
pub struct UntrustOutcome {
    pub revoked: bool,
    pub withdrawn: bool,
    pub override_remains: bool,
    pub failures: Vec<String>,
}

/// The `team untrust` answer: `Ok` when nothing failed (naming what changed, or that nothing
/// did), `Err` naming every failure and what was done all the same.
///
/// # Errors
///
/// At least one independent step failed.
pub fn untrust_report(
    alias: &str,
    sender: &PeerId,
    outcome: &UntrustOutcome,
) -> Result<String, String> {
    let mut lines: Vec<String> = Vec::new();
    if outcome.revoked {
        lines.push(format!(
            "Revoked trust for {alias} ({sender}). Future tasks require consent."
        ));
    }
    if outcome.withdrawn {
        lines.push(if outcome.revoked {
            "Withdrew the conversation consent given at pairing: its conversation messages no longer skip your sender card."
                .to_owned()
        } else {
            format!(
                "Withdrew the conversation consent given at pairing for {alias} ({sender}): its \
                 conversation messages no longer skip your sender card."
            )
        });
    }
    if lines.is_empty() && outcome.failures.is_empty() {
        lines.push(format!(
            "No active grant for {alias} ({sender}); nothing changed."
        ));
    }
    if outcome.override_remains {
        lines.push(format!(
            "An interaction override in your own policy still grants consent for {alias}; \
             remove it there to ask again."
        ));
    }
    if outcome.failures.is_empty() {
        return Ok(lines.join("\n"));
    }
    for failure in &outcome.failures {
        lines.push(format!("FAILED: {failure}"));
    }
    Err(lines.join("\n"))
}

/// The sync of the directory of `path`, as the pairing journal's own writes do it.
///
/// # Errors
///
/// The directory could not be synced.
pub fn sync_directory_of(path: &Path) -> Result<(), String> {
    self::p2p_config::sync_directory_of(path)
}

/// Every ceremony the pairing ledger holds for `peer` (any state, ended ones too) with its
/// key: the exact records a revoke or a replacing pairing has to retire.
///
/// # Errors
///
/// The pairing record cannot be read: nothing can then be named.
pub fn ceremonies_of(
    workspace: &Path,
    peer: &PeerId,
) -> Result<
    Vec<(
        crate::domain::services::pairing::CeremonyId,
        crate::domain::services::pairing::PublicKey,
    )>,
    String,
> {
    if !Pairings::for_workspace(workspace).exists() {
        return Ok(Vec::new());
    }
    let Gathered::Confirmed(confirmed) = gather(workspace) else {
        return Err("the pairing record cannot be confirmed".to_owned());
    };
    if let Some(why) = unreadable_component(&confirmed.snapshot) {
        return Err(format!("the pairing record cannot be read ({why})"));
    }
    Ok(confirmed
        .snapshot
        .grants_ledger()
        .map(|ledger| {
            ledger
                .grants()
                .filter(|grant| grant.remote == peer.as_str())
                .map(|grant| (grant.ceremony, grant.key))
                .collect()
        })
        .unwrap_or_default())
}

/// Every ceremony the pairing ledger holds as ended (cancelled), with its key: what an earlier
/// revoke that could not finish retiring records left owed.
///
/// # Errors
///
/// The pairing record cannot be read.
pub fn ended_ceremonies(
    workspace: &Path,
) -> Result<
    Vec<(
        crate::domain::services::pairing::CeremonyId,
        crate::domain::services::pairing::PublicKey,
    )>,
    String,
> {
    if !Pairings::for_workspace(workspace).exists() {
        return Ok(Vec::new());
    }
    let Gathered::Confirmed(confirmed) = gather(workspace) else {
        return Err("the pairing record cannot be confirmed".to_owned());
    };
    if let Some(why) = unreadable_component(&confirmed.snapshot) {
        return Err(format!("the pairing record cannot be read ({why})"));
    }
    Ok(confirmed
        .snapshot
        .grants_ledger()
        .map(|ledger| {
            ledger
                .grants()
                .filter(|grant| {
                    grant.state == crate::domain::services::pairing::GrantState::Cancelled
                })
                .map(|grant| (grant.ceremony, grant.key))
                .collect()
        })
        .unwrap_or_default())
}

/// End, durably, the records of ended pairings (a revoke): exactly the `named` ceremonies (by
/// name, unread), and for the revoked peer's own `scan_keys` any readable record naming the key.
/// Another peer's records, readable or not, are never touched, and neither is a live pairing's
/// record of a key only an ended ceremony shared.
///
/// # Errors
///
/// A record could not be removed or the removal not synced.
pub fn end_revoked_consent(
    workspace: &Path,
    named: &[crate::domain::services::pairing::CeremonyId],
    scan_keys: &[crate::domain::services::pairing::PublicKey],
) -> Result<(), String> {
    let Some(store) = crate::adapters::conversation::consent::ConsentStore::standard() else {
        return Ok(());
    };
    store.end_records(workspace, named, None, None)?;
    for key in scan_keys {
        store.end_records(workspace, &[], Some(key), None)?;
    }
    Ok(())
}

/// A pairing of `ceremony` with the peer holding `key` was seen to succeed: end every other
/// record of that peer key **before** the new grant counts for consent, then (for a `t`) make
/// this ceremony's candidate the standing record. When the earlier records cannot be ended
/// durably the peer is left withdrawn (its messages ask), never consenting.
///
/// # Errors
///
/// Anything that is not fully done; the pairing itself stands, and the text says what the
/// operator has to expect.
pub fn finish_talk_consent(
    workspace: &Path,
    ceremony: &crate::domain::services::pairing::CeremonyId,
    key: &crate::domain::services::pairing::PublicKey,
    talk: bool,
) -> Result<(), String> {
    let Some(store) = crate::adapters::conversation::consent::ConsentStore::standard() else {
        return Ok(());
    };
    let ended = PeerId::from_public_key(&key.0)
        .map_err(|error| error.to_string())
        .and_then(|peer| ceremonies_of(workspace, &peer))
        .and_then(|all| {
            let others: Vec<_> = all
                .into_iter()
                .filter(|(c, _)| c != ceremony)
                .map(|(c, _)| c)
                .collect();
            store.end_records(workspace, &others, Some(key), Some(ceremony))
        });
    match (ended, talk) {
        (Ok(()), true) => store.stand(workspace, ceremony, key),
        (Ok(()), false) => Ok(()),
        (Err(error), true) => {
            let _ = store.stand_withdrawn(workspace, ceremony, key);
            Err(format!(
                "an earlier consent for this peer could not be ended ({error})"
            ))
        }
        (Err(error), false) => Err(format!(
            "an earlier consent for this peer could not be ended ({error})"
        )),
    }
}

/// Remove this ceremony's own candidate (a pairing that did not succeed), and nothing else.
pub fn discard_talk_candidate(
    workspace: &Path,
    ceremony: &crate::domain::services::pairing::CeremonyId,
    key: &crate::domain::services::pairing::PublicKey,
) {
    if let Some(store) = crate::adapters::conversation::consent::ConsentStore::standard() {
        let _ = store.discard_candidate(workspace, ceremony, key);
    }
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
    Journal::for_workspace(workspace).proving_lease(ceremony)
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
    Journal::for_workspace(workspace).proving_grant(ceremony)
}

/// Whether a live probe-only grant names `peer` (a liveness probe may be answered; no
/// frame is admitted by it).
#[must_use]
pub fn proving_peer(workspace: &Path, peer: &PeerId) -> bool {
    Journal::for_workspace(workspace).proving_peer(peer)
}

/// The one operator notice about an earlier build's unresolved pairing, if any.
#[must_use]
pub fn legacy_notice(workspace: &Path) -> Option<String> {
    Journal::for_workspace(workspace).legacy_notice()
}

/// What a ceremony has durably left on this machine, from one confirmed join.
#[must_use]
pub fn saved(pairings: &Pairings, grant: &crate::domain::services::pairing::Grant) -> Saved {
    pairings.0.saved(grant)
}

/// The roster lock **and** one confirmed join taken under it, for a caller that must keep
/// the lock until it has acted on what it read (the owner's handoff).
pub(crate) fn hold_join(workspace: &Path) -> Result<(P2pConfigWriteLock, HeldJoin), JournalError> {
    let (lock, snapshot) = Journal::for_workspace(workspace).hold_snapshot()?;
    Ok((lock, HeldJoin(snapshot)))
}

/// The one confirmed join [`hold_join`] took, as much of it as the handoff may ask: which
/// pairing stands, and the exact route it is joined to. The join itself (the raw files'
/// state) never leaves this module.
pub(crate) struct HeldJoin(Snapshot);

/// What a held join says about the pairing a handoff means to install: the one typed
/// answer (current, not current, or unknown) the owner's handoff and its readiness
/// question both give.
pub(crate) enum HeldPairing {
    /// A promoted pairing joined to its exact route, with no conflict, hold or owed fence.
    Current {
        /// Its exact tuple.
        tuple: AuthorityTuple,
        /// The saved route's address.
        address: crate::domain::ports::PeerAddress,
    },
    /// No such pairing stands (replaced, revoked, its route changed or gone).
    NotCurrent,
    /// A pairing of that name or tuple exists, but a conflict across the owners, a held or
    /// incomplete migration, an owed revoke or a component that cannot be read leaves
    /// whether it stands unknown: neither installed nor reported absent.
    Unknown(String),
}

impl HeldJoin {
    /// The pairing for exactly `expected`, or the alias's current one when none is named.
    pub(crate) fn pairing(&self, expected: Option<&AuthorityTuple>, alias: &str) -> HeldPairing {
        let snapshot = &self.0;
        if let Some(why) = snapshot.unreadable() {
            return HeldPairing::Unknown(why);
        }
        let Some(grant) = snapshot.committed_matching(expected, alias) else {
            return HeldPairing::NotCurrent;
        };
        if let Some(why) = snapshot.blocked(&grant.alias, &grant.remote) {
            return HeldPairing::Unknown(why);
        }
        match snapshot
            .joined_to_route(grant)
            .then(|| snapshot.route_of(grant))
            .flatten()
        {
            Some(reach) => HeldPairing::Current {
                tuple: grant.tuple(),
                address: reach.address.clone(),
            },
            None => HeldPairing::NotCurrent,
        }
    }
}

/// Whether `peer` is admitted and by which saved route, from **one** confirmed join: the
/// final probe credit's question, so admission and the route it credits can never be two
/// decisions. `None`: not admitted (unknown included). `Some(None)`: admitted with no
/// saved route to compare.
#[must_use]
pub fn admitted_route(workspace: &Path, peer: &PeerId) -> Option<Option<CurrentRoute>> {
    let gathered = gather(workspace);
    let view = gathered.view().ok()?;
    (view.standing(peer).verdict() == PeerDialVerdict::Admit).then(|| route_in(&view, peer))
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

/// The operator's own pin of `key` under `alias` in the roster at `config_path`: one
/// roster-locked transaction that settles every owed revoke first and refuses a collision
/// with the pairing journal (the alias naming another key there, the key under another
/// alias, or a held migration entry). The same alias and key as a pairing's is accepted:
/// two independent owners.
///
/// # Errors
///
/// The reason; nothing was written.
pub fn pin(config_path: &Path, alias: &str, key: &PinnedKey) -> Result<(), String> {
    let reach_path = config_path.with_file_name("p2p-reach.json");
    Journal::for_paths(config_path, &reach_path)
        .pin_operator(alias, key)
        .map_err(|error| error.to_string())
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

// ── the pairing ceremony's handle ────────────────────────────────────────────

/// One endpoint's pairing handle: the ceremony's lock-scoped transactions and nothing else.
///
/// Each method is one transaction under the roster lock, with the barrier, the owed
/// migration, recovery and the union rules inside it. It exposes no storage type, no path
/// and no raw read: what a caller may learn about authority it learns from the decisions
/// above. The pairing journal behind it cannot be named outside this module.
#[derive(Debug, Clone)]
pub struct Pairings(Journal);

impl Pairings {
    /// The pairing handle of `workspace`.
    #[must_use]
    pub fn for_workspace(workspace: &Path) -> Self {
        Self(Journal::for_workspace(workspace))
    }

    /// Whether any pairing state was ever recorded here.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.0.exists()
    }

    /// Record a pending grant **before** the local *yes* is sent.
    ///
    /// # Errors
    ///
    /// The state cannot be read, confirmed durable or written.
    pub fn begin_pending(
        &self,
        ceremony: crate::domain::services::pairing::CeremonyId,
        alias: &str,
        remote: crate::domain::services::pairing::PublicKey,
    ) -> Result<(), JournalError> {
        self.0.begin_pending(ceremony, alias, remote)
    }

    /// [`Self::begin_pending`] for a peer reached through `relay`.
    ///
    /// # Errors
    ///
    /// The state cannot be read, confirmed durable or written.
    pub fn begin_pending_routed(
        &self,
        ceremony: crate::domain::services::pairing::CeremonyId,
        alias: &str,
        remote: crate::domain::services::pairing::PublicKey,
        relay: Option<String>,
    ) -> Result<(), JournalError> {
        self.0.begin_pending_routed(ceremony, alias, remote, relay)
    }

    /// Make the grant probe-only and propose its route revision; `None` when the union
    /// refuses the peer (the roster, another pairing or a held entry names its alias or
    /// key differently: the grant ends).
    ///
    /// # Errors
    ///
    /// The state cannot be read, confirmed durable or written.
    pub fn begin_proving(
        &self,
        ceremony: &crate::domain::services::pairing::CeremonyId,
    ) -> Result<Option<crate::domain::services::pairing::Grant>, JournalError> {
        self.0.begin_proving(ceremony)
    }

    /// Promote a probe-only grant on evidence bound to its exact tuple.
    ///
    /// # Errors
    ///
    /// The ledger refused the evidence, or the state cannot be read, confirmed durable or
    /// written.
    pub fn promote(
        &self,
        proof: &crate::domain::services::pairing::Proof,
    ) -> Result<crate::domain::services::pairing::GrantState, JournalError> {
        self.0.promote(proof)
    }

    /// End a live grant. Never removes a committed pairing, a pin or a route.
    ///
    /// # Errors
    ///
    /// The state cannot be read, confirmed durable or written.
    pub fn cancel(
        &self,
        ceremony: &crate::domain::services::pairing::CeremonyId,
    ) -> Result<(), JournalError> {
        self.0.cancel(ceremony)
    }

    /// One grant, for status.
    ///
    /// # Errors
    ///
    /// The ledger cannot be read.
    pub fn grant(
        &self,
        ceremony: &crate::domain::services::pairing::CeremonyId,
    ) -> Result<Option<crate::domain::services::pairing::Grant>, JournalError> {
        self.0.grant(ceremony)
    }

    /// Complete the migration, interrupted revokes and proven promotions.
    ///
    /// # Errors
    ///
    /// The state cannot be read, confirmed durable or written.
    pub fn recover(&self) -> Result<(), JournalError> {
        self.0.recover()
    }

    /// Start-up: finish what is owed first, then say whether a pairing stands.
    #[must_use]
    pub fn recover_at_start(&self) -> bool {
        self.0.recover_at_start()
    }

    /// `rustain peer revoke`: resolve `target` against the union, fence, and remove both
    /// owners; see [`RevokeOutcome`].
    ///
    /// # Errors
    ///
    /// The state cannot be read, confirmed durable or written; part of the removal may
    /// then be owed and the same command settles it.
    pub fn revoke(&self, target: &str) -> Result<RevokeOutcome, JournalError> {
        self.0.revoke(target)
    }

    /// Whether a live probe-only grant names `peer`.
    #[must_use]
    pub fn proving_peer(&self, peer: &PeerId) -> bool {
        self.0.proving_peer(peer)
    }

    /// The clock a grant's deadline is measured on.
    #[must_use]
    pub(crate) fn clock_reading(&self) -> crate::domain::services::pairing::ClockReading {
        self.0.clock_reading()
    }
}

/// In test builds the typed handle reaches the storage-level journal's hooks (clock, fault
/// injection, the one-call commit), which production cannot.
#[cfg(test)]
impl std::ops::Deref for Pairings {
    type Target = Journal;

    fn deref(&self) -> &Journal {
        &self.0
    }
}

#[cfg(test)]
impl Pairings {
    /// The evidence a probe through the grant's agreed relay would produce.
    pub(crate) fn proof_for(
        grant: &crate::domain::services::pairing::Grant,
    ) -> crate::domain::services::pairing::Proof {
        Journal::proof_for(grant)
    }

    /// The handle beside a roster and a reach store a test names by path.
    pub(crate) fn for_paths(config_path: &Path, reach_path: &Path) -> Self {
        Self(Journal::for_paths(config_path, reach_path))
    }
}

// ── the union, as one effective list ─────────────────────────────────────────

/// One entry of the effective list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectivePeer {
    /// The alias.
    pub alias: String,
    /// The key it names, when the owner records one.
    pub key: Option<PinnedKey>,
    /// Its identity.
    pub peer_id: Option<PeerId>,
    /// Who names it.
    pub source: RosterSource,
    /// Why it cannot be used or credited now (a conflict, a held migration entry, an
    /// owed revoke, an unconfirmed component), in words; `None` when it is decided.
    pub unresolved: Option<String>,
}

/// The effective list of a workspace: the union of the operator roster and the current
/// pairings, in the four states a surface distinguishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectivePeers {
    /// No roster and no pairing.
    Absent,
    /// A roster with no entry and no pairing.
    Empty,
    /// Something needed to build the list cannot be read.
    Unreadable(String),
    /// The entries.
    Populated(Vec<EffectivePeer>),
}

/// The key of a pairing, as the roster's pinned-key form.
fn pairing_key(grant: &crate::domain::services::pairing::Grant) -> Option<PinnedKey> {
    use base64::Engine as _;
    let x = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(grant.key.0);
    PinnedKey::parse("EdDSA", x, None).ok()
}

/// The effective list from one confirmed join (or, where the barrier failed, the visible
/// one with everything a pairing or a migration claims marked unresolved).
#[must_use]
pub fn effective_peers(workspace: &Path) -> EffectivePeers {
    let gathered = gather(workspace);
    let view = match gathered.view() {
        Ok(view) => view,
        Err(why) => return EffectivePeers::Unreadable(why.to_string()),
    };
    let snapshot = view.snapshot();
    if let Some(reason) = snapshot.unreadable_for_list() {
        return EffectivePeers::Unreadable(reason);
    }
    let mut rows: Vec<EffectivePeer> = Vec::new();
    if let P2pConfigState::Present(peers) = &snapshot.config {
        for peer in peers {
            let peer_id = peer.pinned_identity();
            let unresolved = peer_id.as_ref().and_then(|id| match view.standing(id) {
                Standing::Unknown(why) => Some(why.to_string()),
                _ => None,
            });
            rows.push(EffectivePeer {
                alias: peer.id.clone(),
                key: peer.pinned_key.clone(),
                peer_id,
                source: RosterSource::Operator,
                unresolved,
            });
        }
    }
    if let LedgerState::Present(ledger) = &snapshot.ledger {
        let mut pairings: Vec<&crate::domain::services::pairing::Grant> = ledger
            .committed()
            .filter(|grant| snapshot.joined_to_route(grant))
            .collect();
        pairings.sort_by(|a, b| a.alias.cmp(&b.alias));
        for grant in pairings {
            let peer_id = PeerId::parse(&grant.remote).ok();
            let unresolved = peer_id.as_ref().and_then(|id| match view.standing(id) {
                Standing::Unknown(why) => Some(why.to_string()),
                _ => None,
            });
            match rows
                .iter_mut()
                .find(|row| row.alias == grant.alias && row.peer_id.as_ref() == peer_id.as_ref())
            {
                Some(row) => {
                    row.source = RosterSource::Both;
                    row.unresolved = row.unresolved.take().or(unresolved);
                }
                None => rows.push(EffectivePeer {
                    alias: grant.alias.clone(),
                    key: pairing_key(grant),
                    peer_id,
                    source: RosterSource::Pairing,
                    unresolved,
                }),
            }
        }
    }
    if rows.is_empty() {
        return match &snapshot.config {
            P2pConfigState::Absent => EffectivePeers::Absent,
            _ => EffectivePeers::Empty,
        };
    }
    EffectivePeers::Populated(rows)
}

impl EffectivePeers {
    /// The roster view the surfaces render.
    #[must_use]
    pub fn into_roster(self) -> crate::domain::services::peer_admission::PeerRoster {
        use crate::domain::services::peer_admission::{PeerRoster, PeerRosterRow};
        match self {
            Self::Absent => PeerRoster::Absent,
            Self::Empty => PeerRoster::Empty,
            Self::Unreadable(reason) => PeerRoster::Unreadable { reason },
            Self::Populated(rows) => PeerRoster::Populated(
                rows.into_iter()
                    .map(|row| PeerRosterRow {
                        alias: row.alias,
                        peer_id: row.peer_id,
                        source: row.source,
                        unresolved: row.unresolved,
                    })
                    .collect(),
            ),
        }
    }
}

/// How an alias resolves in the union.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AliasResolution {
    /// One peer, decided.
    Peer(PeerId),
    /// Nothing names the alias.
    UnknownAlias,
    /// The roster has the alias with no usable key.
    Unpinned,
    /// The alias cannot be resolved: a source cannot be read, or the sources disagree
    /// about it (the reason names them).
    Unresolved(String),
}

/// Resolve `alias` through the union: the one lookup `peer ping`, `probe` and `share` use,
/// so no second alias-only roster lookup can substitute for the decision.
#[must_use]
pub fn resolve_alias(workspace: &Path, alias: &str) -> AliasResolution {
    let rows = match effective_peers(workspace) {
        EffectivePeers::Absent | EffectivePeers::Empty => return AliasResolution::UnknownAlias,
        EffectivePeers::Unreadable(reason) => return AliasResolution::Unresolved(reason),
        EffectivePeers::Populated(rows) => rows,
    };
    let named: Vec<&EffectivePeer> = rows.iter().filter(|row| row.alias == alias).collect();
    if let Some(reason) = named.iter().find_map(|row| row.unresolved.clone()) {
        return AliasResolution::Unresolved(reason);
    }
    match named.as_slice() {
        [] => AliasResolution::UnknownAlias,
        [row] => row
            .peer_id
            .clone()
            .map_or(AliasResolution::Unpinned, AliasResolution::Peer),
        _ => AliasResolution::Unresolved(format!(
            "{alias:?} names more than one peer across the operator roster and the pairings"
        )),
    }
}

/// What `peer revoke <target>` would remove, from the union as it is now (the transaction
/// resolves again under the lock): used to record the revocation before it is made.
#[must_use]
pub fn revoke_target(
    workspace: &Path,
    target: &str,
) -> crate::domain::services::peer_admission::PeerRevokeVerdict {
    use crate::domain::services::peer_admission::PeerRevokeVerdict;
    // A fence an earlier revoke recorded and could not finish names the target too: the
    // same command completes it, so it is never "nothing recorded".
    if let Gathered::Confirmed(confirmed) = gather(workspace)
        && let LedgerState::Present(ledger) = &confirmed.snapshot.ledger
        && let Some(fence) = ledger
            .revoking()
            .iter()
            .find(|f| f.alias.as_deref() == Some(target) || f.peer.as_deref() == Some(target))
    {
        let alias = fence.alias.clone().unwrap_or_else(|| target.to_owned());
        let peer_id = fence.peer.as_deref().and_then(|id| PeerId::parse(id).ok());
        let listed = matches!(
            effective_peers(workspace),
            EffectivePeers::Populated(rows)
                if rows.iter().any(|row| row.alias == target
                    || row.peer_id.as_ref().is_some_and(|id| id.as_str() == target))
        );
        if !listed {
            return PeerRevokeVerdict::Remove { alias, peer_id };
        }
    }
    let rows = match effective_peers(workspace) {
        EffectivePeers::Absent | EffectivePeers::Empty => {
            return PeerRevokeVerdict::NothingRecorded;
        }
        EffectivePeers::Unreadable(reason) => {
            return PeerRevokeVerdict::RefuseUnreadable { reason };
        }
        EffectivePeers::Populated(rows) => rows,
    };
    let by_alias: Vec<&EffectivePeer> = rows.iter().filter(|row| row.alias == target).collect();
    let by_key: Vec<&EffectivePeer> = rows
        .iter()
        .filter(|row| row.peer_id.as_ref().is_some_and(|id| id.as_str() == target))
        .collect();
    let mut identities: Vec<&Option<PeerId>> = by_alias.iter().map(|row| &row.peer_id).collect();
    identities.sort();
    identities.dedup();
    if identities.len() > 1
        || (!by_alias.is_empty()
            && !by_key.is_empty()
            && by_key.iter().any(|row| row.alias != target))
    {
        return PeerRevokeVerdict::Ambiguous {
            reason: format!(
                "{target:?} names more than one peer; revoke the one you mean by its full key"
            ),
        };
    }
    let hit = rows.iter().find(|row| {
        row.alias == target || row.peer_id.as_ref().is_some_and(|id| id.as_str() == target)
    });
    match hit {
        Some(row) => PeerRevokeVerdict::Remove {
            alias: row.alias.clone(),
            peer_id: row.peer_id.clone(),
        },
        None => PeerRevokeVerdict::NothingRecorded,
    }
}

/// Why a **pairing** (or a held migration entry) forbids pinning `key` under `alias`: the
/// alias names another key there, the key is named under another alias, or the identity is
/// held. `None` when no pairing disagrees. A state that cannot be confirmed is a reason to
/// refuse too. The operator roster's own conflicts are the roster verdict's; the
/// transaction ([`pin`]) re-decides all of it under the lock.
#[must_use]
pub fn pairing_conflict(workspace: &Path, alias: &str, key: &PeerId) -> Option<String> {
    match gather(workspace) {
        Gathered::Unconfirmed { why, .. } => Some(why.to_string()),
        Gathered::Confirmed(confirmed) => {
            let snapshot = &confirmed.snapshot;
            if let Some(reason) = snapshot.unreadable_for_list() {
                return Some(reason);
            }
            if let Some(held) = snapshot
                .migration
                .held_naming(Some(alias), Some(key.as_str()))
            {
                return Some(format!(
                    "an earlier pairing of {:?} is held for your decision ({}); `rustain peer \
                     revoke {}` resolves it first",
                    held.alias, held.reason, held.alias
                ));
            }
            let LedgerState::Present(ledger) = &snapshot.ledger else {
                return None;
            };
            ledger
                .committed()
                .find(|grant| (grant.alias == alias) != (grant.remote == key.as_str()))
                .map(|grant| {
                    format!(
                        "a pairing already names {:?} as {}",
                        grant.alias, grant.remote
                    )
                })
        }
    }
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
