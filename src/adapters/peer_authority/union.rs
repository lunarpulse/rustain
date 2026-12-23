//! The union of the two authority sources (owner decision 46=A, question 47 option A).
//!
//! A peer's authority is the join of two independently owned stores, read together in one
//! lock-held, barrier-confirmed [`Snapshot`]:
//!
//! * the **operator roster** (`p2p.json`): an explicit `peer add` pin, usable within its own
//!   scope and never carrying the pairing-specific relay exception;
//! * the **pairing journal**: a committed, evidence-proven tuple joined to its own exact
//!   saved route (and relay), the pairing's authority, written by a ceremony and by nothing
//!   else.
//!
//! The same alias and key in both stores is two independent owners. The same alias naming
//! two keys, or one key named under two aliases, across sources is a **conflict**: it fails
//! closed for exactly the identities it names and for no others, and it is reported with both
//! sources. A held migration entry, an incomplete migration and a revoke whose removal is
//! still owed are the other things that stop an identity from being decided; each is named,
//! and none is read as absence.

use super::Component;
use super::migration::MigrationState;
use super::pair_journal::{LedgerState, Snapshot};
use crate::domain::models::{P2pConfigState, PeerId, PeerReachState};
use crate::domain::services::pairing::{AuthorityTuple, Grant, LEDGER_FORMAT};

/// One operator pin of the roster: `(alias, peer identity)`.
fn pins(config: &P2pConfigState) -> Vec<(String, PeerId)> {
    match config {
        P2pConfigState::Present(peers) => peers
            .iter()
            .filter_map(|peer| peer.pinned_identity().map(|id| (peer.id.clone(), id)))
            .collect(),
        _ => Vec::new(),
    }
}

/// Two `(alias, key)` identities name each other's alias or key differently.
fn clash(a: (&str, &str), b: (&str, &str)) -> bool {
    (a.0 == b.0) != (a.1 == b.1)
}

impl Snapshot {
    /// Whether `grant`, a promoted one, joins its own saved route now: when the pairing
    /// agreed a relay, the saved route for its alias is a paired entry that carries
    /// **exactly** its route revision, names its key and names exactly its agreed relay. A
    /// different entry for the same key (a successor's write before its commit, a refresh,
    /// another relay) is not this grant's route. No pin is part of it: the roster is not
    /// the pairing's.
    pub fn joined_to_route(&self, grant: &Grant) -> bool {
        if !grant.is_promoted() {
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

    /// Every promoted grant joined to its route, before conflicts and holds are applied:
    /// what the other source's identities are compared with.
    fn route_joined(&self) -> Vec<&Grant> {
        match &self.ledger {
            LedgerState::Present(ledger) => ledger
                .committed()
                .filter(|grant| self.joined_to_route(grant))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The pin alias the roster gives `peer`, when it pins it.
    pub fn operator_alias_of(&self, peer: &PeerId) -> Option<String> {
        pins(&self.config)
            .into_iter()
            .find(|(_, id)| id == peer)
            .map(|(alias, _)| alias)
    }

    /// Every cross-source conflict: a roster pin and a pairing that name one alias with two
    /// keys, or one key under two aliases, as `(pin alias, pin key, pairing alias, pairing
    /// key)`.
    fn conflicts(&self) -> Vec<(String, PeerId, String, String)> {
        let pairings = self.route_joined();
        let mut found = Vec::new();
        for (pin_alias, pin_id) in pins(&self.config) {
            for grant in &pairings {
                if clash((&pin_alias, pin_id.as_str()), (&grant.alias, &grant.remote)) {
                    found.push((
                        pin_alias.clone(),
                        pin_id.clone(),
                        grant.alias.clone(),
                        grant.remote.clone(),
                    ));
                }
            }
        }
        found
    }

    fn describe(conflict: &(String, PeerId, String, String)) -> String {
        format!(
            "the operator roster pins {:?} to {} while a pairing names {:?} as {}: one alias or \
             one key names two peers across sources",
            conflict.0, conflict.1, conflict.2, conflict.3
        )
    }

    /// The first cross-source conflict that names exactly this `(alias, key)` identity, in
    /// words that name both sources; `None` when no source names it differently.
    pub fn conflict_of(&self, alias: &str, remote: &str) -> Option<String> {
        self.conflicts()
            .iter()
            .find(|c| (c.0 == alias && c.1.as_str() == remote) || (c.2 == alias && c.3 == remote))
            .map(Self::describe)
    }

    /// The first cross-source conflict that names this peer key on either side.
    pub fn conflict_naming(&self, peer: &PeerId) -> Option<String> {
        self.conflicts()
            .iter()
            .find(|c| &c.1 == peer || c.3 == peer.as_str())
            .map(Self::describe)
    }

    /// Why this `(alias, key)` identity cannot be decided although no source conflicts on
    /// it: a migration that is unreadable, incomplete for it or holding it; an owed revoke
    /// that covers it; a journal still in the shared-roster format that names it.
    pub fn undecided(&self, alias: &str, remote: &str) -> Option<(Component, String)> {
        match &self.migration {
            MigrationState::Unreadable(reason) => {
                return Some((
                    Component::Migration,
                    format!("the migration record is unreadable ({reason})"),
                ));
            }
            MigrationState::Present(record) => {
                if self.migration.is_incomplete() && self.migration.names(alias, remote) {
                    return Some((
                        Component::Migration,
                        "the move to journal-owned pairing authority is not complete for it"
                            .to_owned(),
                    ));
                }
                if let Some(held) = record
                    .held
                    .iter()
                    .find(|held| held.alias == alias || held.peer == remote)
                {
                    return Some((
                        Component::Migration,
                        format!(
                            "an earlier pairing of it is held for your decision ({}); \
                             `rustain peer revoke {}` resolves it",
                            held.reason, held.alias
                        ),
                    ));
                }
            }
            MigrationState::Absent => {}
        }
        if let LedgerState::Present(ledger) = &self.ledger {
            if ledger.format() < LEDGER_FORMAT
                && ledger
                    .grants()
                    .any(|grant| grant.alias == alias || grant.remote == remote)
            {
                return Some((
                    Component::Migration,
                    "the pairing journal is not yet in the journal-owned format; the next \
                     pairing command or daemon start completes the move"
                        .to_owned(),
                ));
            }
            if ledger.revoking().iter().any(|fence| {
                fence.alias.as_deref() == Some(alias) || fence.peer.as_deref() == Some(remote)
            }) {
                return Some((
                    Component::Fence,
                    "a revoke of it is recorded and its removal is still owed; run \
                     `rustain peer revoke` again to finish it"
                        .to_owned(),
                ));
            }
        }
        None
    }

    /// Whether this identity cannot be decided at all, for either reason (a conflict or an
    /// undecided state), with the words.
    pub fn blocked(&self, alias: &str, remote: &str) -> Option<String> {
        self.conflict_of(alias, remote)
            .or_else(|| self.undecided(alias, remote).map(|(_, why)| why))
    }

    /// The committed pairing with evidence whose tuple is exactly `expected`, or (none named)
    /// that is filed under `alias`: whether or not it is joined or blocked now.
    pub fn committed_matching(
        &self,
        expected: Option<&AuthorityTuple>,
        alias: &str,
    ) -> Option<&Grant> {
        let LedgerState::Present(ledger) = &self.ledger else {
            return None;
        };
        ledger.committed().find(|grant| match expected {
            Some(tuple) => grant.tuple() == *tuple,
            None => grant.alias == alias,
        })
    }

    /// Why the effective list cannot be built from this snapshot: the roster, the ledger or
    /// the migration record cannot be read. The saved routes are not part of it (a list
    /// names peers; routes only say how they are reached).
    pub fn unreadable_for_list(&self) -> Option<String> {
        if let LedgerState::Unreadable(reason) = &self.ledger {
            return Some(reason.clone());
        }
        if let P2pConfigState::Malformed { reason } = &self.config {
            return Some(reason.clone());
        }
        if let MigrationState::Unreadable(reason) = &self.migration {
            return Some(reason.clone());
        }
        None
    }

    /// Whether `grant`, a promoted one, is pairing authority now: joined to its own exact
    /// route, with no cross-source conflict, no held or incomplete migration and no owed
    /// revoke naming it.
    pub fn joined(&self, grant: &Grant) -> bool {
        self.unreadable_for_list().is_none()
            && self.joined_to_route(grant)
            && self.blocked(&grant.alias, &grant.remote).is_none()
    }
}
