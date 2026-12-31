//! The journal of publications the room fallback owes (Story 28.5, F3/F5).
//!
//! When this host consumes an answer from the room's creator, the record owes two entries: the
//! `fallback_applied` that names who was accepted and what, and the `approval_clear` that ends the
//! wait. A crash between the consume and those appends must lose neither. The journal keeps one
//! small row per wait from the moment the answer is consumed until both entries stand in the
//! room. It is a list of what to **publish**, never of what to **do**: a row can only write
//! entries, it can never release a call or ask the approval runtime for anything, and it holds
//! no call text, no tool name and no argument.
//!
//! One file under the data directory, private (`0600`), replaced atomically.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::adapters::shared_room::{EntryHash, FallbackOutcome, RoomId};
use crate::domain::models::PeerId;

const FILE: &str = "room-approval-journal.json";
const MAX_BYTES: u64 = 256 * 1024;
/// Rows kept: a host never has more waits answered and unpublished than this.
const MAX_ROWS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Owed {
    pub room: RoomId,
    pub wait: EntryHash,
    pub creator: PeerId,
    pub outcome: FallbackOutcome,
    /// The entry that showed `creator` held the creator's authority when the answer was accepted.
    #[serde(default)]
    pub authority: Option<EntryHash>,
    /// The `fallback_applied` was written.
    pub applied: bool,
    /// The `approval_clear` was written.
    pub cleared: bool,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    rows: Vec<Owed>,
}

/// The rows owed, in memory, mirrored to the file after every change.
pub(super) struct Journal {
    path: PathBuf,
    rows: BTreeMap<EntryHash, Owed>,
}

impl Journal {
    /// Read the journal under `data_dir`. A missing file is an empty journal; one that cannot be
    /// read whole is also an empty one (the room's own record is the authority for what stands,
    /// and a wait left uncleared is cleared when the host binds again).
    pub(super) fn open(data_dir: &Path) -> Self {
        let path = data_dir.join(FILE);
        let rows = std::fs::metadata(&path)
            .ok()
            .filter(|meta| meta.is_file() && meta.len() <= MAX_BYTES)
            .and_then(|_| std::fs::read(&path).ok())
            .and_then(|bytes| serde_json::from_slice::<File>(&bytes).ok())
            .map(|file| {
                file.rows
                    .into_iter()
                    .map(|row| (row.wait, row))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        Self { path, rows }
    }

    pub(super) fn rows(&self) -> Vec<Owed> {
        self.rows.values().cloned().collect()
    }

    pub(super) fn contains(&self, wait: &EntryHash) -> bool {
        self.rows.contains_key(wait)
    }

    /// Keep `row` until both its entries stand. `false` (and nothing kept) when the journal
    /// could not be written: the caller then does not consume.
    pub(super) fn add(&mut self, row: Owed) -> bool {
        if self.rows.len() >= MAX_ROWS && !self.rows.contains_key(&row.wait) {
            return false;
        }
        let before = self.rows.insert(row.wait, row.clone());
        if self.save() {
            return true;
        }
        match before {
            Some(old) => self.rows.insert(old.wait, old),
            None => self.rows.remove(&row.wait),
        };
        false
    }

    /// Record that one of the two entries stands; the row goes when both do.
    pub(super) fn mark(&mut self, wait: &EntryHash, applied: bool, cleared: bool) {
        let Some(row) = self.rows.get_mut(wait) else {
            return;
        };
        row.applied |= applied;
        row.cleared |= cleared;
        if row.applied && row.cleared {
            self.rows.remove(wait);
        }
        let _ = self.save();
    }

    fn save(&self) -> bool {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let file = File {
            rows: self.rows.values().cloned().collect(),
        };
        let Ok(bytes) = serde_json::to_vec(&file) else {
            return false;
        };
        let temp = self.path.with_extension("tmp");
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)
            .and_then(|mut handle| {
                handle.write_all(&bytes)?;
                handle.sync_all()
            })
            .and_then(|()| std::fs::rename(&temp, &self.path));
        written.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::shared_room::Hash32;

    fn row(seed: &[u8]) -> Owed {
        Owed {
            room: RoomId::from_hash(Hash32::of(b"room")),
            wait: EntryHash::from_hash(Hash32::of(seed)),
            creator: PeerId::from_public_key(&[3; 32]).unwrap(),
            outcome: FallbackOutcome::AllowOnce,
            authority: None,
            applied: false,
            cleared: false,
        }
    }

    #[test]
    fn a_row_survives_a_restart_until_both_entries_stand() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path());
        let owed = row(b"one");
        assert!(journal.add(owed.clone()));

        let mut again = Journal::open(dir.path());
        assert_eq!(again.rows(), vec![owed.clone()]);
        again.mark(&owed.wait, true, false);
        assert_eq!(Journal::open(dir.path()).rows().len(), 1, "applied only");
        again.mark(&owed.wait, false, true);
        assert!(Journal::open(dir.path()).rows().is_empty());
    }

    #[test]
    fn a_journal_that_cannot_be_written_keeps_nothing() {
        let mut journal = Journal::open(Path::new("/nonexistent-room-journal-dir"));
        assert!(!journal.add(row(b"two")));
        assert!(journal.rows().is_empty());
    }

    #[test]
    fn the_file_is_private_and_holds_no_call_text() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path());
        assert!(journal.add(row(b"three")));
        let path = dir.path().join(FILE);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let text = std::fs::read_to_string(path).unwrap();
        assert!(!text.contains("tool") && !text.contains("input"));
    }
}
