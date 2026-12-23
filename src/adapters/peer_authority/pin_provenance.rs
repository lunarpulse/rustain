//! Durable pin provenance (Story 26.2, R8b): who owns each roster pin.
//!
//! `p2p.json` is a strict, hand-authored allowlist and cannot say *why* a pin is there, so
//! the answer lives in a versioned sibling, `p2p-provenance.json`, beside the roster and
//! the pairing journal. It holds an **initialization marker** and one entry per exact
//! alias/key. An entry carries two independent owners:
//!
//! * the **operator** owner: an explicit `peer add`, a `peer reaffirm`, or a pin that
//!   existed when the store was first initialized in a workspace that had never paired;
//! * the **ceremony** owners: the exact authority tuples (ceremony, generation, route
//!   revision) of the pairings that wrote the pin.
//!
//! Every write here happens under the roster lock the caller holds, through the roster's
//! own atomic writer (file sync, rename, directory sync), so an entry is durable before the
//! pin it qualifies can appear and a failed sync is an error, never success.
//!
//! # Initialization (owner decision 42=A)
//!
//! Before the first pairing journal can be created, and before any authority decision
//! consumes a pin, the roster lock is taken and journal, roster and store are read
//! together. With no marker and no journal, every existing alias/key is stamped
//! operator-owned in the **same** replacement that writes the marker (even for an empty
//! roster). With a journal already there the marker is written and nothing is stamped: a
//! provenance-less pin is then unknown. A completed marker is never rewritten, so a restart
//! or a later journal deletion restamps nothing. An unreadable store is unknown until
//! repaired and is never overwritten.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::adapters::peer_authority::p2p_config::{
    P2pConfigWriteLock, load_workspace_p2p_config, write_config_atomically,
};
use crate::domain::models::P2pConfigState;
use crate::domain::services::pairing::AuthorityTuple;

/// The store's format version.
const VERSION: u32 = 1;

/// The provenance store beside the roster at `config_path`.
#[must_use]
pub(crate) fn path_for(config_path: &Path) -> PathBuf {
    config_path.with_file_name("p2p-provenance.json")
}

/// The pairing journal beside the roster at `config_path`.
fn journal_path_for(config_path: &Path) -> PathBuf {
    config_path.with_file_name("p2p-pairing.json")
}

/// Who owns one exact alias/key pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PinOwners {
    /// The alias.
    pub(crate) alias: String,
    /// The pinned peer identity.
    pub(crate) peer: String,
    /// The operator added, reaffirmed or inherited this pin.
    #[serde(default)]
    pub(crate) operator: bool,
    /// The pairings that wrote this pin, by exact authority tuple.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) ceremonies: Vec<AuthorityTuple>,
}

/// The store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Provenance {
    version: u32,
    /// The initialization marker: written with the first entries, never cleared.
    initialized: bool,
    #[serde(default)]
    pins: Vec<PinOwners>,
}

impl Provenance {
    fn empty() -> Self {
        Self {
            version: VERSION,
            initialized: true,
            pins: Vec::new(),
        }
    }

    /// The owners of exactly this alias and key.
    #[must_use]
    pub(crate) fn owners(&self, alias: &str, peer: &str) -> Option<&PinOwners> {
        self.pins
            .iter()
            .find(|entry| entry.alias == alias && entry.peer == peer)
    }

    fn entry_mut(&mut self, alias: &str, peer: &str) -> &mut PinOwners {
        let at = match self
            .pins
            .iter()
            .position(|entry| entry.alias == alias && entry.peer == peer)
        {
            Some(at) => at,
            None => {
                self.pins.push(PinOwners {
                    alias: alias.to_owned(),
                    peer: peer.to_owned(),
                    operator: false,
                    ceremonies: Vec::new(),
                });
                self.pins.len() - 1
            }
        };
        &mut self.pins[at]
    }

    /// Record the operator as an owner of this pin.
    fn set_operator(&mut self, alias: &str, peer: &str) {
        self.entry_mut(alias, peer).operator = true;
    }

    /// Forget the operator's ownership of every pin an explicit revoke of `alias` and/or
    /// `peer` covers.
    fn drop_operator_covering(&mut self, alias: Option<&str>, peer: Option<&str>) {
        for entry in &mut self.pins {
            if alias == Some(entry.alias.as_str()) || peer == Some(entry.peer.as_str()) {
                entry.operator = false;
            }
        }
        self.prune();
    }

    /// Record a pairing's exact claim on this pin. When no such pin is on the roster the
    /// entry describes a pin that is gone: whatever it recorded is stale and is not
    /// inherited by this pin.
    fn claim(&mut self, tuple: &AuthorityTuple, pin_present: bool) {
        let entry = self.entry_mut(&tuple.alias, &tuple.peer);
        if !pin_present {
            entry.operator = false;
            entry.ceremonies.clear();
        }
        entry
            .ceremonies
            .retain(|claimed| claimed.ceremony != tuple.ceremony);
        entry.ceremonies.push(tuple.clone());
    }

    /// An owed revoke finished: of the entries `covers` selects, a pin still on the roster
    /// loses only its ceremony owners (the operator's survives), a pin that is gone loses
    /// its entry.
    fn settle(&mut self, covers: impl Fn(&PinOwners) -> bool, pinned: &[(String, String)]) {
        self.pins.retain_mut(|entry| {
            if !covers(entry) {
                return true;
            }
            if pinned
                .iter()
                .any(|(alias, peer)| *alias == entry.alias && *peer == entry.peer)
            {
                entry.ceremonies.clear();
                entry.operator
            } else {
                false
            }
        });
    }

    fn prune(&mut self) {
        self.pins
            .retain(|entry| entry.operator || !entry.ceremonies.is_empty());
    }
}

/// What reading the store found.
#[derive(Debug, Clone)]
pub(crate) enum ProvenanceState {
    /// No file: initialization has not run.
    Absent,
    /// The store.
    Present(Provenance),
    /// The file exists and cannot be read, or says something this build does not know,
    /// or initialization could not complete: unknown, never absent.
    Unreadable(String),
}

impl ProvenanceState {
    /// The owners of exactly this alias and key, when the store is readable and says.
    #[must_use]
    pub(crate) fn owners(&self, alias: &str, peer: &str) -> Option<&PinOwners> {
        match self {
            Self::Present(store) => store.owners(alias, peer),
            _ => None,
        }
    }
}

/// Read the store at `path`.
#[must_use]
pub(crate) fn load(path: &Path) -> ProvenanceState {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ProvenanceState::Absent;
        }
        Err(error) => return ProvenanceState::Unreadable(error.to_string()),
    };
    match serde_json::from_str::<Provenance>(&text) {
        Ok(store) if store.version == VERSION && store.initialized => {
            ProvenanceState::Present(store)
        }
        Ok(store) => ProvenanceState::Unreadable(format!(
            "version {} (initialized: {}) is not one this build reads",
            store.version, store.initialized
        )),
        Err(error) => ProvenanceState::Unreadable(error.to_string()),
    }
}

fn save(path: &Path, store: &Provenance) -> Result<(), String> {
    let body = serde_json::to_string_pretty(store).map_err(|error| error.to_string())?;
    write_config_atomically(path, ".p2p-provenance-", &format!("{body}\n"))
}

/// What a store that never was holds when initialized now: the marker and, when no journal
/// exists, every pin on the roster stamped operator-owned.
fn initial_store(config_path: &Path, journal_exists: bool) -> Result<Provenance, String> {
    let mut store = Provenance::empty();
    if !journal_exists {
        match load_workspace_p2p_config(config_path) {
            P2pConfigState::Absent => {}
            P2pConfigState::Malformed { reason } => {
                return Err(format!(
                    "the roster cannot be read to stamp its pins: {reason}"
                ));
            }
            P2pConfigState::Present(peers) => {
                for peer in peers {
                    if let Some(identity) = peer.pinned_identity() {
                        store.set_operator(&peer.id, identity.as_str());
                    }
                }
            }
        }
    }
    Ok(store)
}

/// The store, initialized if it never was (see the module docs), under the roster lock.
/// `journal_exists` is what the caller read **under that lock**.
///
/// # Errors
///
/// The store is unreadable, the roster is unreadable (nothing can be stamped), or the
/// marker could not be written durably. Nothing is then considered initialized.
pub(crate) fn ensure_initialized(
    config_path: &Path,
    journal_exists: bool,
    _lock: &P2pConfigWriteLock,
) -> Result<Provenance, String> {
    let path = path_for(config_path);
    match load(&path) {
        ProvenanceState::Present(store) => Ok(store),
        ProvenanceState::Unreadable(reason) => Err(reason),
        ProvenanceState::Absent => {
            let store = initial_store(config_path, journal_exists)?;
            save(&path, &store)?;
            Ok(store)
        }
    }
}

/// Apply `change` to the store and persist it when it changed. A store that never was is
/// initialized by this very replacement: the marker, the stamped pins and `change` land
/// together.
fn update(
    config_path: &Path,
    _lock: &P2pConfigWriteLock,
    change: impl FnOnce(&mut Provenance),
) -> Result<(), String> {
    let path = path_for(config_path);
    let (mut store, fresh) = match load(&path) {
        ProvenanceState::Present(store) => (store, false),
        ProvenanceState::Unreadable(reason) => return Err(reason),
        ProvenanceState::Absent => (
            initial_store(config_path, journal_path_for(config_path).exists())?,
            true,
        ),
    };
    let before = store.clone();
    change(&mut store);
    if fresh || store != before {
        save(&path, &store)?;
    }
    Ok(())
}

/// Record the operator as an owner of `alias`/`peer`, durably.
///
/// # Errors
///
/// The store could not be read or written: the caller must not write the pin.
pub(crate) fn record_operator(
    config_path: &Path,
    alias: &str,
    peer: &str,
    lock: &P2pConfigWriteLock,
) -> Result<(), String> {
    update(config_path, lock, |store| store.set_operator(alias, peer))
}

/// Forget the operator's ownership of every pin an explicit revoke of `alias` and/or `peer`
/// covers, durably. An unreadable (or never initialized) store is left as it is: removing
/// trust never waits for a repair, and a pin an unreadable store cannot vouch for is removed
/// by the settlement that follows.
///
/// # Errors
///
/// The store is readable and could not be written.
pub(crate) fn drop_operator_covering(
    config_path: &Path,
    alias: Option<&str>,
    peer: Option<&str>,
    lock: &P2pConfigWriteLock,
) -> Result<(), String> {
    if matches!(
        load(&path_for(config_path)),
        ProvenanceState::Unreadable(_) | ProvenanceState::Absent
    ) {
        return Ok(());
    }
    update(config_path, lock, |store| {
        store.drop_operator_covering(alias, peer);
    })
}

/// Forget every owner of every pin under `alias` (the operator removed it outright).
///
/// # Errors
///
/// The store is readable and could not be written.
pub(crate) fn forget_alias(
    config_path: &Path,
    alias: &str,
    lock: &P2pConfigWriteLock,
) -> Result<(), String> {
    if matches!(
        load(&path_for(config_path)),
        ProvenanceState::Unreadable(_) | ProvenanceState::Absent
    ) {
        return Ok(());
    }
    update(config_path, lock, |store| {
        store.pins.retain(|entry| entry.alias != alias);
    })
}

/// Record a pairing's exact claim on its pin, durably, **before** the pin is written.
///
/// # Errors
///
/// The store could not be read or written: the pin must not be written.
pub(crate) fn claim_ceremony(
    config_path: &Path,
    tuple: &AuthorityTuple,
    pin_present: bool,
    lock: &P2pConfigWriteLock,
) -> Result<(), String> {
    update(config_path, lock, |store| store.claim(tuple, pin_present))
}

/// An owed revoke removed what it covers: release the ceremony owners of the entries
/// `covers` selects, keeping the operator's own where its pin still stands. An unreadable
/// store is left alone (it already fails closed).
///
/// # Errors
///
/// The store is readable and could not be written.
pub(crate) fn settle_revoke(
    config_path: &Path,
    covers: impl Fn(&PinOwners) -> bool,
    lock: &P2pConfigWriteLock,
) -> Result<(), String> {
    if matches!(load(&path_for(config_path)), ProvenanceState::Unreadable(_)) {
        return Ok(());
    }
    let pinned: Vec<(String, String)> = match load_workspace_p2p_config(config_path) {
        P2pConfigState::Present(peers) => peers
            .iter()
            .filter_map(|peer| {
                peer.pinned_identity()
                    .map(|identity| (peer.id.clone(), identity.as_str().to_owned()))
            })
            .collect(),
        P2pConfigState::Absent => Vec::new(),
        P2pConfigState::Malformed { reason } => return Err(reason),
    };
    update(config_path, lock, |store| store.settle(covers, &pinned))
}

/// Whether the operator owns exactly this pin, as the store at `config_path` says now.
#[must_use]
pub(crate) fn operator_owns(config_path: &Path, alias: &str, peer: &str) -> bool {
    load(&path_for(config_path))
        .owners(alias, peer)
        .is_some_and(|owners| owners.operator)
}
