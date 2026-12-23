//! Crash-safe application of the move to journal-owned pairing authority (owner decision
//! 46=A).
//!
//! The plan is [`migration_plan`](super::migration_plan); this module applies it, under the
//! roster lock after the durability barrier, in an order whose every prefix is safe:
//!
//! 1. a durable, versioned **intent** (`p2p-migration.json`, phase `intent`) records the exact
//!    tuple, the roster key expected and the ownership classification of every pairing, the
//!    pins an earlier build's **owed revokes** still have to remove (only where the old
//!    provenance proves the operator does not own them), the digest of the roster as it was
//!    planned from (the pre-image), and what the migration **holds**, before anything is
//!    changed. A revoke owed by an earlier build whose provenance is missing or unreadable
//!    cannot tell a pairing's pin from the operator's: its pin is held, not removed;
//! 2. the saved routes of those owed revokes are cleared, then the journal becomes
//!    journal-owned (`format` 1), every held grant ends and every owed fence is completed, one
//!    atomic replacement of the ledger;
//! 3. the recorded pins (ceremony-only, or owed by a revoke) are removed from the roster in
//!    one rewrite, **only** when the roster is still exactly the planned pre-image or no
//!    longer carries any of them; a roster that changed in between is left alone and what
//!    was owed is held. The post-image digest is recorded when it is done;
//! 4. the **complete** marker (phase `complete`, with the held entries) is written. It is the
//!    commit point: until it is durable no pairing of the old ledger grants authority, and a
//!    restart resumes the recorded intent without re-deciding it (so a pin another writer
//!    put back after step 4 is never removed by a replay, and nothing is classified twice);
//! 5. the old provenance file, read-only throughout, is removed once nothing is held.
//!
//! A held pairing carries no authority and its alias and key stay unresolved (admission
//! answers *unknown*, a new pairing or `peer add` naming them is refused) until
//! `rustain peer revoke` removes both owners. Nothing is guessed and nothing is deleted
//! silently. A migration record of a newer version, an unreadable one, a record whose ledger
//! is gone and a complete record beside a ledger an older build rewrote are refused, never
//! reinterpreted.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::legacy_provenance;
use super::migration_plan::{self, MigrationStep, PinOwnership, PlanStatus};
use super::p2p_config::{
    ExactEntry, P2pConfigState, P2pConfigWriteLock, carries_any, load_workspace_p2p_config,
    remove_exact_locked, roster_digest, sync_directory_of, write_config_atomically,
};
use super::pair_journal::{JournalError, LedgerState, PairJournal};
use crate::domain::services::pairing::{AuthorityTuple, CeremonyId, LEDGER_FORMAT};

/// The record's format version. Version 1 was written only by unreleased
/// intermediate builds, whose roster image could not say that a removal had
/// begun; such a record is refused, never replayed.
const VERSION: u32 = 2;

/// The migration record beside the roster at `config_path`.
#[must_use]
pub(crate) fn path_for(config_path: &Path) -> PathBuf {
    config_path.with_file_name("p2p-migration.json")
}

/// How far the migration got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    /// Planned and recorded; not every step is known to be done.
    Intent,
    /// Every step is done: the commit point of the migrated authority.
    Complete,
}

/// One pairing the migration carries over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Migrated {
    /// The exact tuple kept as journal authority.
    pub(crate) tuple: AuthorityTuple,
    /// The roster key the migration expects under the tuple's alias.
    pub(crate) expected_roster_key: String,
    /// The pin was proved ceremony-only: it is removed, conditionally on that exact key.
    pub(crate) remove_pin: bool,
}

/// One pairing the migration holds for the operator's decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Held {
    /// The ceremony whose authority was ended (none for a pin an owed revoke could not
    /// classify: it has no grant of its own).
    #[serde(default)]
    pub(crate) ceremony: Option<CeremonyId>,
    /// Its alias.
    pub(crate) alias: String,
    /// Its peer identity.
    pub(crate) peer: String,
    /// Why the old provenance could not decide it.
    pub(crate) reason: String,
}

/// One roster entry the migration removes, exactly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PinImage {
    /// The alias.
    pub(crate) alias: String,
    /// The key it must carry (none: it carries no pin).
    pub(crate) key: Option<String>,
    /// An earlier build's revoke owed this removal (rather than the pairing's ceremony-only
    /// pin): if the roster changed, it is held instead of dropped.
    pub(crate) owed: bool,
}

/// The roster's pre- and post-image around the migration's removals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RosterImage {
    /// Digest of the roster file as the plan was made from it.
    pub(crate) pre: String,
    /// The entries to remove.
    pub(crate) removals: Vec<PinImage>,
    /// The removal was begun: recorded durably **before** the rewrite, so a replay that finds
    /// it set cannot tell a pin that was never removed from one that was removed and put
    /// back, and removes nothing.
    #[serde(default)]
    pub(crate) applying: bool,
    /// Digest of the roster once the step is done (none: not done yet).
    pub(crate) post: Option<String>,
}

/// The durable migration record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MigrationRecord {
    version: u32,
    pub(crate) phase: Phase,
    pub(crate) pairings: Vec<Migrated>,
    pub(crate) held: Vec<Held>,
    #[serde(default)]
    pub(crate) roster: Option<RosterImage>,
}

/// What reading the record found.
#[derive(Debug, Clone)]
pub(crate) enum MigrationState {
    /// No record: nothing was ever migrated here.
    Absent,
    /// The record.
    Present(MigrationRecord),
    /// The file exists and cannot be read, or is a version this build does not know:
    /// unknown, never absent.
    Unreadable(String),
}

impl MigrationState {
    /// The migration is recorded but not complete.
    #[must_use]
    pub(crate) fn is_incomplete(&self) -> bool {
        matches!(self, Self::Present(record) if record.phase == Phase::Intent)
    }

    /// Whether the record names this alias or this key, carried over or held: while the
    /// migration is incomplete none of them is decided.
    #[must_use]
    pub(crate) fn names(&self, alias: &str, peer: &str) -> bool {
        match self {
            Self::Present(record) => {
                record
                    .pairings
                    .iter()
                    .any(|m| m.tuple.alias == alias || m.tuple.peer == peer)
                    || record
                        .held
                        .iter()
                        .any(|h| h.alias == alias || h.peer == peer)
            }
            _ => false,
        }
    }

    /// The held pairing that names this alias or this key.
    #[must_use]
    pub(crate) fn held_naming(&self, alias: Option<&str>, peer: Option<&str>) -> Option<&Held> {
        match self {
            Self::Present(record) => record.held.iter().find(|held| {
                alias == Some(held.alias.as_str()) || peer == Some(held.peer.as_str())
            }),
            _ => None,
        }
    }

    /// Every held pairing.
    #[must_use]
    pub(crate) fn held(&self) -> &[Held] {
        match self {
            Self::Present(record) => &record.held,
            _ => &[],
        }
    }
}

/// Read the record at `path`.
#[must_use]
pub(crate) fn load(path: &Path) -> MigrationState {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return MigrationState::Absent;
        }
        Err(error) => return MigrationState::Unreadable(error.to_string()),
    };
    match serde_json::from_str::<MigrationRecord>(&text) {
        Ok(record) if record.version == VERSION => MigrationState::Present(record),
        Ok(record) => MigrationState::Unreadable(format!(
            "migration record version {} is not one this build reads (it reads {VERSION}); a \
             newer build wrote it",
            record.version
        )),
        Err(error) => MigrationState::Unreadable(error.to_string()),
    }
}

fn save(path: &Path, record: &MigrationRecord) -> Result<(), JournalError> {
    let body = serde_json::to_string_pretty(record)
        .map_err(|error| JournalError::Write(error.to_string()))?;
    #[cfg(test)]
    crash::note_write(path)?;
    write_config_atomically(path, ".p2p-migration-", &format!("{body}\n"))
        .map_err(JournalError::Write)
}

/// Test builds: stop the migration at a named step, as a crash there would.
#[cfg(test)]
pub(crate) mod crash {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::LazyLock;

    use super::JournalError;

    static STOP: LazyLock<parking_lot::Mutex<HashMap<PathBuf, &'static str>>> =
        LazyLock::new(Default::default);
    static FAIL_WRITE: LazyLock<parking_lot::Mutex<HashMap<PathBuf, usize>>> =
        LazyLock::new(Default::default);

    /// Stop the next migration of the workspace whose roster is `config_path` right after
    /// `step` (one of the step names passed to [`reached`]), once.
    pub(crate) fn stop_after(config_path: &Path, step: &'static str) {
        STOP.lock().insert(config_path.to_path_buf(), step);
    }

    /// Fail the migration record's `nth` write from now (0 is the next), once.
    pub(crate) fn fail_record_write(config_path: &Path, nth: usize) {
        FAIL_WRITE.lock().insert(super::path_for(config_path), nth);
    }

    pub(super) fn reached(config_path: &Path, step: &'static str) -> Result<(), JournalError> {
        let mut stops = STOP.lock();
        if stops.get(config_path) == Some(&step) {
            stops.remove(config_path);
            return Err(JournalError::Write(format!(
                "injected crash after the migration step {step}"
            )));
        }
        Ok(())
    }

    pub(super) fn note_write(path: &Path) -> Result<(), JournalError> {
        let mut fails = FAIL_WRITE.lock();
        if let Some(left) = fails.get_mut(path) {
            if *left == 0 {
                fails.remove(path);
                return Err(JournalError::Write(
                    "the migration record could not be written (injected fault)".to_owned(),
                ));
            }
            *left -= 1;
        }
        Ok(())
    }
}

#[cfg(test)]
fn reached(config_path: &Path, step: &'static str) -> Result<(), JournalError> {
    crash::reached(config_path, step)
}

#[cfg(not(test))]
fn reached(_config_path: &Path, _step: &'static str) -> Result<(), JournalError> {
    Ok(())
}

/// Bring this workspace to journal-owned authority if it is not there yet, under the roster
/// lock the caller holds. A workspace whose ledger is already journal-owned (a fresh one
/// included) costs one read of the ledger and one of the record.
///
/// # Errors
///
/// The state cannot be read or confirmed durable, or a step failed: nothing is then
/// authorised from it (the ledger stays in the shared-roster format until the complete
/// marker is durable) and the next call resumes.
pub(super) fn ensure_applied(
    journal: &PairJournal,
    lock: &P2pConfigWriteLock,
) -> Result<(), JournalError> {
    let config_path = journal.config_path();
    let record_path = path_for(config_path);
    let record = match load(&record_path) {
        MigrationState::Absent => None,
        MigrationState::Present(record) => Some(record),
        MigrationState::Unreadable(reason) => {
            return Err(JournalError::Unreadable(format!(
                "migration record: {reason}"
            )));
        }
    };
    let ledger = match journal.read_ledger() {
        LedgerState::Absent => {
            if record.as_ref().is_some_and(|r| r.phase == Phase::Intent) {
                return Err(JournalError::Unreadable(
                    "a migration is recorded but the pairing journal is gone".to_owned(),
                ));
            }
            return Ok(());
        }
        LedgerState::Unreadable(reason) => return Err(JournalError::Unreadable(reason)),
        LedgerState::Present(ledger) => ledger,
    };
    let migrated = ledger.format() >= LEDGER_FORMAT;
    match record {
        None if migrated => Ok(()),
        None => {
            journal.barrier()?;
            start(journal, lock)
        }
        Some(record) if record.phase == Phase::Intent => {
            journal.barrier()?;
            resume(journal, lock, record)
        }
        Some(record) if migrated => cleanup(config_path, &record),
        Some(_) => Err(JournalError::Unreadable(
            "the pairing journal is in the shared-roster format although a completed migration \
             is recorded: an older build rewrote it. Older builds are unsupported in a paired \
             workspace; nothing is authorised from it"
                .to_owned(),
        )),
    }
}

/// Plan and record the intent, then carry it out.
fn start(journal: &PairJournal, lock: &P2pConfigWriteLock) -> Result<(), JournalError> {
    let config_path = journal.config_path();
    let snapshot = journal.read_locked(lock);
    let provenance = legacy_provenance::load(&legacy_provenance::path_for(config_path));
    let plan = migration_plan::plan_from(&snapshot, &provenance);
    if let PlanStatus::Unconfirmed(why) = &plan.status {
        return Err(JournalError::Unreadable(why.clone()));
    }
    let mut record = MigrationRecord {
        version: VERSION,
        phase: Phase::Intent,
        pairings: Vec::new(),
        held: Vec::new(),
        roster: None,
    };
    let mut removals: Vec<PinImage> = Vec::new();
    for planned in &plan.pairings {
        if let Some(MigrationStep::Hold(reason)) = planned.steps.first() {
            record.held.push(Held {
                ceremony: Some(planned.tuple.ceremony),
                alias: planned.tuple.alias.clone(),
                peer: planned.tuple.peer.clone(),
                reason: reason.clone(),
            });
        } else {
            let remove_pin = matches!(planned.ownership, PinOwnership::CeremonyOnly);
            if remove_pin {
                removals.push(PinImage {
                    alias: planned.tuple.alias.clone(),
                    key: Some(planned.expected_roster_key.clone()),
                    owed: false,
                });
            }
            record.pairings.push(Migrated {
                tuple: planned.tuple.clone(),
                expected_roster_key: planned.expected_roster_key.clone(),
                remove_pin,
            });
        }
    }
    // The removals an earlier build's revokes still owe, by that build's rule where its
    // provenance decides them, and held where it cannot.
    let ledger = journal.load_ledger()?;
    if ledger.format() < LEDGER_FORMAT {
        let (owed, held) = classify_owed_revokes(&ledger, &snapshot.config, &provenance);
        for pin in owed {
            if !removals
                .iter()
                .any(|r| r.alias == pin.alias && r.key == pin.key)
            {
                removals.push(pin);
            }
        }
        record.held.extend(held);
    }
    if !removals.is_empty() {
        record.roster = Some(RosterImage {
            pre: roster_digest(config_path).map_err(JournalError::Unreadable)?,
            removals,
            applying: false,
            post: None,
        });
    }
    save(&path_for(config_path), &record)?;
    reached(config_path, "intent")?;
    resume(journal, lock, record)
}

/// What the owed revokes of an earlier build come to: the covered pins its provenance proves
/// the operator does not own (removed), and the covered pins it cannot decide, because the
/// provenance is missing or unreadable (held: whether such a pin is the pairing's or the
/// operator's is not known, and nothing is deleted on a guess).
fn classify_owed_revokes(
    ledger: &crate::domain::services::pairing::EndpointLedger,
    roster: &P2pConfigState,
    provenance: &legacy_provenance::ProvenanceState,
) -> (Vec<PinImage>, Vec<Held>) {
    let P2pConfigState::Present(peers) = roster else {
        return (Vec::new(), Vec::new());
    };
    let (mut owed, mut held) = (Vec::new(), Vec::new());
    for fence in ledger.revoking() {
        for peer in peers {
            let identity = peer.pinned_identity();
            let covered = fence.alias.as_deref() == Some(peer.id.as_str())
                || identity
                    .as_ref()
                    .is_some_and(|id| fence.peer.as_deref() == Some(id.as_str()));
            if !covered {
                continue;
            }
            let image = PinImage {
                alias: peer.id.clone(),
                key: identity.as_ref().map(|id| id.as_str().to_owned()),
                owed: true,
            };
            let Some(key) = image.key.clone() else {
                // No pin: nothing the operator could own, and the alias entry goes.
                owed.push(image);
                continue;
            };
            match provenance {
                legacy_provenance::ProvenanceState::Present(store) => {
                    if !store
                        .owners(&peer.id, &key)
                        .is_some_and(|owners| owners.operator)
                    {
                        owed.push(image);
                    }
                }
                legacy_provenance::ProvenanceState::Absent
                | legacy_provenance::ProvenanceState::Unreadable(_) => {
                    held.push(Held {
                        ceremony: None,
                        alias: peer.id.clone(),
                        peer: key,
                        reason: "an earlier revoke of it was still owed, and the record that \
                                 says whether the pin is yours or the pairing's is missing or \
                                 unreadable"
                            .to_owned(),
                    });
                }
            }
        }
    }
    (owed, held)
}

/// Finish a recorded intent. Every step is idempotent and re-reads the files as they are.
fn resume(
    journal: &PairJournal,
    lock: &P2pConfigWriteLock,
    mut record: MigrationRecord,
) -> Result<(), JournalError> {
    let config_path = journal.config_path();
    // An intent that wants a pin removed and carries no roster image is not one this build
    // wrote (it predates the image): what it would remove cannot be bound to the roster it
    // was planned from, so it is refused, never completed with the removal skipped.
    if record.roster.is_none() && record.pairings.iter().any(|migrated| migrated.remove_pin) {
        return Err(JournalError::Unreadable(
            "a recorded migration intent wants a pin removed but carries no image of the roster \
             it was planned from: it was written by a build this one cannot complete it for. \
             Nothing is authorised from it; restore the pairing journal from before the move or \
             remove .rustain/p2p-migration.json after reviewing `rustain peer list`"
                .to_owned(),
        ));
    }

    // The saved routes of the revokes the earlier build still owed go first (idempotent).
    let mut ledger = journal.load_ledger()?;
    if ledger.format() < LEDGER_FORMAT {
        for fence in ledger.revoking().to_vec() {
            let mut aliases: Vec<String> = fence.alias.iter().cloned().collect();
            let named = |alias: &str, key: Option<&str>| {
                fence.alias.as_deref() == Some(alias)
                    || (key.is_some() && fence.peer.as_deref() == key)
            };
            aliases.extend(
                record
                    .roster
                    .iter()
                    .flat_map(|image| image.removals.iter())
                    .filter(|pin| named(&pin.alias, pin.key.as_deref()))
                    .map(|pin| pin.alias.clone()),
            );
            aliases.extend(
                record
                    .held
                    .iter()
                    .filter(|held| named(&held.alias, Some(held.peer.as_str())))
                    .map(|held| held.alias.clone()),
            );
            aliases.sort();
            aliases.dedup();
            let peer = fence
                .peer
                .as_deref()
                .and_then(|id| crate::domain::models::PeerId::parse(id).ok());
            journal.clear_routes(&aliases, peer.as_ref(), lock)?;
        }
        // The journal becomes journal-owned, every held grant ends and every owed fence is
        // complete, in one replacement.
        for held in &record.held {
            if let Some(ceremony) = &held.ceremony {
                ledger.end_authority(ceremony);
            }
        }
        for fence in ledger.revoking().to_vec() {
            ledger.revoke_done(fence.generation);
        }
        ledger.mark_migrated();
        journal.save(&ledger)?;
    }
    reached(config_path, "ledger")?;

    apply_roster(journal, lock, &mut record)?;

    let complete = MigrationRecord {
        phase: Phase::Complete,
        ..record
    };
    save(&path_for(config_path), &complete)?;
    reached(config_path, "complete")?;
    cleanup(config_path, &complete)
}

/// The roster step: remove the recorded entries, exactly, in one rewrite, and only from the
/// roster the plan was made from.
fn apply_roster(
    journal: &PairJournal,
    lock: &P2pConfigWriteLock,
    record: &mut MigrationRecord,
) -> Result<(), JournalError> {
    let config_path = journal.config_path();
    let Some(image) = record.roster.clone() else {
        return Ok(());
    };
    if image.post.is_some() {
        return Ok(());
    }
    let entries: Vec<ExactEntry> = image
        .removals
        .iter()
        .map(|pin| ExactEntry {
            alias: pin.alias.clone(),
            key: pin.key.clone(),
        })
        .collect();
    let still_there = carries_any(config_path, &entries).map_err(JournalError::Unreadable)?;
    let now = roster_digest(config_path).map_err(JournalError::Unreadable)?;
    if still_there && !image.applying && now == image.pre {
        // The first pass, on exactly the roster the plan was made from: the removal is
        // recorded as begun (durably) before it is made.
        if let Some(image) = record.roster.as_mut() {
            image.applying = true;
        }
        save(&path_for(config_path), record)?;
        reached(config_path, "applying")?;
        remove_exact_locked(config_path, &entries, lock).map_err(JournalError::Write)?;
    } else if still_there {
        // A replay after the removal was begun, or a roster that is no longer the one the
        // plan was made from: a pin that is still there cannot be bound to the write the
        // plan meant, so none of them is removed and each is held for the operator's
        // decision (`peer revoke` resolves it).
        let present: Vec<PinImage> = image
            .removals
            .iter()
            .filter(|pin| {
                carries_any(
                    config_path,
                    &[ExactEntry {
                        alias: pin.alias.clone(),
                        key: pin.key.clone(),
                    }],
                )
                .unwrap_or(true)
            })
            .cloned()
            .collect();
        for pin in present {
            if let Some(key) = pin.key
                && !record
                    .held
                    .iter()
                    .any(|held| held.alias == pin.alias && held.peer == key)
            {
                record.held.push(Held {
                    ceremony: None,
                    alias: pin.alias,
                    peer: key,
                    reason: "the migration could not tell whether this pin is still the one it \
                             planned to remove (its removal was begun before a restart, or the \
                             roster changed after the plan)"
                        .to_owned(),
                });
            }
        }
    }
    reached(config_path, "pin")?;
    let post = roster_digest(config_path).map_err(JournalError::Unreadable)?;
    if let Some(image) = record.roster.as_mut() {
        image.post = Some(post);
    }
    save(&path_for(config_path), record)
}

/// Once nothing is held, the old provenance is resolved and goes.
fn cleanup(config_path: &Path, record: &MigrationRecord) -> Result<(), JournalError> {
    if !record.held.is_empty() {
        return Ok(());
    }
    let old = legacy_provenance::path_for(config_path);
    if !old.exists() {
        return Ok(());
    }
    std::fs::remove_file(&old)
        .map_err(|error| JournalError::Write(format!("{}: {error}", old.display())))?;
    sync_directory_of(&old).map_err(JournalError::DurabilityUnknown)
}

/// Resolve the held entries `covers` selects (a revoke removed both owners), durably.
///
/// # Errors
///
/// The record could not be read or written.
pub(super) fn release_held(
    config_path: &Path,
    covers: impl Fn(&Held) -> bool,
    _lock: &P2pConfigWriteLock,
) -> Result<(), JournalError> {
    let path = path_for(config_path);
    let record = match load(&path) {
        MigrationState::Absent => return Ok(()),
        MigrationState::Unreadable(reason) => return Err(JournalError::Unreadable(reason)),
        MigrationState::Present(record) => record,
    };
    if !record.held.iter().any(&covers) {
        return Ok(());
    }
    let mut next = record;
    next.held.retain(|held| !covers(held));
    save(&path, &next)?;
    cleanup(config_path, &next)
}
