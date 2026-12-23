//! Crash-safe application of the move to journal-owned pairing authority (owner decision
//! 46=A).
//!
//! The plan is [`migration_plan`](super::migration_plan); this module applies it, under the
//! roster lock after the durability barrier, in an order whose every prefix is safe:
//!
//! 1. owed revokes of the earlier build are settled first (a fence is never crossed);
//! 2. a durable, versioned **intent** (`p2p-migration.json`, phase `intent`) records the exact
//!    tuple, the roster key expected, the ownership classification and the post-image of every
//!    pairing, and the pairings the migration **holds**, before anything is changed;
//! 3. the journal becomes journal-owned (`format` 1) and every held grant ends, one atomic
//!    replacement of the ledger;
//! 4. only a pin the old provenance proved **ceremony-only** is removed from the roster, and
//!    only conditionally on exactly its recorded alias and key still being there; a pin the
//!    operator owns (a same-key one included) is never touched;
//! 5. the **complete** marker (phase `complete`, with the held entries) is written. It is the
//!    commit point: until it is durable no pairing of the old ledger grants authority, and a
//!    restart resumes the recorded intent without re-deciding it (so a pin another writer
//!    put back after step 4 is never removed by a replay, and nothing is classified twice);
//! 6. the old provenance file, read-only throughout, is removed once nothing is held.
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
    P2pConfigWriteLock, remove_pin_if_locked, sync_directory_of, write_config_atomically,
};
use super::pair_journal::{JournalError, LedgerState, PairJournal};
use crate::domain::services::pairing::{AuthorityTuple, CeremonyId, LEDGER_FORMAT};

/// The record's format version.
const VERSION: u32 = 1;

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
    /// The ceremony whose authority was ended.
    pub(crate) ceremony: CeremonyId,
    /// Its alias.
    pub(crate) alias: String,
    /// Its peer identity.
    pub(crate) peer: String,
    /// Why the old provenance could not decide it.
    pub(crate) reason: String,
}

/// The durable migration record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MigrationRecord {
    version: u32,
    pub(crate) phase: Phase,
    pub(crate) pairings: Vec<Migrated>,
    pub(crate) held: Vec<Held>,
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
    settle_owed_revokes(journal, lock)?;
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
    };
    for planned in &plan.pairings {
        if let Some(MigrationStep::Hold(reason)) = planned.steps.first() {
            record.held.push(Held {
                ceremony: planned.tuple.ceremony,
                alias: planned.tuple.alias.clone(),
                peer: planned.tuple.peer.clone(),
                reason: reason.clone(),
            });
        } else {
            record.pairings.push(Migrated {
                tuple: planned.tuple.clone(),
                expected_roster_key: planned.expected_roster_key.clone(),
                remove_pin: matches!(planned.ownership, PinOwnership::CeremonyOnly),
            });
        }
    }
    save(&path_for(config_path), &record)?;
    reached(config_path, "intent")?;
    resume(journal, lock, record)
}

/// Finish a recorded intent. Every step is idempotent and re-reads the files as they are.
fn resume(
    journal: &PairJournal,
    lock: &P2pConfigWriteLock,
    record: MigrationRecord,
) -> Result<(), JournalError> {
    let config_path = journal.config_path();
    // Owed revokes of the earlier build never outlive the migration's start: a restart
    // after a crash settles any that were recorded since, fences first.
    settle_owed_revokes(journal, lock)?;

    // The journal becomes journal-owned, and every held grant ends, in one replacement.
    let mut ledger = journal.load_ledger()?;
    if ledger.format() < LEDGER_FORMAT {
        for held in &record.held {
            ledger.end_authority(&held.ceremony);
        }
        ledger.mark_migrated();
        journal.save(&ledger)?;
    }
    reached(config_path, "ledger")?;

    // Only a pin proved ceremony-only, and only exactly the one that was recorded.
    for migrated in record.pairings.iter().filter(|m| m.remove_pin) {
        remove_pin_if_locked(
            config_path,
            &migrated.tuple.alias,
            &migrated.expected_roster_key,
            lock,
        )
        .map_err(JournalError::Write)?;
        reached(config_path, "pin")?;
    }

    let complete = MigrationRecord {
        phase: Phase::Complete,
        ..record
    };
    save(&path_for(config_path), &complete)?;
    reached(config_path, "complete")?;
    cleanup(config_path, &complete)
}

/// Complete the owed revokes an earlier build recorded, by that build's rule: a covered
/// pin goes unless the old provenance says the operator owns exactly it.
fn settle_owed_revokes(
    journal: &PairJournal,
    lock: &P2pConfigWriteLock,
) -> Result<(), JournalError> {
    let mut ledger = journal.load_ledger()?;
    if ledger.format() >= LEDGER_FORMAT || ledger.revoking().is_empty() {
        return Ok(());
    }
    let provenance = legacy_provenance::load(&legacy_provenance::path_for(journal.config_path()));
    for fence in ledger.revoking().to_vec() {
        journal.retire(&fence, lock, |alias, key| {
            matches!(&provenance, legacy_provenance::ProvenanceState::Present(store)
                if store.owners(alias, key).is_some_and(|owners| owners.operator))
        })?;
        ledger.revoke_done(fence.generation);
        journal.save(&ledger)?;
    }
    Ok(())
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
