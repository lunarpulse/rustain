//! The private, body-free sender attempt store (Story 26.3, ADR-26-3-01 §2).
//!
//! One JSON file in an operator-private directory, replaced atomically
//! (temp, fsync, rename, directory fsync) on every change, so a crash leaves
//! either the previous or the next complete file, never a torn one. It holds
//! scope, intent, IDs, mode, the dispatch-possible flag and receipts: no text,
//! no signature, no key.
//!
//! Fail closed: an unreadable file refuses every send (it is never reset to
//! empty, which would forget live uncertainties); a failed write refuses the
//! send *before* any content is written; a full store never evicts a live
//! uncertainty. This is a record of what may have happened, not an outbox:
//! nothing here ever replays a message.

use parking_lot::{Mutex, MutexGuard};
use std::path::{Path, PathBuf};

use crate::adapters::p2p_config::write_config_atomically;
use crate::domain::models::conversation_delivery::{AttemptId, AttemptRecord};
use crate::domain::ports::conversation_delivery::{AttemptStore, AttemptStoreError, AttemptUpdate};

/// Retained records; resolved ones are evicted oldest-first to make room.
pub const MAX_ATTEMPT_RECORDS: usize = 256;
const FILE_NAME: &str = "conversation-attempts.json";

pub struct FileAttemptStore {
    path: PathBuf,
    capacity: usize,
    records: Mutex<Vec<AttemptRecord>>,
}

impl FileAttemptStore {
    /// Open (or create) the store in `dir` and apply crash recovery: every
    /// unresolved attempt becomes `unknown(last_confirmed)` and that change is
    /// durable before anything is presented.
    pub fn open(dir: &Path) -> Result<Self, AttemptStoreError> {
        Self::open_with_capacity(dir, MAX_ATTEMPT_RECORDS)
    }

    pub fn open_with_capacity(dir: &Path, capacity: usize) -> Result<Self, AttemptStoreError> {
        let path = dir.join(FILE_NAME);
        let mut records: Vec<AttemptRecord> = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|_| AttemptStoreError::Unreadable)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(_) => return Err(AttemptStoreError::Unreadable),
        };
        // Every record is recovered (no short-circuit): count the changed ones.
        let recovered = records
            .iter_mut()
            .filter_map(|r| r.recover_after_crash().then_some(()))
            .count()
            > 0;
        let store = Self {
            path,
            capacity,
            records: Mutex::new(records),
        };
        if recovered {
            store.persist(&store.lock())?;
        }
        Ok(store)
    }

    /// Short critical section, never held across an `.await`; `parking_lot`
    /// cannot poison, so a panicked writer cannot wedge the sender's record.
    fn lock(&self) -> MutexGuard<'_, Vec<AttemptRecord>> {
        self.records.lock()
    }

    fn persist(&self, records: &[AttemptRecord]) -> Result<(), AttemptStoreError> {
        let body = serde_json::to_string(records).map_err(|_| AttemptStoreError::Unwritable)?;
        write_config_atomically(&self.path, ".conv-attempts-", &body)
            .map_err(|_| AttemptStoreError::Unwritable)
    }
}

impl AttemptStore for FileAttemptStore {
    fn begin(&self, record: &AttemptRecord, now_unix_ms: u64) -> Result<(), AttemptStoreError> {
        let mut guard = self.lock();
        if guard.iter().any(|r| r.id == record.id) {
            return Err(AttemptStoreError::Regression);
        }
        let mut next = guard.clone();
        if next.len() >= self.capacity {
            let evictable = next
                .iter()
                .position(|r| !r.is_live_uncertainty(now_unix_ms));
            next.remove(evictable.ok_or(AttemptStoreError::Full)?);
        }
        next.push(record.clone());
        self.persist(&next)?;
        *guard = next;
        Ok(())
    }

    fn update(
        &self,
        id: &AttemptId,
        update: AttemptUpdate,
    ) -> Result<AttemptRecord, AttemptStoreError> {
        let mut guard = self.lock();
        let mut next = guard.clone();
        let record = next
            .iter_mut()
            .find(|r| &r.id == id)
            .ok_or(AttemptStoreError::Unknown)?;
        match update {
            AttemptUpdate::Receipt(receipt) => record.advance(receipt),
            AttemptUpdate::Late(evidence) => record.note_late(evidence),
        }
        .map_err(|_| AttemptStoreError::Regression)?;
        let changed = record.clone();
        self.persist(&next)?;
        *guard = next;
        Ok(changed)
    }

    fn get(&self, id: &AttemptId) -> Option<AttemptRecord> {
        self.lock().iter().find(|r| &r.id == id).cloned()
    }

    fn records(&self) -> Vec<AttemptRecord> {
        self.lock().clone()
    }
}
