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
//!
//! One process owns one store directory at a time. The owner holds an exclusive,
//! non-blocking advisory lock on a sibling lock file for as long as the store
//! lives, so a second daemon that opens the same directory is refused
//! (`Busy`) instead of snapshotting, "recovering" or overwriting the first one's
//! live attempts. Each store keeps its whole snapshot in memory behind one lock;
//! exclusive ownership is what makes that snapshot the only writer.

use parking_lot::{Mutex, MutexGuard};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::adapters::peer_authority::write_atomically;
use crate::domain::models::conversation_delivery::{AttemptId, AttemptRecord};
use crate::domain::ports::conversation_delivery::{AttemptStore, AttemptStoreError, AttemptUpdate};

/// Retained records; resolved ones are evicted oldest-first to make room.
pub const MAX_ATTEMPT_RECORDS: usize = 256;
const FILE_NAME: &str = "conversation-attempts.json";
const LOCK_NAME: &str = "conversation-attempts.lock";

pub struct FileAttemptStore {
    path: PathBuf,
    capacity: usize,
    records: Mutex<Vec<AttemptRecord>>,
    /// Whether this process holds the directory's owner lock.
    owned: AtomicBool,
    /// Keeps the advisory lock for the store's lifetime.
    owner_lock: Mutex<Option<std::fs::File>>,
}

/// How long a refused owner lock is retried before the directory is called another
/// process's.
/// `flock` belongs to the open file description, which a `fork` copies: a sibling thread
/// that spawns a process holds a copy of every descriptor until its `exec` closes it
/// (`O_CLOEXEC`), so a lock whose owner already closed it can stay held for that window.
/// A real second owner never lets go, so it is still refused, after this wait.
const OWNER_LOCK_PATIENCE: std::time::Duration = std::time::Duration::from_millis(500);
const OWNER_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(2);

/// Take the directory's exclusive owner lock, waiting at most [`OWNER_LOCK_PATIENCE`].
fn acquire_owner_lock(dir: &Path) -> Result<Option<std::fs::File>, AttemptStoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        // A link planted at the lock name is never followed, and only a regular file of
        // this account can be the lock.
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(LOCK_NAME))
            .map_err(|_| AttemptStoreError::Unwritable)?;
        own_regular_file(&file).map_err(|_| AttemptStoreError::Unwritable)?;
        let give_up = std::time::Instant::now() + OWNER_LOCK_PATIENCE;
        loop {
            // SAFETY: `file` owns a valid descriptor for the whole call.
            let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if locked == 0 {
                return Ok(Some(file));
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::WouldBlock {
                return Err(AttemptStoreError::Unwritable);
            }
            if std::time::Instant::now() >= give_up {
                return Err(AttemptStoreError::Busy);
            }
            std::thread::sleep(OWNER_LOCK_POLL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(None)
    }
}

/// A regular file of this account: nothing else may be the store's lock or record.
#[cfg(unix)]
fn own_regular_file(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    if meta.is_file() && meta.uid() == unsafe { libc::geteuid() } {
        Ok(())
    } else {
        Err(std::io::ErrorKind::PermissionDenied.into())
    }
}

/// The record file's text. A link at the name is never followed, and only a regular file
/// of this account is read.
fn read_store_file(path: &Path) -> std::io::Result<String> {
    #[cfg(unix)]
    {
        use std::io::Read;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        own_regular_file(&file)?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        Ok(text)
    }
    #[cfg(not(unix))]
    {
        std::fs::read_to_string(path)
    }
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
        // Ownership first: nothing is read, recovered or rewritten while another
        // process may own the same records. A directory that does not exist yet has
        // nothing to protect; the first write creates it and takes the lock.
        let owner_lock = if dir.is_dir() {
            acquire_owner_lock(dir)?
        } else {
            None
        };
        let owned = owner_lock.is_some() || (dir.is_dir() && cfg!(not(unix)));
        // Without the lock nothing is read either: a directory (and records) another
        // owner creates after the check above is not ours to recover or rewrite. The
        // first write takes the lock and reloads the file under it (`ensure_owner`).
        let mut records: Vec<AttemptRecord> = if owned {
            match read_store_file(&path) {
                Ok(text) => {
                    serde_json::from_str(&text).map_err(|_| AttemptStoreError::Unreadable)?
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(_) => return Err(AttemptStoreError::Unreadable),
            }
        } else {
            Vec::new()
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
            owned: AtomicBool::new(owned),
            owner_lock: Mutex::new(owner_lock),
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

    /// Make sure this process owns the directory before it writes there. When the
    /// lock is taken only now (the directory did not exist at open), another process
    /// may have written records since: they are reloaded *under the lock*, recovered
    /// as crashed (their owner is gone, or it would hold the lock), and replace the
    /// in-memory snapshot, so the first write never overwrites them with a stale one.
    fn ensure_owner(&self, records: &mut Vec<AttemptRecord>) -> Result<(), AttemptStoreError> {
        if self.owned.load(Ordering::Acquire) {
            return Ok(());
        }
        let dir = self.path.parent().ok_or(AttemptStoreError::Unwritable)?;
        std::fs::create_dir_all(dir).map_err(|_| AttemptStoreError::Unwritable)?;
        let lock = acquire_owner_lock(dir)?;
        match read_store_file(&self.path) {
            Ok(text) => {
                let mut loaded: Vec<AttemptRecord> =
                    serde_json::from_str(&text).map_err(|_| AttemptStoreError::Unreadable)?;
                for record in &mut loaded {
                    record.recover_after_crash();
                }
                *records = loaded;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(AttemptStoreError::Unreadable),
        }
        *self.owner_lock.lock() = lock;
        self.owned.store(true, Ordering::Release);
        Ok(())
    }

    fn persist(&self, records: &[AttemptRecord]) -> Result<(), AttemptStoreError> {
        let body = serde_json::to_string(records).map_err(|_| AttemptStoreError::Unwritable)?;
        write_atomically(&self.path, ".conv-attempts-", &body)
            .map_err(|_| AttemptStoreError::Unwritable)
    }
}

impl AttemptStore for FileAttemptStore {
    fn begin(&self, record: &AttemptRecord, now_unix_ms: u64) -> Result<(), AttemptStoreError> {
        let mut guard = self.lock();
        self.ensure_owner(&mut guard)?;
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
        self.ensure_owner(&mut guard)?;
        let mut next = guard.clone();
        let record = next
            .iter_mut()
            .find(|r| &r.id == id)
            .ok_or(AttemptStoreError::Unknown)?;
        match update {
            AttemptUpdate::Receipt(receipt) => record.advance(receipt),
            AttemptUpdate::Late(evidence) => record.note_late(evidence),
            AttemptUpdate::Evidence(evidence) => record.apply_evidence(evidence).map(|_| ()),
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

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// A link at the record or the lock name is never followed: the store is refused, and
    /// neither the link nor its target is touched.
    #[test]
    fn a_link_at_the_record_or_lock_name_is_refused_and_not_followed() {
        for name in [FILE_NAME, LOCK_NAME] {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("elsewhere");
            std::fs::write(&target, b"[]").unwrap();
            let store_dir = dir.path().join("store");
            std::fs::create_dir(&store_dir).unwrap();
            symlink(&target, store_dir.join(name)).unwrap();

            assert!(FileAttemptStore::open(&store_dir).is_err(), "{name}");
            assert_eq!(std::fs::read(&target).unwrap(), b"[]", "{name}");
            assert_eq!(
                std::fs::read_link(store_dir.join(name)).unwrap(),
                target,
                "{name}"
            );
        }
    }

    /// A directory at the record name is not a regular file of this account.
    #[test]
    fn a_directory_at_the_record_name_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(FILE_NAME)).unwrap();
        assert!(matches!(
            FileAttemptStore::open(dir.path()),
            Err(AttemptStoreError::Unreadable)
        ));
    }
}
