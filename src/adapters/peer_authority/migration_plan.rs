//! Migration planning for the separated pairing authority (owner decision 46=A).
//!
//! An unreleased workspace may hold pairings whose ceremony wrote its **pin on the shared
//! operator roster** (`p2p.json`), with the pin's owner recorded in the earlier provenance
//! file (`legacy_provenance`, read-only). The migration (`migration`) moves pairing
//! authority into the journal and removes only a pin that is proved to belong to the
//! ceremony alone. This module answers, **without writing anything**, what that migration
//! does for the files as they are now, and `migration` applies exactly this plan:
//!
//! * the exact authority tuple of every promoted (or proven, still committing) pairing, the
//!   roster key the migration expects to find, and who owns that pin according to the old
//!   provenance;
//! * for each, the ordered steps and the post-image the migration intent records;
//! * which pairings the migration cannot decide (ambiguous, missing or unreadable
//!   provenance, a pin that is gone, a route that is not the pairing's exact write, another
//!   pairing naming the same alias or key), so they are **held** for the operator's explicit
//!   resolution (`rustain peer revoke`) and their old provenance is kept read-only;
//! * whether the files can be trusted at all: a lock that cannot be taken, a directory sync
//!   that fails, or an unreadable ledger, roster, route store or migration record yields
//!   [`PlanStatus::Unconfirmed`] and no entries, never an empty plan.
//!
//! The plan takes the roster lock and the durability barrier a decision takes (so it reads
//! one confirmed snapshot), creates no file other than that lock, and changes no byte of the
//! ledger, roster, routes or provenance. A same-key pin the operator owns is reported as it
//! is and always preserved: the roster is the operator's, the journal is the pairing's.

use std::path::Path;

use super::legacy_provenance::{self, PinOwners, ProvenanceState};
use super::pair_journal::{Known, LedgerState, PairJournal, Snapshot};
use crate::domain::models::{P2pConfigState, PeerReachState};
use crate::domain::services::pairing::{AuthorityTuple, Grant};

/// Who owns the roster pin a promoted pairing wrote, from the old provenance record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinOwnership {
    /// Only this pairing's ceremony claims the pin: the migration may remove it, after the
    /// new authority and route are durable, and only conditionally on this exact alias and
    /// key.
    CeremonyOnly,
    /// The operator owns exactly this alias and key (an explicit `peer add`, a reaffirm, a
    /// pin stamped at first initialization), whether or not a ceremony also claimed it.
    /// The migration keeps the pin.
    Operator {
        /// A ceremony (this one or another) also claims the same pin.
        also_claimed_by_a_ceremony: bool,
    },
    /// A proven pairing that was still committing when the old build stopped and had not
    /// written its pin: there is nothing on the roster to classify.
    NoPinYet,
    /// The provenance cannot say: held, with the reason.
    Undecidable(String),
}

/// What the saved route for the pairing's alias is now, against the tuple's revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteStanding {
    /// The pairing agreed no relay: no route is part of it.
    NotApplicable,
    /// A paired entry carrying exactly the tuple's revision.
    Exact,
    /// No entry for the alias.
    Missing,
    /// An entry that is not this pairing's write (another revision, or not paired).
    Different,
}

/// One step of the migration, in the order it would run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationStep {
    /// Keep the exact tuple as pairing authority in the journal (its saved route already
    /// is that tuple's exact write), and mark the journal as journal-owned.
    EstablishJournalAuthority,
    /// Remove the roster pin, conditionally on exactly this alias and key still being there.
    RemoveCeremonyOnlyPin {
        /// The roster alias.
        alias: String,
        /// The roster key (a peer identity).
        key: String,
    },
    /// Keep the roster pin: the operator owns it.
    PreserveOperatorPin {
        /// The roster alias.
        alias: String,
        /// The roster key (a peer identity).
        key: String,
    },
    /// Do nothing for this pairing and keep its old provenance, with the reason.
    Hold(String),
}

/// What the migration intent would record as the roster after the migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosterAfter {
    /// The roster is not changed for this pairing.
    Unchanged,
    /// The pin of exactly this alias and key is gone.
    WithoutPin {
        /// The roster alias.
        alias: String,
        /// The roster key (a peer identity).
        key: String,
    },
}

/// The migration of one promoted pairing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedPairing {
    /// The exact tuple the journal would hold as authority.
    pub tuple: AuthorityTuple,
    /// The pairing was still `Committing` (proven, marker not recorded): recovery finishes
    /// it after the migration; only the pin classification applies to it here.
    pub committing: bool,
    /// The key the roster must still name under the alias for the migration to proceed.
    pub expected_roster_key: String,
    /// Who owns that pin.
    pub ownership: PinOwnership,
    /// The saved route against the tuple.
    pub route: RouteStanding,
    /// What the intent would record as the roster afterwards.
    pub roster_after: RosterAfter,
    /// The ordered steps; a held pairing has exactly one, [`MigrationStep::Hold`].
    pub steps: Vec<MigrationStep>,
}

impl PlannedPairing {
    /// Whether the migration holds this pairing.
    #[must_use]
    pub fn is_held(&self) -> bool {
        matches!(self.steps.as_slice(), [MigrationStep::Hold(_)])
    }
}

/// A committed grant that is not a pairing here and which the migration leaves alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftAlone {
    /// The ceremony's alias.
    pub alias: String,
    /// The peer identity it named.
    pub peer: String,
    /// Why it grants nothing: no evidence ever promoted it, or its route revision was not
    /// recorded.
    pub reason: &'static str,
}

/// Whether the files could be read as one confirmed snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanStatus {
    /// The lock was taken, the barrier confirmed and every file read or confirmed absent.
    Confirmed,
    /// Something could not be established; there are no entries and nothing may be inferred
    /// from their absence.
    Unconfirmed(String),
}

/// The read-only migration plan of one workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationPlan {
    /// Whether the plan stands on a confirmed snapshot.
    pub status: PlanStatus,
    /// Every promoted pairing, in alias order.
    pub pairings: Vec<PlannedPairing>,
    /// Committed grants that are not pairings here.
    pub left_alone: Vec<LeftAlone>,
    /// Roster pins no promoted pairing names: the operator's, never touched.
    pub unrelated_roster_pins: usize,
}

impl MigrationPlan {
    fn unconfirmed(reason: impl Into<String>) -> Self {
        Self {
            status: PlanStatus::Unconfirmed(reason.into()),
            pairings: Vec::new(),
            left_alone: Vec::new(),
            unrelated_roster_pins: 0,
        }
    }

    /// Whether there is nothing to migrate on a confirmed snapshot.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.status == PlanStatus::Confirmed && self.pairings.is_empty()
    }

    /// Whether every pairing is decided (none is held) on a confirmed snapshot.
    #[must_use]
    pub fn is_decided(&self) -> bool {
        self.status == PlanStatus::Confirmed && self.pairings.iter().all(|p| !p.is_held())
    }
}

/// The migration plan of `workspace`, read under the roster lock after the durability
/// barrier. Writes nothing (the lock file apart).
#[must_use]
pub fn plan_migration(workspace: &Path) -> MigrationPlan {
    let journal = PairJournal::for_workspace(workspace);
    let (lock, snapshot) = match journal.hold_snapshot() {
        Ok(held) => held,
        Err(error) => return MigrationPlan::unconfirmed(error.to_string()),
    };
    let provenance = legacy_provenance::load(&legacy_provenance::path_for(journal.config_path()));
    let plan = plan_from(&snapshot, &provenance);
    drop(lock);
    plan
}

/// The plan for a snapshot read under the roster lock after the barrier.
pub(super) fn plan_from(snapshot: &Snapshot, provenance: &ProvenanceState) -> MigrationPlan {
    // The ledger, the roster and the saved routes must be readable for any plan. An
    // unreadable provenance file is not: it holds every pairing, read-only.
    if let P2pConfigState::Malformed { reason } = &snapshot.config {
        return MigrationPlan::unconfirmed(reason.clone());
    }
    if let PeerReachState::Malformed { reason } = &snapshot.reach {
        return MigrationPlan::unconfirmed(reason.clone());
    }
    let ledger = match &snapshot.ledger {
        LedgerState::Present(ledger) => ledger,
        // No journal: nothing was ever paired here.
        LedgerState::Absent => {
            return MigrationPlan {
                status: PlanStatus::Confirmed,
                pairings: Vec::new(),
                left_alone: Vec::new(),
                unrelated_roster_pins: roster_pin_count(snapshot),
            };
        }
        LedgerState::Unreadable(reason) => return MigrationPlan::unconfirmed(reason.clone()),
    };

    // Promoted pairings, and proven ones whose marker was not yet recorded.
    let committing = ledger.committing();
    let mut candidates: Vec<&Grant> = ledger.committed().collect();
    candidates.extend(committing.iter());
    let mut pairings: Vec<PlannedPairing> = candidates
        .iter()
        .map(|grant| {
            let is_committing = committing.iter().any(|c| c.ceremony == grant.ceremony);
            plan_pairing(snapshot, provenance, grant, &candidates, is_committing)
        })
        .collect();
    pairings.sort_by(|a, b| {
        (&a.tuple.alias, &a.tuple.peer, a.tuple.generation).cmp(&(
            &b.tuple.alias,
            &b.tuple.peer,
            b.tuple.generation,
        ))
    });

    let left_alone: Vec<LeftAlone> = ledger
        .legacy_unproven()
        .map(|grant| LeftAlone {
            alias: grant.alias.clone(),
            peer: grant.remote.clone(),
            reason: "no evidence promoted it, or its route revision was not recorded",
        })
        .collect();

    let named: Vec<(&str, &str)> = candidates
        .iter()
        .map(|grant| (grant.alias.as_str(), grant.remote.as_str()))
        .collect();
    let unrelated_roster_pins = match &snapshot.config {
        P2pConfigState::Present(peers) => peers
            .iter()
            .filter(|peer| {
                !named.iter().any(|(alias, remote)| {
                    peer.id == *alias
                        && peer
                            .pinned_identity()
                            .is_some_and(|id| id.as_str() == *remote)
                })
            })
            .count(),
        _ => 0,
    };

    MigrationPlan {
        status: PlanStatus::Confirmed,
        pairings,
        left_alone,
        unrelated_roster_pins,
    }
}

fn roster_pin_count(snapshot: &Snapshot) -> usize {
    match &snapshot.config {
        P2pConfigState::Present(peers) => peers.len(),
        _ => 0,
    }
}

fn plan_pairing(
    snapshot: &Snapshot,
    provenance: &ProvenanceState,
    grant: &Grant,
    candidates: &[&Grant],
    committing: bool,
) -> PlannedPairing {
    let tuple = grant.tuple();
    let route = route_standing(snapshot, grant, &tuple);
    let ownership = ownership_of(snapshot, provenance, grant, candidates, committing, route);

    let (steps, roster_after) = match &ownership {
        PinOwnership::Undecidable(reason) => (
            vec![MigrationStep::Hold(reason.clone())],
            RosterAfter::Unchanged,
        ),
        owned => {
            let mut steps = vec![MigrationStep::EstablishJournalAuthority];
            let (alias, key) = (grant.alias.clone(), grant.remote.clone());
            match owned {
                PinOwnership::CeremonyOnly => {
                    steps.push(MigrationStep::RemoveCeremonyOnlyPin {
                        alias: alias.clone(),
                        key: key.clone(),
                    });
                    (steps, RosterAfter::WithoutPin { alias, key })
                }
                PinOwnership::NoPinYet => (steps, RosterAfter::Unchanged),
                _ => {
                    steps.push(MigrationStep::PreserveOperatorPin { alias, key });
                    (steps, RosterAfter::Unchanged)
                }
            }
        }
    };
    PlannedPairing {
        expected_roster_key: grant.remote.clone(),
        tuple,
        committing,
        ownership,
        route,
        roster_after,
        steps,
    }
}

fn route_standing(snapshot: &Snapshot, grant: &Grant, tuple: &AuthorityTuple) -> RouteStanding {
    if grant.relay.is_none() {
        return RouteStanding::NotApplicable;
    }
    match &snapshot.reach {
        PeerReachState::Present(store) => match store.peer(&grant.alias) {
            None => RouteStanding::Missing,
            Some(reach) if reach.paired && !tuple.route_rev.is_empty() => {
                if reach.rev == tuple.route_rev && snapshot.route_names(grant) == Known::Yes {
                    RouteStanding::Exact
                } else {
                    RouteStanding::Different
                }
            }
            Some(_) => RouteStanding::Different,
        },
        _ => RouteStanding::Missing,
    }
}

fn ownership_of(
    snapshot: &Snapshot,
    provenance: &ProvenanceState,
    grant: &Grant,
    candidates: &[&Grant],
    committing: bool,
    route: RouteStanding,
) -> PinOwnership {
    let hold = |why: &str| PinOwnership::Undecidable(why.to_owned());
    // A pairing the old contract did not count as joined to its route gains no authority
    // from the migration: the exact write it needs is not there (or not its own). A
    // committing grant has not written its route yet; recovery does.
    if !committing && matches!(route, RouteStanding::Missing | RouteStanding::Different) {
        return hold(
            "the saved route is not this pairing's exact write: the old contract did not count              it as paired, and the migration will not grant it new authority",
        );
    }
    match snapshot.pinned(&grant.alias, &grant.remote) {
        Known::Unknown => return hold("the roster cannot be read"),
        Known::No if committing => return PinOwnership::NoPinYet,
        Known::No => {
            return hold(
                "the roster no longer pins this alias and key: the old contract did not count \
                 it as paired, and the migration will not grant it new authority",
            );
        }
        Known::Yes => {}
    }
    // Another pairing naming the same alias under another key, or the same key under
    // another alias, makes the pin's owner a collision, not a fact.
    let rivals = candidates.iter().any(|other| {
        other.ceremony != grant.ceremony
            && ((other.alias == grant.alias) != (other.remote == grant.remote))
    });
    if rivals {
        return hold("another pairing names this alias or key differently");
    }
    match provenance {
        ProvenanceState::Unreadable(reason) => {
            PinOwnership::Undecidable(format!("the pin provenance is unreadable: {reason}"))
        }
        ProvenanceState::Absent => hold("no pin provenance was ever recorded"),
        ProvenanceState::Present(store) => match store.owners(&grant.alias, &grant.remote) {
            None => hold("the provenance has no record of this alias and key"),
            Some(owners) => classify(owners, grant),
        },
    }
}

fn classify(owners: &PinOwners, grant: &Grant) -> PinOwnership {
    let by_this = owners
        .ceremonies
        .iter()
        .any(|claimed| claimed.ceremony == grant.ceremony);
    if owners.operator {
        return PinOwnership::Operator {
            also_claimed_by_a_ceremony: !owners.ceremonies.is_empty(),
        };
    }
    if by_this {
        // Every claim on this pin must be this ceremony's own for it to be ceremony-only.
        let only_this = owners
            .ceremonies
            .iter()
            .all(|claimed| claimed.ceremony == grant.ceremony);
        if only_this {
            return PinOwnership::CeremonyOnly;
        }
        return PinOwnership::Undecidable(
            "more than one ceremony claims this pin and the operator does not".to_owned(),
        );
    }
    PinOwnership::Undecidable(
        "the provenance records this pin under another ceremony or no owner".to_owned(),
    )
}
