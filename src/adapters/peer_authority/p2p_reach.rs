//! The reach store: `.rustain/p2p-reach.json` (Story 18.4d, FR161).
//!
//! # Why this is a sibling file and not a field in `p2p.json`
//!
//! `p2p.json`'s root and nested inputs use `deny_unknown_fields`, so an unknown
//! key there makes the loader return `Malformed` — and a malformed allowlist
//! means *"this host admits no peer."* A **reachability** fact living in the
//! **admission** file could therefore break admission on an older binary, which
//! is the exact inversion of `reach ≠ trust`. Two files is the structural form of
//! that invariant, not a filing preference.
//!
//! # The asymmetry, stated once
//!
//! * A read failure here **degrades**: absent or malformed ⇒ dial nobody, and
//!   `p2p.json` is untouched, byte for byte.
//! * A write failure here **refuses**: an unreadable store is not a store to
//!   overwrite, exactly as `p2p.json`'s writer refuses.
//!
//! # Why this writer round-trips typed values and `p2p.json`'s does not
//!
//! `p2p.json` is hand-authored, so its writer preserves the operator's key
//! spelling, order and omissions through `RawValue`. This file is written only by
//! this module and read only by this module; there is no operator spelling to
//! preserve. What it *does* share is the transaction: the same
//! [`P2pConfigWriteLock`], the same writer-owned `0600` temp, fsync, atomic
//! rename and parent-directory fsync, and the same in-lock re-read and typed
//! schema validation before any mutation.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

use crate::adapters::peer_authority::p2p_config::{
    P2pConfigWriteLock, load_workspace_p2p_config, write_config_atomically,
};
use crate::domain::models::{
    P2pConfigState, P2pPeerSpec, PEER_REACH_SCHEMA_VERSION, PeerId, PeerReach, PeerReachState,
    PeerReachStore, RelaySet,
};
use crate::domain::ports::PeerAddress;
use crate::domain::services::peer_reach_filter::{DialableReach, dialable_reach};
use crate::infrastructure::paths::{workspace_p2p_config_path, workspace_p2p_reach_path};

/// Temporary-file prefix, so a directory listing during a write names the store.
const REACH_TEMP_PREFIX: &str = ".p2p-reach-";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReachDocument {
    version: u32,
    #[serde(default, rename = "self", skip_serializing_if = "Option::is_none")]
    own: Option<ReachEntry>,
    #[serde(default)]
    peers: BTreeMap<String, ReachEntry>,
    /// The identity of the clear that removed each alias's entry (R1).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    tombstones: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReachEntry {
    /// The opaque adapter-encoded address, base64url so one record is one line
    /// and nothing about its contents is implied by this file's shape.
    address: String,
    #[serde(rename = "capturedAt")]
    captured_at: i64,
    /// Set only by a confirmed pairing; absent for every ticket import.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    paired: bool,
    /// The identity of this write (R1); absent only in an earlier build's entry.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    rev: String,
}

impl ReachEntry {
    fn from_reach(reach: &PeerReach) -> Self {
        Self {
            address: URL_SAFE_NO_PAD.encode(reach.address.as_bytes()),
            captured_at: reach.captured_at,
            paired: reach.paired,
            rev: reach.rev.clone(),
        }
    }

    fn into_reach(self) -> Result<PeerReach, String> {
        let bytes = URL_SAFE_NO_PAD
            .decode(self.address.as_bytes())
            .map_err(|error| format!("reach address is not valid base64url: {error}"))?;
        Ok(PeerReach {
            address: PeerAddress::from_bytes(bytes).map_err(|error| error.to_string())?,
            captured_at: self.captured_at,
            paired: self.paired,
            rev: self.rev,
        })
    }
}

impl ReachDocument {
    fn from_store(store: &PeerReachStore) -> Self {
        Self {
            version: PEER_REACH_SCHEMA_VERSION,
            own: store.own.as_ref().map(ReachEntry::from_reach),
            peers: store
                .peers
                .iter()
                .map(|(alias, reach)| (alias.clone(), ReachEntry::from_reach(reach)))
                .collect(),
            tombstones: store.tombstones.clone(),
        }
    }

    fn into_store(self) -> Result<PeerReachStore, String> {
        if self.version != PEER_REACH_SCHEMA_VERSION {
            return Err(format!(
                "reach store is schema version {}, and this build reads {PEER_REACH_SCHEMA_VERSION}",
                self.version
            ));
        }
        let own = match self.own {
            Some(entry) => Some(entry.into_reach()?),
            None => None,
        };
        let mut peers = BTreeMap::new();
        for (alias, entry) in self.peers {
            if alias.trim().is_empty() {
                return Err("a reach alias must not be empty or whitespace".to_owned());
            }
            peers.insert(alias, entry.into_reach()?);
        }
        Ok(PeerReachStore {
            own,
            peers,
            tombstones: self.tombstones,
        })
    }
}

/// Read the reach store.
///
/// Never fails: an unreadable store is a state, and its consequence is "dial
/// nobody" rather than an error the caller has to invent a policy for.
#[must_use]
pub fn load_workspace_p2p_reach(path: &Path) -> PeerReachState {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return PeerReachState::Absent;
        }
        Err(error) => {
            return PeerReachState::Malformed {
                reason: format!("failed to read {}: {error}", path.display()),
            };
        }
    };
    match serde_json::from_str::<ReachDocument>(&content).map_err(|error| error.to_string()) {
        Ok(document) => match document.into_store() {
            Ok(store) => PeerReachState::Present(store),
            Err(reason) => PeerReachState::Malformed { reason },
        },
        Err(reason) => PeerReachState::Malformed {
            reason: format!("invalid JSON in {}: {reason}", path.display()),
        },
    }
}

/// An entry the way a build before route revisions wrote it: marked paired, with no
/// identity of its write (test builds).
#[cfg(test)]
pub(crate) fn legacy_paired_entry(path: &Path, alias: &str, address: &PeerAddress, stamp: i64) {
    rewrite_reach(path, |store| {
        put_entry(
            store,
            alias,
            PeerReach {
                address: address.clone(),
                captured_at: stamp,
                paired: true,
                rev: String::new(),
            },
        );
        Ok(true)
    })
    .expect("a legacy entry");
}

/// Change what an entry holds **without** changing its revision (test builds): the way a
/// test makes an authorized route carry something its write did not, which a real writer
/// never can (every real mutation takes a fresh revision).
#[cfg(test)]
pub(crate) fn edit_entry_keeping_revision(
    path: &Path,
    alias: &str,
    edit: impl FnOnce(&mut PeerReach),
) {
    rewrite_reach(path, |store| {
        let entry = store.peers.get_mut(alias).expect("an entry to edit");
        edit(entry);
        Ok(true)
    })
    .expect("the edit");
}

/// A fresh, never-reused route revision (R1): 128 random bits from the operating
/// system, opaque, derived from nothing a writer, a peer or a ceremony chooses.
pub(crate) fn fresh_revision() -> String {
    let mut bytes = [0_u8; 16];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut bytes);
    hex::encode(bytes)
}

/// The legacy digest of one entry: what builds before route revisions identified it by
/// (address, whole-second stamp, paired bit). Used only to recognize a predecessor's
/// recorded intent when it is migrated; never as an identity of a write.
pub(crate) fn legacy_entry_digest(reach: &PeerReach) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hash = Sha256::new();
    hash.update(reach.address.as_bytes());
    hash.update(reach.captured_at.to_le_bytes());
    hash.update([u8::from(reach.paired)]);
    hex::encode(hash.finalize())
}

/// The revision a reader may compare for one entry. A modern entry carries the write it
/// was made by. An entry an earlier build wrote carries none: it is identified by the
/// digest of what it holds (address, stamp, paired bit), never by the empty revision, so
/// two different legacy addresses can never share a live identity and a live route staged
/// from one is never reused for the other.
pub(crate) fn route_revision(reach: &PeerReach) -> String {
    if reach.rev.is_empty() {
        format!("legacy:{}", legacy_entry_digest(reach))
    } else {
        reach.rev.clone()
    }
}

/// What a route's identity reads for `alias` in a store: **never** its content.
///
/// * `none`: nothing was ever recorded, or nothing is left of a cleared file;
/// * `rev:<R>`: the entry written as `R`;
/// * `tomb:<R>`: the entry was cleared, and the clear was write `R`;
/// * `legacy:<digest>`: an entry an earlier build wrote (identity unknown).
pub(crate) fn route_base_in(store: &PeerReachStore, alias: &str) -> String {
    match store.peer(alias) {
        Some(reach) if !reach.rev.is_empty() => format!("rev:{}", reach.rev),
        Some(reach) => format!("legacy:{}", legacy_entry_digest(reach)),
        None => store
            .tombstones
            .get(alias)
            .map_or_else(|| "none".to_owned(), |rev| format!("tomb:{rev}")),
    }
}

/// [`route_base_in`] for a state that was read: an unreadable store has no base.
pub(crate) fn route_base_of(state: &PeerReachState, alias: &str) -> Result<String, String> {
    match state {
        PeerReachState::Absent => Ok("none".to_owned()),
        PeerReachState::Present(store) => Ok(route_base_in(store, alias)),
        PeerReachState::Malformed { reason } => Err(reason.clone()),
    }
}

/// Write `alias`'s entry as the write `rev`: any tombstone is replaced by it.
fn put_entry(store: &mut PeerReachStore, alias: &str, reach: PeerReach) {
    store.tombstones.remove(alias);
    store.peers.insert(alias.to_owned(), reach);
}

/// Clear `alias`'s entry. The clear is a write: it leaves a tombstone carrying a
/// fresh revision, so the absence it makes is not the absence of a file never written.
fn clear_entry(store: &mut PeerReachStore, alias: &str) -> bool {
    if store.peers.remove(alias).is_none() {
        return false;
    }
    store.tombstones.insert(alias.to_owned(), fresh_revision());
    true
}

/// One read-modify-write transaction over the reach store.
///
/// The in-lock re-read is the point: a concurrent writer may have replaced the
/// file since the caller last looked, and a store that no longer parses must not
/// be clobbered by a mutation computed against the old contents.
fn rewrite_reach(
    path: &Path,
    mutate: impl FnOnce(&mut PeerReachStore) -> Result<bool, String>,
) -> Result<(), String> {
    let _lock = P2pConfigWriteLock::acquire(path)?;
    let mut store = match load_workspace_p2p_reach(path) {
        PeerReachState::Absent => PeerReachStore::default(),
        PeerReachState::Present(store) => store,
        PeerReachState::Malformed { reason } => {
            return Err(format!(
                "refusing to replace {}: its current contents did not parse ({reason})",
                path.display()
            ));
        }
    };
    if !mutate(&mut store)? {
        return Ok(());
    }
    let body = serde_json::to_string_pretty(&ReachDocument::from_store(&store))
        .map_err(|error| format!("encoding the reach store: {error}"))?;
    write_config_atomically(path, REACH_TEMP_PREFIX, &format!("{body}\n"))
}

/// Record this host's own bound address (AC1).
///
/// ⚠ Called **after** a successful bind and never before: a record written
/// before the endpoint exists is a placeholder that a ticket would publish as
/// fact. The endpoint binds an ephemeral port, so this is rewritten every bind
/// and a ticket from a previous run may name a port nobody is listening on.
pub fn publish_self_reach(
    path: &Path,
    address: &PeerAddress,
    captured_at: i64,
) -> Result<(), String> {
    rewrite_reach(path, |store| {
        store.own = Some(PeerReach {
            address: address.clone(),
            captured_at,
            paired: false,
            rev: String::new(),
        });
        Ok(true)
    })
}

/// Re-record this host's own address, **only when it actually changed**
/// (Story 18.4c, AC3).
///
/// # Why the bind-time write is not enough
///
/// `Endpoint::addr()` reports what is known *now*, and a relay is established
/// after the bind returns — so on a relay-enabled host the bind-time record is
/// relay-less and `peer invite` would mint a ticket naming no relay. The
/// endpoint's own address watcher is the alternative its documentation names;
/// ⛔ `Endpoint::online()` is not, because with no relay configured it pends
/// forever, which is exactly the `disabled` host.
///
/// # Why "only when it changed" is the whole design and not a nicety
///
/// A relay that flaps up/down/up fires the watcher on every WAN twitch. Without
/// this bound the reach store — a **file** — is rewritten and fsynced each
/// time, and a `peer invite` landing mid-flap mints a **freshly signed,
/// unexpired** ticket naming a relay that is currently down. Story 18.4d ate
/// the same bug in a different costume: *a stale self record can mint a
/// freshly signed, unexpired ticket naming a dead port.*
///
/// The comparison happens **inside** the transaction, against what is on disk,
/// so a concurrent writer cannot open a window between the check and the write.
///
/// # Errors
///
/// Returns the reason. Every error means nothing was written.
///
/// Returns `Ok(false)` when the stored address already matched — ⛔ that is a
/// success, not a failure, and no bytes were touched.
pub fn publish_self_reach_on_change(
    path: &Path,
    address: &PeerAddress,
    captured_at: i64,
) -> Result<bool, String> {
    let mut wrote = false;
    rewrite_reach(path, |store| {
        if store
            .own
            .as_ref()
            .is_some_and(|own| &own.address == address)
        {
            return Ok(false);
        }
        store.own = Some(PeerReach {
            address: address.clone(),
            captured_at,
            paired: false,
            rev: String::new(),
        });
        wrote = true;
        Ok(true)
    })?;
    Ok(wrote)
}

/// Record an imported peer's reach under `alias` (AC3).
///
/// `expected` is the identity the operator confirmed. It is re-checked against
/// `.rustain/p2p.json` **inside** this transaction — with the config lock held
/// across the reach transaction, so a concurrent revoke or re-pin between the
/// confirm and the write cannot leave reach attached to an alias that now
/// names a different key — or to no key at all. Lock order is always config →
/// reach; no path takes them in the other order.
///
/// # Errors
///
/// Returns the reason. Every error means nothing was written.
pub fn record_peer_reach(
    reach_path: &Path,
    config_path: &Path,
    alias: &str,
    expected: &PeerId,
    address: &PeerAddress,
    captured_at: i64,
) -> Result<(), String> {
    if alias.trim().is_empty() {
        return Err("a reach alias must not be empty or whitespace".to_owned());
    }
    let config_lock = P2pConfigWriteLock::acquire(config_path)?;
    record_peer_reach_locked(
        reach_path,
        config_path,
        alias,
        expected,
        address,
        captured_at,
        &config_lock,
    )
}

/// Whether a promoted pairing stands behind `alias`'s saved route.
enum PairingStanding {
    /// A promoted pairing, joined now to its pin and to this very entry.
    Stands,
    /// Established: none does.
    NotPaired,
    /// It cannot be established (the ledger, the roster or the routes are unreadable, or a
    /// barrier fails): the caller refuses, it never guesses either way.
    Unknown(String),
}

/// Whether a promoted pairing, joined **now** to its pin and to this very entry, stands
/// behind `alias`'s saved route. Asked under the roster lock the caller holds. An
/// answer that cannot be established is [`PairingStanding::Unknown`], and the refresh is
/// refused: a route that might be a pairing's is never overwritten on a guess, whether
/// the barrier failed or the snapshot itself carries an unreadable file.
fn pairing_route_stands(
    reach_path: &Path,
    config_path: &Path,
    alias: &str,
    lock: &P2pConfigWriteLock,
) -> PairingStanding {
    let journal = crate::adapters::peer_authority::pair_journal::PairJournal::for_paths(
        config_path,
        reach_path,
    );
    if !journal.exists() {
        return PairingStanding::NotPaired;
    }
    match journal.snapshot_locked(lock) {
        Err(error) => PairingStanding::Unknown(error.to_string()),
        Ok(snapshot) => match snapshot.unreadable() {
            Some(reason) => PairingStanding::Unknown(reason),
            None if snapshot.alias_is_paired(alias) => PairingStanding::Stands,
            None => PairingStanding::NotPaired,
        },
    }
}

/// [`record_peer_reach`] for a caller that **already holds** the config lock.
pub(crate) fn record_peer_reach_locked(
    reach_path: &Path,
    config_path: &Path,
    alias: &str,
    expected: &PeerId,
    address: &PeerAddress,
    captured_at: i64,
    config_lock: &P2pConfigWriteLock,
) -> Result<(), String> {
    if alias.trim().is_empty() {
        return Err("a reach alias must not be empty or whitespace".to_owned());
    }
    rewrite_reach(reach_path, |store| {
        let pinned = match load_workspace_p2p_config(config_path) {
            P2pConfigState::Present(peers) => peers
                .iter()
                .find(|peer| peer.id == alias)
                .and_then(|peer| peer.pinned_identity()),
            P2pConfigState::Absent => None,
            P2pConfigState::Malformed { reason } => {
                return Err(format!(
                    "refusing to record reach: the allowlist did not parse ({reason})"
                ));
            }
        };
        // A route a **current** pairing agreed is the pairing's: a ticket's address for
        // the same key does not replace it (that would hand a ticket's relay the
        // pairing's relay exception) and does not turn it into an ordinary route
        // either. The raw `paired` bit is not that authority: a route an earlier build
        // left with no joined pairing behind it is refreshed like any ordinary one.
        if store
            .peers
            .get(alias)
            .is_some_and(|existing| existing.paired)
        {
            match pairing_route_stands(reach_path, config_path, alias, config_lock) {
                PairingStanding::Stands => return Ok(false),
                PairingStanding::NotPaired => {}
                PairingStanding::Unknown(why) => {
                    return Err(format!(
                        "refusing to refresh a saved pairing route whose pairing cannot be \
                         established ({why})"
                    ));
                }
            }
        }
        match pinned {
            Some(on_file) if &on_file == expected => {}
            Some(_) => {
                return Err(format!(
                    "refusing to record reach: {alias:?} now pins a different key"
                ));
            }
            None => {
                return Err(format!(
                    "refusing to record reach: {alias:?} has no pinned key"
                ));
            }
        }
        put_entry(
            store,
            alias,
            PeerReach {
                address: address.clone(),
                captured_at,
                paired: false,
                rev: fresh_revision(),
            },
        );
        Ok(true)
    })
}

/// Stage the route a confirmed pairing agreed, **before** its pin becomes
/// visible, as the write `rev` the pairing recorded for it (R1). It needs no pin to
/// exist and is inert without one: the dial map joins reach to the roster, and only
/// to a pin on the very endpoint the route names. The caller holds the roster lock
/// (config → reach, as everywhere). Writing the same `rev` again changes nothing.
pub(crate) fn stage_paired_reach_locked(
    reach_path: &Path,
    alias: &str,
    address: &PeerAddress,
    captured_at: i64,
    rev: &str,
    _config_lock: &P2pConfigWriteLock,
) -> Result<(), String> {
    if alias.trim().is_empty() {
        return Err("a reach alias must not be empty or whitespace".to_owned());
    }
    if rev.is_empty() {
        return Err("a paired route is written under a recorded revision".to_owned());
    }
    rewrite_reach(reach_path, |store| {
        if store
            .peer(alias)
            .is_some_and(|existing| existing.rev == rev)
        {
            return Ok(false);
        }
        put_entry(
            store,
            alias,
            PeerReach {
                address: address.clone(),
                captured_at,
                paired: true,
                rev: rev.to_owned(),
            },
        );
        Ok(true)
    })
}

/// Drop every route a pairing agreed that belongs to `aliases` **or** names the
/// endpoint `peer` (only paired ones: an address imported from a ticket is not owed
/// to the pairing that is ending). Matching on the endpoint as well as the alias
/// covers a pairing interrupted before its pin existed, revoked by peer ID, where
/// no roster alias is known. Absent is not an error; an unreadable store is, and
/// nothing is written.
pub(crate) fn clear_paired_reach_locked(
    reach_path: &Path,
    aliases: &[String],
    peer: Option<&PeerId>,
    _config_lock: &P2pConfigWriteLock,
) -> Result<(), String> {
    rewrite_reach(reach_path, |store| {
        let doomed: Vec<String> = store
            .peers
            .iter()
            .filter(|(alias, reach)| {
                reach.paired
                    && (aliases.contains(alias)
                        || peer.is_some_and(|peer| {
                            crate::domain::services::peer_reach_filter::names_peer(
                                &reach.address,
                                peer,
                            )
                        }))
            })
            .map(|(alias, _)| alias.clone())
            .collect();
        for alias in &doomed {
            clear_entry(store, alias);
        }
        Ok(!doomed.is_empty())
    })
}

/// [`clear_paired_reach_locked`] for a caller that does not hold the roster lock.
///
/// # Errors
///
/// Returns the reason; nothing was written.
pub fn clear_paired_reach(
    reach_path: &Path,
    config_path: &Path,
    aliases: &[String],
    peer: Option<&PeerId>,
) -> Result<(), String> {
    let lock = P2pConfigWriteLock::acquire(config_path)?;
    clear_paired_reach_locked(reach_path, aliases, peer, &lock)
}

/// How `peer ping` must route for `alias`, from the durable **current** route
/// authority (a persisted paired route that a promoted pairing stands behind), never
/// from prunable history and never from the saved flag alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerRouting {
    /// No pairing route is recorded for this alias: the ordinary path.
    Ordinary,
    /// A confirmed pairing's route is recorded: only the running transport owner
    /// may reach it.
    Owner,
    /// The state that would say so cannot be read: nothing may be sent.
    Unreadable(String),
}

/// Decide the routing for `alias` in `workspace`. A saved paired route is the owner's
/// only while a **promoted** pairing for that alias is joined to it: a route a build
/// without proof left behind keeps its pin (the roster's) but not the pairing's relay
/// exception, so it routes as any ordinary entry. A workspace with any pairing state
/// whose reach store cannot be read must never fall back to binding a fresh endpoint
/// of this process for a peer that may be paired.
#[must_use]
pub fn owner_routing(workspace: &Path, alias: &str) -> OwnerRouting {
    // One lock-held, barrier-confirmed snapshot of the ledger, the pin and the route:
    // the decision is made on what was read together, never on two reads, and the
    // ledger's absence is what that same read found (R8a).
    let confirmed = match crate::adapters::peer_authority::gather(workspace) {
        crate::adapters::peer_authority::Gathered::Confirmed(confirmed) => confirmed,
        crate::adapters::peer_authority::Gathered::Unconfirmed { why, .. } => {
            return OwnerRouting::Unreadable(why.to_string());
        }
    };
    let snapshot = &confirmed.snapshot;
    if matches!(
        snapshot.ledger,
        crate::adapters::peer_authority::pair_journal::LedgerState::Absent
    ) {
        return OwnerRouting::Ordinary;
    }
    match &snapshot.reach {
        PeerReachState::Present(store) => {
            // A tombstone (or any non-paired entry) is no saved pairing route.
            if store.peer(alias).is_some_and(|reach| reach.paired)
                && snapshot.alias_is_paired(alias)
            {
                OwnerRouting::Owner
            } else {
                OwnerRouting::Ordinary
            }
        }
        PeerReachState::Absent => OwnerRouting::Ordinary,
        PeerReachState::Malformed { reason } => OwnerRouting::Unreadable(reason.clone()),
    }
}

/// Drop any reach recorded under `alias` (review 2026-08-15).
///
/// The companion to [`record_peer_reach`] for the honest empty case: a ticket
/// carrying no address confirms a pin but records no reach — and any entry
/// already filed under that alias was recorded against a **previous** key's
/// ticket, so keeping it would let a stale address outlive the trust decision
/// that justified it. Absent entry is not an error.
///
/// Under the roster lock, like every other writer of a peer's entry (config → reach):
/// a pairing's route fence compares the entry under that same lock, so a clear cannot
/// land between the fence and the write it protects.
///
/// # Errors
///
/// Returns the reason. Every error means nothing was written.
pub fn clear_peer_reach(reach_path: &Path, config_path: &Path, alias: &str) -> Result<(), String> {
    if alias.trim().is_empty() {
        return Err("a reach alias must not be empty or whitespace".to_owned());
    }
    let _config_lock = P2pConfigWriteLock::acquire(config_path)?;
    rewrite_reach(reach_path, |store| Ok(clear_entry(store, alias)))
}

/// The identity of `alias`'s route as it is now (see [`route_base_in`]): what a caller
/// that means to clear a *stale* entry later takes before it decides anything, so the
/// clear can tell the entry it judged from a successor's write.
///
/// # Errors
///
/// The reason the store cannot be read.
pub fn route_identity(reach_path: &Path, alias: &str) -> Result<String, String> {
    route_base_of(&load_workspace_p2p_reach(reach_path), alias)
}

/// What one conditional clear of a stale route found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteClear {
    /// The entry was the one judged, under the key judged, and is gone.
    Cleared,
    /// Under the key judged, the route is still what was judged, and that was no entry.
    NothingFiled,
    /// The route under the alias is no longer the write that was judged (a pairing's, a
    /// refresh, anyone's): it is somebody's newer decision and was left alone.
    RouteChanged,
    /// The alias no longer pins the key the import confirmed (a revoke, a re-pin): the
    /// judgement no longer belongs to this alias and nothing was cleared.
    KeyChanged,
    /// The route under the alias is a pairing's and names exactly the key the import
    /// confirmed: it is that peer's live route, not a stale one, and was left alone.
    PairingRoute,
}

/// Clear `alias`'s entry **only if** the alias still pins `expected_key` **and** its
/// route is still the write `identity` names (as [`route_identity`] read it). The key
/// check, the route check and the clear are one roster-locked transaction, so an empty
/// import that decided against an old entry cannot remove a replacement written since
/// (a pairing's, a refresh, anyone's), nor clear for an alias that now names another key.
///
/// # Errors
///
/// The reason (the roster or the routes cannot be read); nothing was written.
pub fn clear_peer_reach_if(
    reach_path: &Path,
    config_path: &Path,
    alias: &str,
    expected_key: &PeerId,
    identity: &str,
) -> Result<RouteClear, String> {
    if alias.trim().is_empty() {
        return Err("a reach alias must not be empty or whitespace".to_owned());
    }
    let _config_lock = P2pConfigWriteLock::acquire(config_path)?;
    match load_workspace_p2p_config(config_path) {
        P2pConfigState::Present(peers) => {
            let pinned = peers
                .iter()
                .find(|peer| peer.id == alias)
                .and_then(|peer| peer.pinned_identity());
            if pinned.as_ref() != Some(expected_key) {
                return Ok(RouteClear::KeyChanged);
            }
        }
        P2pConfigState::Absent => return Ok(RouteClear::KeyChanged),
        P2pConfigState::Malformed { reason } => {
            return Err(format!(
                "refusing to clear reach: the allowlist did not parse ({reason})"
            ));
        }
    }
    let mut outcome = RouteClear::RouteChanged;
    rewrite_reach(reach_path, |store| {
        if route_base_in(store, alias) != identity {
            return Ok(false);
        }
        // A pairing's route for exactly this key is the peer's live route (an import that
        // carries no address says nothing about it), not an address of a previous key.
        if store.peer(alias).is_some_and(|reach| {
            reach.paired
                && crate::domain::services::peer_reach_filter::names_peer(
                    &reach.address,
                    expected_key,
                )
        }) {
            outcome = RouteClear::PairingRoute;
            return Ok(false);
        }
        outcome = if clear_entry(store, alias) {
            RouteClear::Cleared
        } else {
            RouteClear::NothingFiled
        };
        Ok(outcome == RouteClear::Cleared)
    })?;
    Ok(outcome)
}

/// What the dial map builder produced.
///
/// It is more than a map because a miss has two very different meanings and the
/// operator surface has to tell them apart: *nothing on file* and *this peer
/// names a relay this host does not use* are different sentences.
#[derive(Clone, Debug, Default)]
pub struct PeerDialMap {
    dialable: HashMap<PeerId, PeerAddress>,
    relay_not_configured: BTreeSet<String>,
    /// Dialable peers whose route a confirmed pairing agreed, from the same read of
    /// the reach store as `dialable`: routing mode and target cannot disagree.
    paired: BTreeSet<PeerId>,
    /// The identity (write revision) of the saved route each dialable peer's address
    /// came from: what a live route is compared with to know it is still current.
    revisions: HashMap<PeerId, String>,
    /// Why nothing could be built: the join of the pairing state could not be confirmed.
    /// Nothing is dialable then, and that is unknown, not "no reach on file".
    unconfirmed: Option<String>,
}

impl PeerDialMap {
    /// The revision of the saved route `peer`'s address came from.
    #[must_use]
    pub fn revision(&self, peer: &PeerId) -> Option<&str> {
        self.revisions.get(peer).map(String::as_str)
    }

    /// The route revisions of every dialable peer.
    #[must_use]
    pub fn revisions(&self) -> HashMap<PeerId, String> {
        self.revisions.clone()
    }

    /// Why the map could not be built, when the pairing state was not confirmed.
    #[must_use]
    pub fn unconfirmed(&self) -> Option<&str> {
        self.unconfirmed.as_deref()
    }
    /// The addresses the transport binds with.
    #[must_use]
    pub fn addresses(&self) -> HashMap<PeerId, PeerAddress> {
        self.dialable.clone()
    }

    /// Whether this peer's dialable route is a pairing's (owner-only) route.
    #[must_use]
    pub fn is_pairing_route(&self, peer: &PeerId) -> bool {
        self.paired.contains(peer)
    }

    /// Take one peer's address out, as `peer ping` does.
    pub fn remove(&mut self, peer: &PeerId) -> Option<PeerAddress> {
        self.dialable.remove(peer)
    }

    /// The address recorded for one peer, if this host may dial them.
    #[must_use]
    pub fn get(&self, peer: &PeerId) -> Option<&PeerAddress> {
        self.dialable.get(peer)
    }

    /// Whether this alias has reach on file whose every address was a relay
    /// outside this host's configured set (D13).
    #[must_use]
    pub fn excluded_by_relay_set(&self, alias: &str) -> bool {
        self.relay_not_configured.contains(alias)
    }

    /// How many peers this host can dial.
    #[must_use]
    pub fn len(&self) -> usize {
        self.dialable.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.dialable.is_empty()
    }
}

/// The operator's relay set plus the relays one paired route names.
fn relays_with(relays: &RelaySet, address: &PeerAddress) -> RelaySet {
    let extra = crate::domain::services::peer_reach_filter::relay_urls_of(address);
    relays
        .urls()
        .into_iter()
        .map(str::to_owned)
        .chain(extra)
        .collect::<RelaySet>()
}

/// **The** dial map builder (Story 18.4d AC4; extended by 18.4c AC4).
///
/// One symbol maps persisted reach to the `HashMap<PeerId, PeerAddress>` the
/// transport binds with, and both production consumers — the `peer ping` client
/// bind and the daemon listener bind — call exactly this. ⛔ A second builder,
/// or a map assembled inline at a call site, is the divergence this shape exists
/// to prevent, which is why the relay-set rule was **extended into** it rather
/// than added beside it.
///
/// # Honesty clause
///
/// Populating the daemon's map does **not** make the daemon dial. This cut adds
/// no daemon-initiated dial at all; the daemon is given the map so a future
/// dialer inherits reach without a second wiring story. The only exercised
/// dialer is `peer ping`.
///
/// # Why the allowlist is consulted here
///
/// Reach is keyed by the operator's alias; the transport is keyed by identity.
/// The alias→identity binding lives in `p2p.json`, which means an alias with no
/// pinned key — or one that was revoked — contributes **nothing** to the dial
/// map, and no stale reach record can outlive the trust decision that justified
/// it. ⛔ It does not work the other way round: being in this map admits nobody,
/// and admission is still re-read per frame.
///
/// # Why the relay set is consulted here (D13)
///
/// A relay URL inside a peer's ticket is a **claim**; `relays` is the
/// **fact** — the set this host's endpoint was actually composed with. Applying
/// it at the one place the dial map is built is what makes *"the relay hosts
/// this process contacts are exactly the ones the operator configured"* an
/// invariant rather than an assertion, and it is applied at **dial** rather
/// than at import so an entry recorded before the mode changed cannot be dialed
/// afterwards.
#[must_use]
pub fn peer_dial_map_from_workspace(workspace: &Path, relays: &RelaySet) -> PeerDialMap {
    let mut map = PeerDialMap::default();
    // The pairing's relay exception belongs to a promoted pairing only, and a promoted
    // pairing is one whose grant, pin and **this very route entry** join in one
    // lock-held, barrier-confirmed snapshot: the map is built from that snapshot, so
    // the exception and the entry it is granted to cannot come from two reads. A paired
    // route with no promoted grant joined to it (an earlier build's, which pinned and
    // routed without proof) is judged as an ordinary entry: the pin it sits beside is
    // the roster's and stays, the extra relay is not. A pin a ceremony wrote and has not
    // durably committed is **not dialable**, and a pairing state that cannot be confirmed
    // yields no map at all (and says why): neither is turned into "reach on file".
    let gathered = crate::adapters::peer_authority::gather(workspace);
    // A join that could not be confirmed still speaks for the operator's own pins (nobody's
    // ceremony claims them); it never speaks for a claimed one.
    let view = match gathered.view() {
        Ok(view) => view,
        Err(why) => {
            map.unconfirmed = Some(why.to_string());
            return map;
        }
    };
    if let crate::adapters::peer_authority::View::Unconfirmed { why, .. } = &view {
        map.unconfirmed = Some(why.to_string());
    }
    let snapshot = view.snapshot();
    let promoted = snapshot.promoted_aliases();
    let Some(store) = snapshot.reach.store() else {
        return map;
    };
    // One entry per distinct peer of the **union**: the operator's roster pins and the
    // journal's current pairings. Standing (not the source) says what each may do.
    let mut peers: Vec<PeerId> = Vec::new();
    if let P2pConfigState::Present(pins) = &snapshot.config {
        peers.extend(pins.iter().filter_map(P2pPeerSpec::pinned_identity));
    }
    peers.extend(
        snapshot
            .promoted()
            .filter_map(|grant| PeerId::parse(&grant.remote).ok()),
    );
    peers.sort();
    peers.dedup();
    for peer_id in peers {
        let alias = match view.standing(&peer_id) {
            crate::adapters::peer_authority::Standing::Pairing { alias, .. }
            | crate::adapters::peer_authority::Standing::Independent { alias } => alias,
            crate::adapters::peer_authority::Standing::Unknown(why) => {
                map.unconfirmed.get_or_insert_with(|| why.to_string());
                continue;
            }
            crate::adapters::peer_authority::Standing::Absent(_) => continue,
        };
        let Some(reach) = store.peer(&alias) else {
            continue;
        };
        // A route agreed in a confirmed pairing may use the relay it names, for this
        // peer only; every other entry is judged against the operator's relay set.
        // A paired route names the endpoint it was agreed with; if the alias now
        // pins another key, that route belongs to nobody that is pinned here.
        if reach.paired
            && !crate::domain::services::peer_reach_filter::names_peer(&reach.address, &peer_id)
        {
            continue;
        }
        let promoted_route = reach.paired && promoted.contains(&alias);
        let scoped;
        let relays = if promoted_route {
            scoped = relays_with(relays, &reach.address);
            &scoped
        } else {
            relays
        };
        match dialable_reach(&reach.address, relays) {
            DialableReach::Dialable(address) => {
                if promoted_route {
                    map.paired.insert(peer_id.clone());
                }
                map.revisions.insert(peer_id.clone(), route_revision(reach));
                map.dialable.insert(peer_id, address);
            }
            DialableReach::RelayNotConfigured => {
                map.relay_not_configured.insert(alias.clone());
            }
            DialableReach::Nothing => {}
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SEC-B-05: owner-only routing comes from the persisted current route **of a
    /// promoted pairing**, not from history and not from the saved flag alone, and an
    /// unreadable store in a workspace that paired sends nothing instead of falling
    /// back to an endpoint of this process.
    #[test]
    fn owner_routing_follows_the_saved_route_and_fails_closed() {
        use crate::domain::services::pairing::Hex;
        let dir = tempfile::tempdir().expect("tempdir");
        let config = workspace_p2p_config_path(dir.path());
        let path = workspace_p2p_reach_path(dir.path());
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        assert_eq!(owner_routing(dir.path(), "srv"), OwnerRouting::Ordinary);
        // A paired entry nothing stands behind (an earlier build's) is not the owner's.
        let address = PeerAddress::from_bytes(b"x".to_vec()).expect("address");
        legacy_paired_entry(&path, "srv", &address, 1);
        assert_eq!(
            owner_routing(dir.path(), "srv"),
            OwnerRouting::Ordinary,
            "a flag with no promoted pairing behind it keeps no owner routing"
        );
        clear_paired_reach(&path, &config, &["srv".to_owned()], None).expect("clear");
        // A promoted pairing: its saved route is the owner's.
        let journal =
            crate::adapters::peer_authority::pair_journal::PairJournal::for_workspace(dir.path());
        let key = Hex(ed25519_dalek::SigningKey::from_bytes(&[3; 32])
            .verifying_key()
            .to_bytes());
        journal
            .begin_pending_routed(
                Hex([1; 16]),
                "srv",
                key,
                Some("https://relay.example/".to_owned()),
            )
            .expect("pending");
        journal.commit(&Hex([1; 16])).expect("promoted");
        // A build without the transport stages no route of its own; the saved route is
        // still what owner routing reads.
        #[cfg(not(feature = "p2p"))]
        {
            let lock = P2pConfigWriteLock::acquire(&config).expect("lock");
            stage_paired_reach_locked(&path, "srv", &address, 1, "test-rev", &lock).expect("stage");
        }
        assert_eq!(owner_routing(dir.path(), "srv"), OwnerRouting::Owner);
        assert_eq!(owner_routing(dir.path(), "other"), OwnerRouting::Ordinary);
        clear_paired_reach(&path, &config, &["srv".to_owned()], None).expect("clear");
        assert_eq!(owner_routing(dir.path(), "srv"), OwnerRouting::Ordinary);
        std::fs::write(&path, "garbage").expect("damage");
        assert!(matches!(
            owner_routing(dir.path(), "srv"),
            OwnerRouting::Unreadable(_)
        ));
    }

    /// R3-262-04: a paired route an earlier build left, with a pin beside it and no
    /// promoted grant, keeps its pin and loses the pairing's relay exception: the dial
    /// map does not extend the relay set for it and does not call it paired. The
    /// control, the same workspace once a promoted pairing stands behind the route,
    /// is dialable through the same relay and paired.
    #[cfg(feature = "p2p")]
    #[test]
    fn a_legacy_paired_route_keeps_its_pin_and_loses_the_relay_exception() {
        use crate::domain::services::pairing::Hex;
        const RELAY: &str = "https://relay.example/";
        let dir = tempfile::tempdir().expect("tempdir");
        let config = workspace_p2p_config_path(dir.path());
        let path = workspace_p2p_reach_path(dir.path());
        let signing = ed25519_dalek::SigningKey::from_bytes(&[5; 32]);
        let key_bytes = signing.verifying_key().to_bytes();
        let peer = PeerId::from_public_key(&key_bytes).expect("peer");
        pin_peer_in_workspace_config(&config, "srv", &key(5)).expect("the operator's pin");
        let relay_only = crate::adapters::iroh::relay_only_address(&key_bytes, RELAY).expect("a");
        legacy_paired_entry(&path, "srv", &relay_only, 1);
        let map = peer_dial_map_from_workspace(dir.path(), &RelaySet::empty());
        assert!(
            map.get(&peer).is_none() && !map.is_pairing_route(&peer),
            "the legacy route kept the pairing's relay exception"
        );
        assert!(
            map.excluded_by_relay_set("srv"),
            "it reads as outside the set"
        );
        // The pin itself is untouched and still admits.
        assert_eq!(
            crate::adapters::peer_authority::p2p_config::peer_dial_verdict_from_workspace(
                dir.path(),
                &peer
            ),
            crate::domain::services::peer_dial::PeerDialVerdict::Admit
        );
        // Control: the operator names that relay themselves, so it is an ordinary route.
        let named: RelaySet = [RELAY.to_owned()].into_iter().collect();
        let map = peer_dial_map_from_workspace(dir.path(), &named);
        assert!(map.get(&peer).is_some() && !map.is_pairing_route(&peer));
        // Control: a promoted pairing behind the same route restores the exception.
        let journal =
            crate::adapters::peer_authority::pair_journal::PairJournal::for_workspace(dir.path());
        journal
            .begin_pending_routed(Hex([2; 16]), "srv", Hex(key_bytes), Some(RELAY.to_owned()))
            .expect("pending");
        // The saved route is an earlier build's: promotion would overwrite it only if
        // proving began on it, which is exactly the upgrade case.
        journal.commit(&Hex([2; 16])).expect("promoted");
        let map = peer_dial_map_from_workspace(dir.path(), &RelaySet::empty());
        assert!(
            map.get(&peer).is_some() && map.is_pairing_route(&peer),
            "a promoted pairing carries the relay exception"
        );
    }

    /// A reach file that carries a field a reader does not know is `Malformed`: the
    /// loader degrades to "dial nobody" and `p2p.json` is untouched. That is what an
    /// older binary does with the `paired` marker, so downgrading after a pairing
    /// cannot widen anyone's reach or trust.
    #[test]
    fn an_unknown_reach_field_makes_the_store_malformed_and_dials_nobody() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = workspace_p2p_reach_path(dir.path());
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        let address = URL_SAFE_NO_PAD.encode(b"x");
        std::fs::write(
            &path,
            format!(
                r#"{{"version":1,"peers":{{"srv":{{"address":"{address}","capturedAt":1,"futureField":true}}}}}}"#
            ),
        )
        .expect("write");
        assert!(matches!(
            load_workspace_p2p_reach(&path),
            PeerReachState::Malformed { .. }
        ));
        assert!(peer_dial_map_from_workspace(dir.path(), &RelaySet::empty()).is_empty());
        // And the new marker itself round-trips only where it is written.
        let plain = ReachEntry {
            address: address.clone(),
            captured_at: 1,
            paired: false,
            rev: String::new(),
        };
        assert!(
            !serde_json::to_string(&plain)
                .expect("json")
                .contains("paired")
        );
    }
    use crate::adapters::peer_authority::p2p_config::pin_peer_in_workspace_config;
    use crate::domain::models::{PeerTicket, PinnedKey};

    fn key(seed: u8) -> PinnedKey {
        PeerTicket::mint(
            &ed25519_dalek::SigningKey::from_bytes(&[seed; 32]),
            Vec::new(),
            i64::MAX,
            None,
        )
        .expect("ticket")
        .offered_key
    }

    fn address(marker: &str) -> PeerAddress {
        PeerAddress::from_bytes(marker.as_bytes().to_vec()).expect("address")
    }

    #[test]
    fn an_absent_store_reads_as_absent_and_dials_nobody() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            load_workspace_p2p_reach(&workspace_p2p_reach_path(dir.path())),
            PeerReachState::Absent
        );
        assert!(peer_dial_map_from_workspace(dir.path(), &RelaySet::empty()).is_empty());
    }

    /// D2: a malformed reach store degrades, and the allowlist it sits beside is
    /// untouched. Mutant: treating this as an admission failure.
    #[test]
    fn a_malformed_store_dials_nobody_and_leaves_admission_byte_identical() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = workspace_p2p_config_path(dir.path());
        pin_peer_in_workspace_config(&config_path, "b", &key(9)).expect("pin");
        let before = std::fs::read(&config_path).expect("read allowlist");

        let reach_path = workspace_p2p_reach_path(dir.path());
        std::fs::write(&reach_path, "{ this is not json").expect("write");
        assert!(matches!(
            load_workspace_p2p_reach(&reach_path),
            PeerReachState::Malformed { .. }
        ));
        assert!(peer_dial_map_from_workspace(dir.path(), &RelaySet::empty()).is_empty());
        assert_eq!(
            std::fs::read(&config_path).expect("read allowlist"),
            before,
            "a reach failure must not touch the allowlist"
        );
        // And a write refuses rather than clobbering it.
        assert!(publish_self_reach(&reach_path, &address("x"), 1).is_err());
    }

    #[test]
    fn a_future_schema_version_is_malformed_rather_than_silently_emptied() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reach_path = workspace_p2p_reach_path(dir.path());
        std::fs::create_dir_all(reach_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&reach_path, r#"{"version":2,"peers":{}}"#).expect("write");
        assert!(matches!(
            load_workspace_p2p_reach(&reach_path),
            PeerReachState::Malformed { .. }
        ));
    }

    #[test]
    fn the_self_record_round_trips_and_is_owner_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reach_path = workspace_p2p_reach_path(dir.path());
        publish_self_reach(&reach_path, &address("bundle-bytes"), 4_242).expect("publish");

        let state = load_workspace_p2p_reach(&reach_path);
        let own = state.own().expect("a self record");
        assert_eq!(own.address, address("bundle-bytes"));
        assert_eq!(own.captured_at, 4_242);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&reach_path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "the reach store must not be world-readable");
        }
    }

    /// AC3 in-transaction revalidation. Mutant: dropping the alias check lets
    /// reach attach to an alias whose key changed under it.
    #[test]
    fn recording_reach_revalidates_the_alias_pin_inside_the_transaction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = workspace_p2p_config_path(dir.path());
        let reach_path = workspace_p2p_reach_path(dir.path());
        let pinned = key(11);
        pin_peer_in_workspace_config(&config_path, "b", &pinned).expect("pin");
        let expected = pinned.peer_id().expect("peer id");

        record_peer_reach(
            &reach_path,
            &config_path,
            "b",
            &expected,
            &address("b-bundle"),
            7,
        )
        .expect("record");
        assert_eq!(
            load_workspace_p2p_reach(&reach_path)
                .store()
                .and_then(|store| store.peer("b"))
                .map(|reach| reach.address.clone()),
            Some(address("b-bundle"))
        );

        // A different identity for the same alias is refused, and nothing moves.
        let other = key(12).peer_id().expect("peer id");
        assert!(
            record_peer_reach(
                &reach_path,
                &config_path,
                "b",
                &other,
                &address("attacker"),
                8
            )
            .is_err()
        );
        assert_eq!(
            load_workspace_p2p_reach(&reach_path)
                .store()
                .and_then(|store| store.peer("b"))
                .map(|reach| reach.address.clone()),
            Some(address("b-bundle"))
        );

        // An unpinned alias is refused too: reach attaches to a pinned identity
        // or to nothing.
        assert!(
            record_peer_reach(
                &reach_path,
                &config_path,
                "ghost",
                &other,
                &address("ghost"),
                9
            )
            .is_err()
        );
    }

    /// AC4 positive control plus the revocation consequence: the builder yields
    /// one entry for a pinned alias, and none once the pin is gone.
    #[test]
    fn the_builder_maps_only_pinned_aliases() {
        use crate::adapters::peer_authority::p2p_config::remove_peer_from_workspace_config;

        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = workspace_p2p_config_path(dir.path());
        let reach_path = workspace_p2p_reach_path(dir.path());
        let pinned = key(13);
        pin_peer_in_workspace_config(&config_path, "b", &pinned).expect("pin");
        let expected = pinned.peer_id().expect("peer id");
        record_peer_reach(
            &reach_path,
            &config_path,
            "b",
            &expected,
            &address("b-bundle"),
            7,
        )
        .expect("record");

        let map = peer_dial_map_from_workspace(dir.path(), &RelaySet::empty());
        assert_eq!(map.len(), 1);
        assert_eq!(map.get(&expected), Some(&address("b-bundle")));

        remove_peer_from_workspace_config(&config_path, "b").expect("revoke");
        assert!(
            peer_dial_map_from_workspace(dir.path(), &RelaySet::empty()).is_empty(),
            "a revoked alias must not stay dialable through a stale reach record"
        );
    }

    /// Review 2026-08-15: an addressless re-pin under a recycled alias must not
    /// inherit the previous key's reach — the empty case clears the entry.
    #[test]
    fn clearing_reach_drops_the_entry_and_absence_is_not_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = workspace_p2p_config_path(dir.path());
        let reach_path = workspace_p2p_reach_path(dir.path());
        let pinned = key(14);
        pin_peer_in_workspace_config(&config_path, "b", &pinned).expect("pin");
        let expected = pinned.peer_id().expect("peer id");
        record_peer_reach(
            &reach_path,
            &config_path,
            "b",
            &expected,
            &address("b-bundle"),
            7,
        )
        .expect("record");

        clear_peer_reach(&reach_path, &config_path, "b").expect("clear");
        assert!(
            load_workspace_p2p_reach(&reach_path)
                .store()
                .and_then(|store| store.peer("b"))
                .is_none(),
            "the stale entry must be gone"
        );
        // Clearing twice is a no-op, and the store still parses.
        clear_peer_reach(&reach_path, &config_path, "b").expect("clearing nothing is fine");
        assert!(matches!(
            load_workspace_p2p_reach(&reach_path),
            PeerReachState::Present(_)
        ));
    }
}
