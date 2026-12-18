//! Durable per-task work record store (Story 24.3, ADR-24-3-01).
//!
//! One append-only object per task, `<sessions>/<id>/work-record/<task>.jsonl`, inside the
//! protected external session bucket (D-44), under the session's own directory: deleting the
//! session removes it, a fork (another id) never sees it, rewind and truncation leave it.
//!
//! # Containment
//!
//! The directory is opened through verified descriptors from the trusted sessions root with
//! `O_NOFOLLOW` at every component, as the tool-output store does; the directory is `0700` and
//! every file `0600`. A record file is created exclusively and thereafter opened **only for
//! append**: no code in this module opens a record for write without `O_APPEND`, truncates one
//! other than to cut back a half-written line of this same process, or renames one over another.
//!
//! # Capacity (ADR §8)
//!
//! Each task takes [`TERMINAL_RESERVE_BYTES`] of the session quota when it opens and keeps
//! [`TERMINAL_RESERVE_FRAMES`] of its frames. A non-terminal frame is refused when it would eat
//! into any open task's reserve, so an `end` is never refused for a bound and concurrent tasks
//! cannot spend each other's reserve.
//!
//! The bytes of every frame are charged before they are written, and given back if the write
//! fails, under one authority per session: an exclusive `flock` on the session's `.quota` file,
//! shared by every writer, whatever store instance or process it belongs to. The two counters in
//! that file (bytes held, bytes reserved) are only ever changed under the lock; a directory scan
//! happens only under the same lock, at `begin`, to repair what a crashed writer left behind (an
//! open task is one whose writer still holds the `flock` of its record file).

use std::fs::File;
use std::io::{Read as _, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use async_trait::async_trait;

use super::FileSystemStorage;
use super::session_authority;
use super::tool_output::{Capped, ObjectDir, blocking, cstring, invalid, io_error};
use crate::domain::errors::StorageError;
use crate::domain::models::work_record::{
    FRAME_MAX_BYTES, H16, SESSION_MAX_BYTES, TASK_MAX_FRAMES, TERMINAL_RESERVE_BYTES,
    TERMINAL_RESERVE_FRAMES,
};
use crate::domain::ports::{TaskSink, WorkRecordError, WorkRecordPort};

const RECORD_DIR: &str = "work-record";
const SUFFIX: &str = ".jsonl";
/// The session's quota state: its lock and the two counters. Not a record (no `.jsonl` suffix).
const QUOTA_FILE: &str = ".quota";

/// Every fsync of a task's record, per session (`begin`: file and directory; `end`: file; the
/// first task of a session also syncs the parent of the directory it creates).
#[cfg(any(test, feature = "test-instrumentation"))]
pub static RECORD_SYNCS: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<String, u64>>,
> = std::sync::LazyLock::new(Default::default);

/// How many record fsyncs `session` has made (a test seam).
#[cfg(any(test, feature = "test-instrumentation"))]
pub fn record_syncs(session: &str) -> u64 {
    RECORD_SYNCS.lock().get(session).copied().unwrap_or(0)
}

#[cfg(any(test, feature = "test-instrumentation"))]
fn note_sync(session: &str) {
    *RECORD_SYNCS.lock().entry(session.to_owned()).or_default() += 1;
}
#[cfg(not(any(test, feature = "test-instrumentation")))]
fn note_sync(_: &str) {}

/// The session quota. Only a `test-instrumentation` build honours the environment variable, so
/// a witness can reach the bound without 16 MiB of data.
pub(super) fn session_quota() -> u64 {
    #[cfg(feature = "test-instrumentation")]
    if let Some(n) =
        crate::infrastructure::utils::env_var_trimmed("RUSTAIN_TEST_WORK_RECORD_QUOTA_BYTES")
            .and_then(|v| v.parse().ok())
    {
        return n;
    }
    SESSION_MAX_BYTES
}

/// Marks a begin refused for want of capacity, so it cannot be confused with a filesystem
/// `EDQUOT` (`ErrorKind::QuotaExceeded`), which is a write failure.
#[derive(Debug)]
struct NoReserveMarker;

impl std::fmt::Display for NoReserveMarker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no reserve")
    }
}

impl std::error::Error for NoReserveMarker {}

/// What one session's record files hold and have reserved, kept in the session's quota file.
///
/// The one authority is the `flock` on that file: every writer of the session (a task of this
/// process or of another, through any store instance) charges bytes and reserves while holding
/// it, so the counters are never read stale and never replaced by a directory scan that a
/// concurrent writer has already outdated.
#[derive(Clone, Copy, Default)]
struct Counters {
    /// Bytes the session's record files hold (charged before they are written).
    disk: u64,
    /// Unspent terminal reserves of the open tasks.
    reserves: u64,
}

fn flock(file: &File, op: libc::c_int) -> std::io::Result<()> {
    loop {
        // SAFETY: the descriptor is valid for the call.
        if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// The session's quota file, locked for the life of the guard.
struct QuotaGuard<'a>(&'a File);

impl<'a> QuotaGuard<'a> {
    fn lock(file: &'a File) -> std::io::Result<Self> {
        flock(file, libc::LOCK_EX)?;
        Ok(Self(file))
    }

    fn read(&self) -> Option<Counters> {
        let mut raw = [0u8; 16];
        self.0.read_exact_at(&mut raw, 0).ok()?;
        Some(Counters {
            disk: u64::from_le_bytes(raw[..8].try_into().ok()?),
            reserves: u64::from_le_bytes(raw[8..].try_into().ok()?),
        })
    }

    fn write(&self, counters: Counters) -> std::io::Result<()> {
        let mut raw = [0u8; 16];
        raw[..8].copy_from_slice(&counters.disk.to_le_bytes());
        raw[8..].copy_from_slice(&counters.reserves.to_le_bytes());
        self.0.write_all_at(&raw, 0)
    }
}

impl Drop for QuotaGuard<'_> {
    fn drop(&mut self) {
        let _ = flock(self.0, libc::LOCK_UN);
    }
}

/// The counters from what is on disk: the record files' sizes and one reserve per task whose
/// writer still holds its record file's lock (a crashed or finished writer holds none). Taken
/// only under the quota lock at `begin`, when every earlier charge has reached its file.
fn recompute(dir: &ObjectDir) -> std::io::Result<Counters> {
    let mut counters = Counters::default();
    for name in dir.names()? {
        if !name.ends_with(SUFFIX) {
            continue;
        }
        let Some(file) = dir.open_file(&name)? else {
            continue;
        };
        let len = file.metadata()?.len();
        counters.disk = counters.disk.saturating_add(len);
        match flock(&file, libc::LOCK_SH | libc::LOCK_NB) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // A locked record whose last frame is its `end` is a task that is only
                // settling: it has spent its reserve already, so it holds none.
                if !ends_with_terminal(&file, len) {
                    counters.reserves = counters.reserves.saturating_add(TERMINAL_RESERVE_BYTES);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(counters)
}

/// Whether the last whole line of the record (`len` bytes) is an `end` frame.
fn ends_with_terminal(file: &File, len: u64) -> bool {
    let window = len.min(FRAME_MAX_BYTES as u64);
    let mut tail = vec![0u8; window as usize];
    if file.read_exact_at(&mut tail, len - window).is_err() || tail.last() != Some(&b'\n') {
        return false;
    }
    tail.pop();
    let line = match tail.iter().rposition(|b| *b == b'\n') {
        Some(at) => &tail[at + 1..],
        None => &tail[..],
    };
    serde_json::from_slice::<serde_json::Value>(line)
        .is_ok_and(|v| v.get("kind").and_then(|k| k.as_str()) == Some("end"))
}

/// Why a task's record cannot be snapshotted for export.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("the session has no such work record")]
    Absent,
    #[error(
        "the task's writer still holds its record (the task is running or settling); try again"
    )]
    Busy,
    #[error("the work record is larger than the task bound")]
    TooLarge,
    #[error("the work record could not be made durable ({0})")]
    NotDurable(String),
    #[error("the work record could not be read ({0})")]
    Io(String),
}

/// A task's open record file.
struct FileSink {
    file: File,
    dir: Arc<ObjectDir>,
    quota_file: File,
    session: String,
    quota: u64,
    /// The interrupted `end` appended if the sink is dropped before any terminal line.
    closing: Vec<u8>,
    state: parking_lot::Mutex<SinkState>,
}

struct SinkState {
    frames: u32,
    /// Length of the whole lines written: where a half-written line is cut back to.
    len: u64,
    /// Length of the last whole line written.
    last_len: u64,
    /// The task's terminal reserve is still counted in the session counters.
    reserve_held: bool,
    /// The terminal line paid for itself from the reserve (undone if it is retracted).
    spent: bool,
    /// A terminal line was appended (it may since have been retracted): the task is closed and
    /// nothing is appended for it again.
    terminal: bool,
    broken: bool,
}

impl FileSink {
    /// The counters under `guard`, recomputed from disk if the state is unreadable.
    fn counters(&self, guard: &QuotaGuard<'_>) -> std::io::Result<Counters> {
        match guard.read() {
            Some(counters) => Ok(counters),
            None => recompute(&self.dir),
        }
    }

    /// Give back the task's reserve and its record lock under the quota lock. This is the
    /// settlement point: the lock is released only after the terminal sync (or the retraction
    /// of an `end` that could not be synced) has finished. The reserve is given back here only
    /// if the task never spent it on its `end`.
    fn give_back_reserve(&self, state: &mut SinkState) {
        let held = std::mem::take(&mut state.reserve_held);
        if let Ok(guard) = QuotaGuard::lock(&self.quota_file) {
            if held && let Ok(mut counters) = self.counters(&guard) {
                counters.reserves = counters.reserves.saturating_sub(TERMINAL_RESERVE_BYTES);
                let _ = guard.write(counters);
            }
            let _ = flock(&self.file, libc::LOCK_UN);
        }
    }
}

impl TaskSink for FileSink {
    fn append(&self, line: &[u8], terminal: bool) -> Result<(), WorkRecordError> {
        let io = |e: std::io::Error| WorkRecordError::Io(e.to_string());
        let mut state = self.state.lock();
        if state.broken {
            return Err(WorkRecordError::Io("the record file is unusable".into()));
        }
        #[cfg(test)]
        if terminal && tests::FAIL_TERMINAL.lock().contains(&self.session) {
            return Err(WorkRecordError::Io(
                "injected terminal write failure".into(),
            ));
        }
        let frame_cap = if terminal {
            TASK_MAX_FRAMES
        } else {
            TASK_MAX_FRAMES - TERMINAL_RESERVE_FRAMES
        };
        if state.frames >= frame_cap {
            return Err(WorkRecordError::Capped);
        }
        let n = line.len() as u64;
        // Reserve the bytes under the session's quota lock before anything is written, and roll
        // the charge back if the write fails.
        let guard = QuotaGuard::lock(&self.quota_file).map_err(io)?;
        let before = self.counters(&guard).map_err(io)?;
        if !terminal
            && before
                .disk
                .saturating_add(n)
                .saturating_add(before.reserves)
                > self.quota
        {
            return Err(WorkRecordError::Capped);
        }
        // The terminal frame is paid from this task's own reserve, in the same step as its
        // bytes are charged, exactly as before 24.4. The record stays locked until the task
        // settles (`release`): an `end` that is visible but not yet synced can still be
        // retracted, so no other process may treat the record as finished. A recount does not
        // count a locked record that ends in its `end` as holding a reserve.
        let mut charged = before;
        charged.disk = charged.disk.saturating_add(n);
        let spends_reserve = terminal && state.reserve_held;
        if spends_reserve {
            charged.reserves = charged.reserves.saturating_sub(TERMINAL_RESERVE_BYTES);
        }
        guard.write(charged).map_err(io)?;
        // One `write(2)` of the whole line on an `O_APPEND` descriptor.
        #[cfg(test)]
        let written = if tests::FAIL_WRITE.lock().contains(&self.session) {
            Err(std::io::Error::other("injected write failure"))
        } else {
            (&self.file).write(line)
        };
        #[cfg(not(test))]
        let written = (&self.file).write(line);
        match written {
            Ok(done) if done == line.len() => {}
            other => {
                // Cut back a half-written line so the file still ends on a frame boundary,
                // and give the charge back.
                if self.file.set_len(state.len).is_err() {
                    state.broken = true;
                }
                let _ = guard.write(before);
                return Err(WorkRecordError::Io(match other {
                    Ok(done) => format!("short write ({done} of {} bytes)", line.len()),
                    Err(e) => e.to_string(),
                }));
            }
        }
        state.frames += 1;
        state.len += n;
        state.last_len = n;
        state.terminal |= terminal;
        if spends_reserve {
            state.reserve_held = false;
            state.spent = true;
        }
        Ok(())
    }

    fn admits(&self, len: usize) -> bool {
        let state = self.state.lock();
        if state.broken || state.frames >= TASK_MAX_FRAMES - TERMINAL_RESERVE_FRAMES {
            return false;
        }
        let Ok(guard) = QuotaGuard::lock(&self.quota_file) else {
            return false;
        };
        let Ok(counters) = self.counters(&guard) else {
            return false;
        };
        counters
            .disk
            .saturating_add(len as u64)
            .saturating_add(counters.reserves)
            <= self.quota
    }

    fn sync(&self) -> Result<(), WorkRecordError> {
        #[cfg(feature = "test-instrumentation")]
        super::settle_gate::settle_gate()?;
        #[cfg(test)]
        if tests::SLOW_SYNC.lock().contains(&self.session) {
            std::thread::sleep(std::time::Duration::from_millis(400));
            return Err(WorkRecordError::Io("injected slow sync failure".into()));
        }
        #[cfg(test)]
        if tests::FAIL_SYNC.lock().contains(&self.session) {
            return Err(WorkRecordError::Io("injected sync failure".into()));
        }
        self.file
            .sync_all()
            .map_err(|e| WorkRecordError::Io(e.to_string()))?;
        note_sync(&self.session);
        Ok(())
    }

    fn retract_last(&self) -> bool {
        let mut state = self.state.lock();
        let keep = state.len.saturating_sub(state.last_len);
        // Under the quota lock, the bytes come back to the session too.
        #[cfg(test)]
        let guard = if tests::FAIL_QUOTA_LOCK.lock().contains(&self.session) {
            Err(std::io::Error::other("injected quota lock failure"))
        } else {
            QuotaGuard::lock(&self.quota_file)
        };
        #[cfg(not(test))]
        let guard = QuotaGuard::lock(&self.quota_file);
        // The retraction is settled in one quota transaction, so without the lock it cannot be
        // made at all: the record is left as it is (the caller says the `end` may still be
        // visible) rather than truncated with counters nobody can reconcile.
        if guard.is_err() {
            return false;
        }
        if self.file.set_len(keep).is_err() {
            state.broken = true;
            return false;
        }
        let removed = state.last_len;
        state.len = keep;
        state.last_len = 0;
        state.frames = state.frames.saturating_sub(1);
        state.spent = false;
        if let Ok(guard) = &guard {
            // One quota transaction settles the whole retraction: the cut bytes go back, the
            // task relinquishes what is left of its reserve (a retracted `end` is never
            // appended again, so no reserve is restored for it) and its record lock is
            // released. No recount can see a locked, open record of a task that will never write.
            let had_reserve = std::mem::take(&mut state.reserve_held);
            // The lock goes first, so a recount fallback below sees the truth (R1-UNLOCK).
            let _ = flock(&self.file, libc::LOCK_UN);
            #[cfg(test)]
            let read = if tests::FAIL_QUOTA_READ.lock().contains(&self.session) {
                None
            } else {
                guard.read()
            };
            #[cfg(not(test))]
            let read = guard.read();
            match read {
                Some(mut counters) => {
                    counters.disk = counters.disk.saturating_sub(removed);
                    if had_reserve {
                        counters.reserves =
                            counters.reserves.saturating_sub(TERMINAL_RESERVE_BYTES);
                    }
                    let _ = guard.write(counters);
                }
                // Unreadable counters: the recount of the shortened, unlocked record is the
                // truth as it stands; no delta is applied on top of it (R1-RECOUNT).
                None => {
                    if let Ok(counters) = recompute(&self.dir) {
                        let _ = guard.write(counters);
                    }
                }
            }
        }
        // The quota lock is not held over the fsync. The shorter length must itself reach the
        // disk, or a crash can bring the cut-off `end` back; an export reads the file under its
        // own lock and makes what it read durable, so it cannot sign the cut-off `end`.
        drop(guard);
        #[cfg(test)]
        if tests::FAIL_TRUNC_SYNC.lock().contains(&self.session) {
            return false;
        }
        self.file.sync_all().is_ok()
    }

    fn release(&self) {
        let mut state = self.state.lock();
        self.give_back_reserve(&mut state);
    }
}

impl Drop for FileSink {
    fn drop(&mut self) {
        // No terminal line yet and nobody finishing the task: close it as interrupted.
        let unfinished = {
            let state = self.state.lock();
            state.reserve_held && !state.terminal
        };
        if unfinished && !self.closing.is_empty() {
            if self.append(&self.closing, true).is_ok() && self.sync().is_err() {
                let _ = self.retract_last();
            }
        }
        let mut state = self.state.lock();
        self.give_back_reserve(&mut state);
    }
}

fn file_name(task: &H16) -> String {
    format!("{}{SUFFIX}", task.as_str())
}

fn sync_dir(dir: &File, session: &str) -> std::io::Result<()> {
    dir.sync_all()?;
    note_sync(session);
    Ok(())
}

#[async_trait]
impl WorkRecordPort for FileSystemStorage {
    async fn open_task(
        &self,
        session_id: &str,
        task: &H16,
        begin_line: &[u8],
        closing_line: &[u8],
    ) -> Result<Arc<dyn TaskSink>, WorkRecordError> {
        let storage_error = |e: StorageError| WorkRecordError::Io(e.to_string());
        if crate::infrastructure::utils::sanitize_id(session_id).is_err() {
            return Err(WorkRecordError::NotPersisted);
        }
        // An invocation that never persists is silent; a session whose save was refused or
        // failed is an intended durable session that lost its persistence, and says so.
        if self.persist_refused.lock().contains(session_id) {
            return Err(WorkRecordError::Io(
                "the session could not be saved, so its work is not recorded".into(),
            ));
        }
        let existing = if tokio::fs::try_exists(&self.sessions_dir)
            .await
            .map_err(|e| WorkRecordError::Io(e.to_string()))?
        {
            session_authority::acquire_existing(&self.sessions_dir, session_id)
                .await
                .map_err(storage_error)?
        } else {
            None
        };
        let mut held = match existing {
            Some(held) => held,
            None => {
                if !self
                    .has_session_footprint(session_id)
                    .await
                    .map_err(storage_error)?
                {
                    return Err(WorkRecordError::NotPersisted);
                }
                session_authority::acquire(&self.sessions_dir, session_id)
                    .await
                    .map_err(storage_error)?
            }
        };
        self.recover(&mut held).await.map_err(storage_error)?;
        if held.record().is_some_and(|r| r.tombstone) {
            return Err(WorkRecordError::Io("the session was deleted".into()));
        }
        let (sessions, id, name) = (
            self.sessions_dir.clone(),
            session_id.to_owned(),
            file_name(task),
        );
        let quota = self.work_record_quota;
        let begin = begin_line.to_vec();
        let closing = closing_line.to_vec();
        // The finishing task owns the authority: a dropped turn cannot release the lock under a
        // running worker. A turn cancelled while `begin` runs leaves the sink with nobody to
        // finish it: its drop appends `closing` (the interrupted `end`), so the record is closed.
        let result = session_authority::owned(held, move |guard| async move {
            #[cfg(test)]
            if session_authority::fault::hit(guard.root(), "work_record_begin").await {
                return Err(StorageError::Indeterminate(
                    "injected stop before the begin frame".into(),
                ));
            }
            let opened = blocking(move || {
                let dir = match ObjectDir::open_in(&sessions, &id, RECORD_DIR, false)? {
                    Some(dir) => dir,
                    None => ObjectDir::open_in(&sessions, &id, RECORD_DIR, true)?
                        .ok_or_else(|| invalid("the work-record directory could not be created"))?,
                };
                // Each directory this open created synced its parent.
                for _ in 0..dir.created {
                    note_sync(&id);
                }
                let dir = Arc::new(dir);
                let quota_file = dir.open_state(QUOTA_FILE, libc::O_RDWR)?;
                let quota_guard = QuotaGuard::lock(&quota_file)?;
                // Every other writer is held off, so what is on disk is the truth.
                let mut counters = recompute(&dir)?;
                // The task's own reserve, the others' reserves and the begin line together
                // must fit; otherwise this task is not recorded.
                if counters
                    .disk
                    .saturating_add(begin.len() as u64)
                    .saturating_add(counters.reserves)
                    .saturating_add(TERMINAL_RESERVE_BYTES)
                    > quota
                {
                    // The recount is the truth: keep it even though this task is refused.
                    #[cfg(test)]
                    if tests::FAIL_REPAIR.lock().contains(&id) {
                        return Err(std::io::Error::other("injected quota repair failure"));
                    }
                    // A failed repair is not a capacity refusal: say so.
                    quota_guard.write(counters)?;
                    return Err(std::io::Error::other(NoReserveMarker));
                }
                #[cfg(test)]
                if tests::FAIL_BEGIN_EDQUOT.lock().contains(&id) {
                    return Err(std::io::Error::from(std::io::ErrorKind::QuotaExceeded));
                }
                // Created exclusively, append-only from the first open, and locked as an open
                // task before the lock on the quota file is given up.
                let mut file = session_authority::open_at(
                    &dir.dir,
                    &name,
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_APPEND,
                    0o600,
                )?;
                let unlink = || {
                    if let Ok(cname) = cstring(&name) {
                        // SAFETY: the directory descriptor and NUL-terminated name are valid.
                        unsafe { libc::unlinkat(dir.dir.as_raw_fd(), cname.as_ptr(), 0) };
                    }
                };
                if let Err(e) = flock(&file, libc::LOCK_EX | libc::LOCK_NB) {
                    unlink();
                    return Err(e);
                }
                let charged_to = counters;
                counters.disk = counters.disk.saturating_add(begin.len() as u64);
                counters.reserves = counters.reserves.saturating_add(TERMINAL_RESERVE_BYTES);
                if let Err(e) = quota_guard.write(counters) {
                    unlink();
                    return Err(e);
                }
                let wrote = file
                    .write_all(&begin)
                    .and_then(|()| file.sync_all())
                    .map(|()| note_sync(&id))
                    .and_then(|()| sync_dir(&dir.dir, &id));
                if let Err(e) = wrote {
                    // Nothing was reported recorded: leave no half-created record behind, and
                    // give the charge back.
                    unlink();
                    let _ = quota_guard.write(charged_to);
                    return Err(e);
                }
                drop(quota_guard);
                Ok(FileSink {
                    file,
                    dir,
                    quota_file,
                    session: id,
                    quota,
                    closing,
                    state: parking_lot::Mutex::new(SinkState {
                        frames: 1,
                        len: begin.len() as u64,
                        last_len: begin.len() as u64,
                        reserve_held: true,
                        spent: false,
                        terminal: false,
                        broken: false,
                    }),
                })
            })
            .await;
            drop(guard);
            match opened {
                Ok(sink) => Ok(Ok(sink)),
                Err(e)
                    if e.get_ref()
                        .is_some_and(|inner| inner.is::<NoReserveMarker>()) =>
                {
                    Ok(Err(WorkRecordError::NoReserve))
                }
                Err(e) => Err(io_error("failed to open the work record", e)),
            }
        })
        .await
        .map_err(storage_error)?;
        result.map(|sink| Arc::new(sink) as Arc<dyn TaskSink>)
    }
}

impl FileSystemStorage {
    /// The session's task ids, oldest name first, or `None` when it has no work record at all
    /// ("none recorded", never an empty history). Read-only, under the session authority.
    pub async fn list_work_records(&self, id: &str) -> Result<Option<Vec<String>>, StorageError> {
        let Some(held) = self.work_record_reader(id).await? else {
            return Ok(None);
        };
        let (sessions, owned) = (self.sessions_dir.clone(), id.to_owned());
        let names = blocking(move || {
            Ok(
                match ObjectDir::open_in(&sessions, &owned, RECORD_DIR, false)? {
                    Some(dir) => Some(dir.names()?),
                    None => None,
                },
            )
        })
        .await
        .map_err(|e| io_error("could not list the work record", e))?;
        drop(held);
        Ok(names.map(|names| {
            let mut tasks: Vec<String> = names
                .into_iter()
                .filter_map(|n| n.strip_suffix(SUFFIX).map(str::to_owned))
                .filter(|t| H16::new(t.clone()).is_some())
                .collect();
            tasks.sort();
            tasks
        }))
    }

    /// One task's exact bytes (at most the session quota), or `None` when it does not exist.
    pub async fn read_work_record(
        &self,
        id: &str,
        task: &str,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        let Some(task) = H16::new(task.to_owned()) else {
            return Ok(None);
        };
        let Some(held) = self.work_record_reader(id).await? else {
            return Ok(None);
        };
        let (sessions, owned, name) = (self.sessions_dir.clone(), id.to_owned(), file_name(&task));
        let found = blocking(move || {
            Ok(
                match ObjectDir::open_in(&sessions, &owned, RECORD_DIR, false)? {
                    Some(dir) => dir.read_capped(&name, SESSION_MAX_BYTES)?,
                    None => Capped::Missing,
                },
            )
        })
        .await
        .map_err(|e| io_error("could not read the work record", e))?;
        drop(held);
        match found {
            Capped::Missing => Ok(None),
            Capped::TooLarge => Err(StorageError::IoError(
                "the work record is larger than its bound".into(),
            )),
            Capped::Bytes(bytes) => Ok(Some(bytes)),
        }
    }

    /// One task's bytes for export (24.4, ADR-24-4-01): taken from the authorized record
    /// descriptor under a non-blocking shared `flock`, so a task whose writer has not finished
    /// settling its `end` (a visible `end` can still be retracted) is refused as busy. The
    /// bytes are read from, and made durable on, that same descriptor while the lock is held:
    /// a record whose writer died without settling is exported only once its content has
    /// reached the disk. At most one task's frames, never the session quota.
    pub async fn snapshot_settled_work_record(
        &self,
        id: &str,
        task: &str,
    ) -> Result<Vec<u8>, SnapshotError> {
        let Some(task) = H16::new(task.to_owned()) else {
            return Err(SnapshotError::Absent);
        };
        let held = self
            .work_record_reader(id)
            .await
            // A damaged authority record can carry stored text in its error: say only that it
            // could not be read.
            .map_err(|_| SnapshotError::Io("the session authority".into()))?
            .ok_or(SnapshotError::Absent)?;
        let (sessions, owned, name) = (self.sessions_dir.clone(), id.to_owned(), file_name(&task));
        let found = blocking(move || {
            let Some(dir) = ObjectDir::open_in(&sessions, &owned, RECORD_DIR, false)? else {
                return Ok(Err(SnapshotError::Absent));
            };
            let Some(file) = dir.open_file(&name)? else {
                return Ok(Err(SnapshotError::Absent));
            };
            match flock(&file, libc::LOCK_SH | libc::LOCK_NB) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    return Ok(Err(SnapshotError::Busy));
                }
                Err(e) => return Err(e),
            }
            let cap = u64::from(TASK_MAX_FRAMES) * FRAME_MAX_BYTES as u64;
            let mut bytes = Vec::new();
            (&file).take(cap + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > cap {
                return Ok(Err(SnapshotError::TooLarge));
            }
            if let Err(e) = file.sync_all() {
                return Ok(Err(SnapshotError::NotDurable(e.kind().to_string())));
            }
            // `file` (and its shared lock) are released here, after the bytes are durable.
            Ok(Ok(bytes))
        })
        .await
        .map_err(|e| SnapshotError::Io(e.kind().to_string()))?;
        drop(held);
        found
    }

    async fn work_record_reader(
        &self,
        id: &str,
    ) -> Result<Option<session_authority::Held>, StorageError> {
        if crate::infrastructure::utils::sanitize_id(id).is_err()
            || !tokio::fs::try_exists(&self.sessions_dir)
                .await
                .unwrap_or(false)
        {
            return Ok(None);
        }
        session_authority::acquire_existing(&self.sessions_dir, id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::filesystem::SessionLayout;
    use crate::domain::models::work_record as wr;
    use crate::domain::models::{ChatMessage, Conversation, MessageRole};
    use crate::domain::ports::StoragePort;
    use crate::infrastructure::runtime::work_record::{BeginInfo, TaskRecorder, WorkScope};

    /// Sessions whose terminal write fails (the end that cannot persist).
    pub(super) static FAIL_TERMINAL: std::sync::LazyLock<
        parking_lot::Mutex<std::collections::HashSet<String>>,
    > = std::sync::LazyLock::new(Default::default);

    /// Sessions whose `.quota` lock cannot be taken by a retraction.
    pub(super) static FAIL_QUOTA_LOCK: std::sync::LazyLock<
        parking_lot::Mutex<std::collections::HashSet<String>>,
    > = std::sync::LazyLock::new(Default::default);

    /// Sessions whose quota counters cannot be read after a retraction truncated the record.
    pub(super) static FAIL_QUOTA_READ: std::sync::LazyLock<
        parking_lot::Mutex<std::collections::HashSet<String>>,
    > = std::sync::LazyLock::new(Default::default);

    /// Sessions whose retraction cannot be synced.
    pub(super) static FAIL_TRUNC_SYNC: std::sync::LazyLock<
        parking_lot::Mutex<std::collections::HashSet<String>>,
    > = std::sync::LazyLock::new(Default::default);

    /// Sessions whose begin hits a filesystem `EDQUOT` after the capacity check.
    pub(super) static FAIL_BEGIN_EDQUOT: std::sync::LazyLock<
        parking_lot::Mutex<std::collections::HashSet<String>>,
    > = std::sync::LazyLock::new(Default::default);

    /// Sessions whose repaired counters cannot be written back.
    pub(super) static FAIL_REPAIR: std::sync::LazyLock<
        parking_lot::Mutex<std::collections::HashSet<String>>,
    > = std::sync::LazyLock::new(Default::default);

    /// Sessions whose sync takes a while and then fails.
    pub(super) static SLOW_SYNC: std::sync::LazyLock<
        parking_lot::Mutex<std::collections::HashSet<String>>,
    > = std::sync::LazyLock::new(Default::default);

    /// Sessions whose sync fails after the `end` was appended.
    pub(super) static FAIL_SYNC: std::sync::LazyLock<
        parking_lot::Mutex<std::collections::HashSet<String>>,
    > = std::sync::LazyLock::new(Default::default);

    /// Sessions whose record writes fail after their bytes were charged.
    pub(super) static FAIL_WRITE: std::sync::LazyLock<
        parking_lot::Mutex<std::collections::HashSet<String>>,
    > = std::sync::LazyLock::new(Default::default);

    fn conversation(id: &str, rows: usize) -> Conversation {
        let mut conv = Conversation {
            id: id.into(),
            title: "t".into(),
            created_at: 1,
            updated_at: 1,
            ..Default::default()
        };
        for i in 0..rows {
            conv.messages.push(ChatMessage {
                id: format!("m{i}"),
                role: if i % 2 == 0 {
                    MessageRole::User
                } else {
                    MessageRole::Assistant
                },
                content: format!("row {i}"),
                ..Default::default()
            });
        }
        conv
    }

    struct Rig {
        _dir: tempfile::TempDir,
        sessions: std::path::PathBuf,
        store: FileSystemStorage,
    }

    async fn rig(session: &str, rows: usize) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let store = FileSystemStorage::new(sessions.clone());
        if rows > 0 {
            store
                .save_conversation(&conversation(session, rows))
                .await
                .unwrap();
        }
        Rig {
            _dir: dir,
            sessions,
            store,
        }
    }

    fn task(n: u8) -> H16 {
        H16::new(format!("{n:032x}")).unwrap()
    }

    /// A one-line `begin` whose chain the test controls.
    fn begin_line(chain: &mut wr::Chain) -> Vec<u8> {
        chain
            .encode(
                1,
                &wr::Body::Begin(wr::BeginBody {
                    agent: wr::Agent {
                        id: "t".into(),
                        surface: wr::Surface::Ask,
                        parent_task: None,
                    },
                    model: wr::ModelRef {
                        provider: "p".into(),
                        model: "m".into(),
                        tier: wr::Tier::Flagship,
                    },
                    mode: wr::Mode::Normal,
                    authority: None,
                    sandbox: wr::SandboxSnapshot {
                        policy: wr::PolicyClass::Permissive,
                        network: true,
                        backend: "noop".into(),
                        enforcing: false,
                        off: true,
                        roots: vec![],
                        read_only: vec![],
                    },
                    hooks: wr::HooksState::NotInstalled,
                }),
            )
            .unwrap()
    }

    fn model_line(chain: &mut wr::Chain, call: u32) -> Vec<u8> {
        chain
            .encode(
                2,
                &wr::Body::Model(wr::ModelBody {
                    model: wr::ModelRef {
                        provider: "p".into(),
                        model: "m".into(),
                        tier: wr::Tier::Flagship,
                    },
                    call,
                }),
            )
            .unwrap()
    }

    fn interrupted_end_line(chain: &mut wr::Chain) -> Vec<u8> {
        chain
            .encode(
                3,
                &wr::Body::End(wr::EndBody {
                    outcome: wr::EndOutcome::Interrupted,
                    complete: true,
                    gaps: vec![],
                    totals: wr::Totals::default(),
                    authority: None,
                }),
            )
            .unwrap()
    }

    fn end_line(chain: &mut wr::Chain) -> Vec<u8> {
        chain
            .encode(
                3,
                &wr::Body::End(wr::EndBody {
                    outcome: wr::EndOutcome::Completed,
                    complete: true,
                    gaps: vec![],
                    totals: wr::Totals::default(),
                    authority: None,
                }),
            )
            .unwrap()
    }

    async fn open(
        store: &FileSystemStorage,
        session: &str,
        n: u8,
    ) -> (Arc<dyn TaskSink>, wr::Chain) {
        let mut chain = wr::Chain::new(task(n));
        let line = begin_line(&mut chain);
        let closing = interrupted_end_line(&mut chain.clone());
        let sink = store
            .open_task(session, &task(n), &line, &closing)
            .await
            .expect("opens");
        (sink, chain)
    }

    #[tokio::test]
    async fn frame_task_and_session_bounds_hold_and_flag_a_gap() {
        // The task bound: 248 non-terminal frames (the begin is one), the last 8 are reserved.
        let rig = rig("s", 1).await;
        let (sink, mut chain) = open(&rig.store, "s", 1).await;
        let mut appended = 1;
        loop {
            let line = model_line(&mut chain.clone(), 0);
            if sink.admits(line.len()) {
                let line = model_line(&mut chain, 0);
                sink.append(&line, false).unwrap();
                appended += 1;
            } else {
                assert_eq!(sink.append(&line, false), Err(WorkRecordError::Capped));
                break;
            }
        }
        assert_eq!(appended, TASK_MAX_FRAMES - TERMINAL_RESERVE_FRAMES);
        // `end` is still written at the frame cap.
        sink.append(&end_line(&mut chain), true).unwrap();
        let bytes = std::fs::read(
            rig.sessions
                .join("s/work-record")
                .join(format!("{}.jsonl", task(1).as_str())),
        )
        .unwrap();
        let record = wr::read(&bytes).unwrap();
        assert_eq!(record.status, wr::Status::Ended(wr::EndOutcome::Completed));
        assert_eq!(
            record.frames.len() as u32,
            TASK_MAX_FRAMES - TERMINAL_RESERVE_FRAMES + 1
        );
    }

    #[tokio::test]
    async fn end_is_written_at_the_frame_cap_and_the_session_quota() {
        let mut rig = rig("s", 1).await;
        // Room for the begin, a few frames and the reserve, and no more.
        rig.store.work_record_quota = 3 * 1024 + TERMINAL_RESERVE_BYTES;
        let (sink, mut chain) = open(&rig.store, "s", 1).await;
        let mut refused = false;
        for _ in 0..64 {
            let line = model_line(&mut chain.clone(), 0);
            if sink.append(&line, false).is_err() {
                refused = true;
                break;
            }
            model_line(&mut chain, 0);
        }
        assert!(refused, "the session quota refuses a non-terminal frame");
        sink.append(&end_line(&mut chain), true)
            .expect("the reserved terminal capacity is never refused for a bound");
    }

    #[tokio::test]
    async fn concurrent_tasks_share_the_session_quota_without_starving_an_end() {
        let mut rig = rig("s", 1).await;
        rig.store.work_record_quota = 2 * TERMINAL_RESERVE_BYTES + 3 * 1024;
        let (a, mut chain_a) = open(&rig.store, "s", 1).await;
        let (b, mut chain_b) = open(&rig.store, "s", 2).await;
        // Both tasks fill whatever non-terminal room there is, in turn.
        let mut progress = true;
        while progress {
            progress = false;
            for (sink, chain) in [(&a, &mut chain_a), (&b, &mut chain_b)] {
                let mut trial = chain.clone();
                let line = model_line(&mut trial, 0);
                if sink.append(&line, false).is_ok() {
                    *chain = trial;
                    progress = true;
                }
            }
        }
        // Neither can have spent the other's reserve: both ends persist.
        a.append(&end_line(&mut chain_a), true).unwrap();
        b.append(&end_line(&mut chain_b), true).unwrap();
        for n in [1u8, 2] {
            let file = rig
                .sessions
                .join("s/work-record")
                .join(format!("{}.jsonl", task(n).as_str()));
            let record = wr::read(&std::fs::read(file).unwrap()).unwrap();
            assert_eq!(record.status, wr::Status::Ended(wr::EndOutcome::Completed));
        }
    }

    fn scope(workspace: &std::path::Path) -> Arc<WorkScope> {
        Arc::new(WorkScope {
            surface: wr::Surface::Ask,
            agent_id: "rustain".into(),
            parent_task: None,
            enabled: true,
            sandbox: Arc::new(crate::domain::models::SandboxSession::off()),
            workspace: workspace.to_path_buf(),
            pricing: Arc::new(Default::default()),
            authority: None,
        })
    }

    fn info() -> BeginInfo {
        BeginInfo {
            provider: "p".into(),
            model: "m".into(),
            tier: wr::Tier::Flagship,
            mode: crate::domain::models::PermissionMode::Normal,
            hooks_installed: false,
        }
    }

    fn notices(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::domain::events::AppEvent>,
    ) -> usize {
        let mut count = 0;
        while let Ok(event) = rx.try_recv() {
            if matches!(event, crate::domain::events::AppEvent::SystemNotice { .. }) {
                count += 1;
            }
        }
        count
    }

    #[tokio::test]
    async fn a_task_without_reserve_is_unrecorded_with_one_notice() {
        let mut rig = rig("s-noreserve", 1).await;
        rig.store.work_record_quota = TERMINAL_RESERVE_BYTES + 1500;
        let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let scope = scope(std::path::Path::new("/w"));
        let first = TaskRecorder::new(
            scope.clone(),
            port.clone(),
            "s-noreserve".into(),
            tx.clone(),
        );
        first.begin(info()).await;
        assert_eq!(notices(&mut rx), 0, "the first task fits");
        for _ in 0..2 {
            let starved = TaskRecorder::new(
                scope.clone(),
                port.clone(),
                "s-noreserve".into(),
                tx.clone(),
            );
            starved.begin(info()).await;
        }
        assert_eq!(
            notices(&mut rx),
            1,
            "one notice per session, not one per refused task"
        );
        let files = record_paths(&rig.sessions.join("s-noreserve/work-record")).len();
        assert_eq!(
            files, 1,
            "a task without a reserve leaves no half-made record"
        );
    }

    #[tokio::test]
    async fn a_failed_begin_write_is_surfaced_and_the_turn_completes() {
        let rig = rig("s-failbegin", 1).await;
        session_authority::fault::arm(
            &rig.sessions,
            "work_record_begin",
            session_authority::fault::Action::Fail,
        );
        let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let recorder = TaskRecorder::new(
            scope(std::path::Path::new("/w")),
            port,
            "s-failbegin".into(),
            tx,
        );
        recorder.begin(info()).await;
        // Everything after a failed begin is inert: the turn goes on, nothing panics, nothing
        // is written, and the user saw exactly one error.
        recorder.call_admitted(crate::domain::models::PermissionMode::Normal);
        recorder
            .finish(
                false,
                "s-failbegin",
                &crate::adapters::noop::NoOpUsageLedger,
            )
            .await;
        // Visible, but never an error that fails the turn.
        match rx.try_recv() {
            Ok(crate::domain::events::AppEvent::SystemNotice { level, .. }) => assert_eq!(
                level,
                crate::domain::models::NoticeLevel::Advisory,
                "a failed record write never reads as a provider failure"
            ),
            other => panic!("one notice expected: {other:?}"),
        }
        assert_eq!(
            notices(&mut rx),
            0,
            "the one notice was already taken above"
        );
        let dir = rig.sessions.join("s-failbegin/work-record");
        let files = std::fs::read_dir(dir).map(|d| d.count()).unwrap_or(0);
        assert_eq!(files, 0);
    }

    #[tokio::test]
    async fn an_end_that_cannot_persist_reads_open_after_one_notice() {
        let rig = rig("s-noend", 1).await;
        let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let recorder = TaskRecorder::new(
            scope(std::path::Path::new("/w")),
            port,
            "s-noend".into(),
            tx,
        );
        recorder.begin(info()).await;
        FAIL_TERMINAL.lock().insert("s-noend".into());
        recorder
            .finish(false, "s-noend", &crate::adapters::noop::NoOpUsageLedger)
            .await;
        FAIL_TERMINAL.lock().remove("s-noend");
        assert_eq!(notices(&mut rx), 1);
        let file = record_paths(&rig.sessions.join("s-noend/work-record")).remove(0);
        let record = wr::read(&std::fs::read(file).unwrap()).unwrap();
        assert_eq!(
            record.status,
            wr::Status::Open,
            "indistinguishable from a crash"
        );
    }

    /// The `end` was appended but could not be made durable (normal and interrupted paths): it
    /// is retracted, the record reads `open` with one notice, and the session gets the bytes
    /// back. The retract approach cannot stamp `write_failed` into the file (a record has one
    /// terminal frame and the schema is closed), so the gap is named by the notice only.
    #[tokio::test]
    async fn an_end_that_cannot_be_synced_is_retracted_and_the_record_reads_open() {
        for interrupted in [false, true] {
            let session = format!("s-nosync-{interrupted}");
            let rig = rig(&session, 1).await;
            let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let recorder =
                TaskRecorder::new(scope(std::path::Path::new("/w")), port, session.clone(), tx);
            recorder.begin(info()).await;
            recorder.call_admitted(crate::domain::models::PermissionMode::Normal);
            FAIL_SYNC.lock().insert(session.clone());
            if interrupted {
                drop(crate::infrastructure::runtime::work_record::WorkGuard::new(
                    Some(recorder),
                ));
            } else {
                recorder
                    .finish(false, &session, &crate::adapters::noop::NoOpUsageLedger)
                    .await;
            }
            FAIL_SYNC.lock().remove(&session);
            assert_eq!(notices(&mut rx), 1, "interrupted={interrupted}");
            let dir = rig.sessions.join(&session).join("work-record");
            let file = record_paths(&dir).remove(0);
            let bytes = std::fs::read(&file).unwrap();
            let record = wr::read(&bytes).unwrap();
            assert_eq!(record.status, wr::Status::Open, "interrupted={interrupted}");
            assert!(record.end().is_none());
            assert_eq!(quota_counters(&dir), (bytes.len() as u64, 0));
        }
    }

    /// K2: a session that never persists is recorded nowhere and says nothing; a session whose
    /// pre-turn save failed (an intended durable session) is not recorded either, but says so.
    #[tokio::test]
    async fn failed_persistence_is_noticed_but_a_nonpersisting_invocation_is_silent() {
        // No persisted state at all: not a failure.
        let silent = rig("s-nonpersisting", 0).await;
        let port: Arc<dyn WorkRecordPort> = Arc::new(silent.store.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let recorder = TaskRecorder::new(
            scope(std::path::Path::new("/w")),
            port,
            "s-nonpersisting".into(),
            tx,
        );
        recorder.begin(info()).await;
        assert_eq!(notices(&mut rx), 0);
        assert!(!silent.sessions.join("s-nonpersisting/work-record").exists());
        // A session that exists on disk whose save was refused: the same absence, but told.
        let lost = rig("s-lost", 1).await;
        lost.store.note_persistence_refused("s-lost");
        let port: Arc<dyn WorkRecordPort> = Arc::new(lost.store.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let recorder =
            TaskRecorder::new(scope(std::path::Path::new("/w")), port, "s-lost".into(), tx);
        recorder.begin(info()).await;
        assert_eq!(notices(&mut rx), 1, "failed persistence is not silent");
        assert!(!lost.sessions.join("s-lost/work-record").exists());
    }

    /// K1: the turn awaiting `begin` is cancelled while the file is being made (the worker that
    /// owns it survives): the file's owner closes the record with an interrupted `end`.
    #[tokio::test]
    async fn a_turn_cancelled_during_begin_leaves_a_closed_record() {
        let rig = rig("s-cancel-begin", 1).await;
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        session_authority::fault::arm(
            &rig.sessions,
            "work_record_begin",
            session_authority::fault::Action::Pause {
                reached: reached_tx,
                release: release_rx,
            },
        );
        let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let recorder = TaskRecorder::new(
            scope(std::path::Path::new("/w")),
            port,
            "s-cancel-begin".into(),
            tx,
        );
        let begin = tokio::spawn({
            let recorder = recorder.clone();
            async move { recorder.begin(info()).await }
        });
        reached_rx.await.unwrap();
        // The turn is dropped mid-`begin` (its guard fires with the recorder still `New`).
        begin.abort();
        let _ = begin.await;
        drop(crate::infrastructure::runtime::work_record::WorkGuard::new(
            Some(recorder),
        ));
        release_tx.send(()).unwrap();
        let dir = rig.sessions.join("s-cancel-begin/work-record");
        let record = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(file) = record_paths(&dir).into_iter().next()
                    && let Ok(record) = wr::read(&std::fs::read(file).unwrap())
                    && record.end().is_some()
                {
                    return record;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the abandoned record was closed");
        assert_eq!(
            record.status,
            wr::Status::Ended(wr::EndOutcome::Interrupted)
        );
        assert_eq!(record.frames.len(), 2);
        let bytes = std::fs::read(record_paths(&dir).remove(0)).unwrap();
        assert_eq!(quota_counters(&dir), (bytes.len() as u64, 0));
    }

    /// F2(b): the `end` could not even be appended and the sync fails too: nothing is cut, the
    /// valid frames before stay (a begin-only task keeps its begin).
    #[tokio::test]
    async fn a_failed_end_append_never_cuts_the_frames_before_it() {
        let rig = rig("s-noappend", 1).await;
        let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let recorder = TaskRecorder::new(
            scope(std::path::Path::new("/w")),
            port,
            "s-noappend".into(),
            tx,
        );
        recorder.begin(info()).await;
        FAIL_TERMINAL.lock().insert("s-noappend".into());
        FAIL_SYNC.lock().insert("s-noappend".into());
        recorder
            .finish(false, "s-noappend", &crate::adapters::noop::NoOpUsageLedger)
            .await;
        FAIL_TERMINAL.lock().remove("s-noappend");
        FAIL_SYNC.lock().remove("s-noappend");
        assert_eq!(notices(&mut rx), 1);
        let dir = rig.sessions.join("s-noappend/work-record");
        let record = wr::read(&std::fs::read(record_paths(&dir).remove(0)).unwrap()).unwrap();
        assert_eq!(record.frames.len(), 1, "the begin was not truncated away");
        assert_eq!(record.status, wr::Status::Open);
    }

    /// F2(a): the turn is dropped while it awaits the blocking sync: the worker still cuts the
    /// unsynced `end` off and raises the notice.
    #[tokio::test]
    async fn an_abort_while_awaiting_the_sync_still_retracts_and_notices() {
        let rig = rig("s-abort-sync", 1).await;
        let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let recorder = TaskRecorder::new(
            scope(std::path::Path::new("/w")),
            port,
            "s-abort-sync".into(),
            tx,
        );
        recorder.begin(info()).await;
        SLOW_SYNC.lock().insert("s-abort-sync".into());
        let finishing = tokio::spawn({
            let recorder = recorder.clone();
            async move {
                recorder
                    .finish(
                        false,
                        "s-abort-sync",
                        &crate::adapters::noop::NoOpUsageLedger,
                    )
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        finishing.abort();
        let _ = finishing.await;
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        SLOW_SYNC.lock().remove("s-abort-sync");
        assert_eq!(notices(&mut rx), 1);
        let dir = rig.sessions.join("s-abort-sync/work-record");
        let record = wr::read(&std::fs::read(record_paths(&dir).remove(0)).unwrap()).unwrap();
        assert_eq!(record.status, wr::Status::Open);
        assert!(record.end().is_none());
    }

    /// A ledger whose every read fails.
    struct FailingLedger;

    #[async_trait::async_trait]
    impl crate::domain::ports::UsageLedgerPort for FailingLedger {
        async fn append(
            &self,
            _: crate::domain::models::UsageLedgerEntry,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn read_session(
            &self,
            _: &str,
        ) -> Result<Vec<crate::domain::models::UsageLedgerEntry>, StorageError> {
            Err(StorageError::IoError("unreadable".into()))
        }
        async fn read_since(
            &self,
            _: i64,
            _: crate::domain::ports::LedgerReadMode,
        ) -> Result<Vec<crate::domain::models::UsageLedgerEntry>, StorageError> {
            Err(StorageError::IoError("unreadable".into()))
        }
    }

    /// K3: the session's claims go with its last open task, on every path (an unreadable ledger
    /// included), and not before.
    #[tokio::test]
    async fn the_claims_of_a_session_go_with_its_last_task_on_every_path() {
        use crate::infrastructure::runtime::work_record::claims_held;
        let rig = rig("s-claims", 1).await;
        let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
        let entry = crate::domain::models::UsageLedgerEntry {
            timestamp_ms: 0,
            session_id: "s".into(),
            conversation_id: "s".into(),
            provider_id: "p".into(),
            model: "m".into(),
            tier: crate::domain::models::ModelTier::Flagship,
            step_kind: None,
            escalation_reason: crate::domain::models::EscalationReason::None,
            usage: crate::domain::models::TokenUsage {
                tokens_in: 1,
                tokens_out: 1,
                parent_ctx: 0,
                cache_creation_tokens: None,
                cache_read_tokens: None,
                reasoning_tokens: None,
            },
            provenance: None,
            child: None,
        };
        let new_task = || {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            TaskRecorder::new(
                scope(std::path::Path::new("/w")),
                port.clone(),
                "s-claims".into(),
                tx,
            )
        };
        let (a, b) = (new_task(), new_task());
        a.begin(info()).await;
        b.begin(info()).await;
        a.claim_row(&entry);
        b.claim_row(&entry);
        assert_eq!(claims_held("s-claims"), 2);
        a.finish(false, "s-claims", &FailingLedger).await;
        assert_eq!(
            claims_held("s-claims"),
            2,
            "another task is still recording"
        );
        b.finish(false, "s-claims", &FailingLedger).await;
        assert_eq!(
            claims_held("s-claims"),
            0,
            "the last task out closes the window"
        );
        // The interrupted path too.
        let c = new_task();
        c.begin(info()).await;
        c.claim_row(&entry);
        drop(crate::infrastructure::runtime::work_record::WorkGuard::new(
            Some(c),
        ));
        assert_eq!(claims_held("s-claims"), 0);
    }

    /// C2: a refused `begin` still persists the repaired counters, so a live task of the session
    /// is not starved by a crashed writer's leftover reserve.
    #[tokio::test]
    async fn a_refused_begin_keeps_the_repair_it_made() {
        let mut rig = rig("s-refuse", 1).await;
        let task_one = task(1);
        let begin_len = begin_line(&mut wr::Chain::new(task_one.clone())).len() as u64;
        let frame_len = {
            let mut chain = wr::Chain::new(task_one);
            begin_line(&mut chain);
            model_line(&mut chain, 0).len() as u64
        };
        rig.store.work_record_quota = begin_len + frame_len + TERMINAL_RESERVE_BYTES + 10;
        let (live, chain) = open(&rig.store, "s-refuse", 1).await;
        let dir = rig.sessions.join("s-refuse/work-record");
        // A crashed writer's reserve is still charged.
        let raw = std::fs::read(dir.join(QUOTA_FILE)).unwrap();
        let mut forged = raw.clone();
        let leaked =
            u64::from_le_bytes(raw[8..16].try_into().unwrap()) + 2 * TERMINAL_RESERVE_BYTES;
        forged[8..16].copy_from_slice(&leaked.to_le_bytes());
        std::fs::write(dir.join(QUOTA_FILE), forged).unwrap();
        assert!(
            !live.admits(frame_len as usize),
            "the leak starves the live task"
        );
        // Another task is refused (no room), and its recount repairs the counters.
        let mut other = wr::Chain::new(task(2));
        let line = begin_line(&mut other);
        let closing = interrupted_end_line(&mut other.clone());
        assert!(
            rig.store
                .open_task("s-refuse", &task(2), &line, &closing)
                .await
                .is_err()
        );
        assert!(
            live.admits(frame_len as usize),
            "the refused begin kept the repair"
        );
        let mut chain = chain;
        live.append(&model_line(&mut chain, 0), false).unwrap();
    }

    /// A ledger holding one row.
    struct OneRow(crate::domain::models::UsageLedgerEntry);

    #[async_trait::async_trait]
    impl crate::domain::ports::UsageLedgerPort for OneRow {
        async fn append(
            &self,
            _: crate::domain::models::UsageLedgerEntry,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn read_session(
            &self,
            _: &str,
        ) -> Result<Vec<crate::domain::models::UsageLedgerEntry>, StorageError> {
            Ok(vec![self.0.clone()])
        }
        async fn read_since(
            &self,
            _: i64,
            _: crate::domain::ports::LedgerReadMode,
        ) -> Result<Vec<crate::domain::models::UsageLedgerEntry>, StorageError> {
            Ok(vec![self.0.clone()])
        }
    }

    fn row_at(timestamp_ms: i64) -> crate::domain::models::UsageLedgerEntry {
        crate::domain::models::UsageLedgerEntry {
            timestamp_ms,
            session_id: "s".into(),
            conversation_id: "s".into(),
            provider_id: "p".into(),
            model: "m".into(),
            tier: crate::domain::models::ModelTier::Flagship,
            step_kind: None,
            escalation_reason: crate::domain::models::EscalationReason::None,
            usage: crate::domain::models::TokenUsage {
                tokens_in: 1,
                tokens_out: 1,
                parent_ctx: 0,
                cache_creation_tokens: None,
                cache_read_tokens: None,
                reasoning_tokens: None,
            },
            provenance: None,
            child: None,
        }
    }

    /// P1: an interrupt owner that waits for record settlement never sees the record mid-sync:
    /// the turn is aborted while its worker syncs, and once settlement returns the record is
    /// settled (the unsynced `end` cut off and the notice raised).
    #[tokio::test]
    async fn settling_waits_for_the_sync_worker_of_an_aborted_turn() {
        let rig = rig("s-settle", 1).await;
        let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let recorder = TaskRecorder::new(
            scope(std::path::Path::new("/w")),
            port,
            "s-settle".into(),
            tx,
        );
        recorder.begin(info()).await;
        SLOW_SYNC.lock().insert("s-settle".into());
        let finishing = tokio::spawn({
            let recorder = recorder.clone();
            async move {
                recorder
                    .finish(false, "s-settle", &crate::adapters::noop::NoOpUsageLedger)
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        finishing.abort();
        assert!(
            finishing.await.unwrap_err().is_cancelled(),
            "the turn was really aborted"
        );
        crate::infrastructure::runtime::work_record::settle_records("s-settle").await;
        SLOW_SYNC.lock().remove("s-settle");
        // Read at the moment settlement returns: no `end` visible, the notice already raised.
        let dir = rig.sessions.join("s-settle/work-record");
        let record = wr::read(&std::fs::read(record_paths(&dir).remove(0)).unwrap()).unwrap();
        assert_eq!(record.status, wr::Status::Open);
        assert_eq!(notices(&mut rx), 1);
        // Nothing settling: immediate.
        crate::infrastructure::runtime::work_record::settle_records("s-never-recorded").await;
    }

    /// P2a: a task that claims a row and finishes between another's window start and its
    /// registration must not close the claims window under it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_task_finishing_right_after_anothers_window_start_leaves_it_its_claims() {
        use crate::infrastructure::runtime::work_record::BEGIN_HOOKS;
        let rig = rig("s-start", 1).await;
        let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
        let new_task = || {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            TaskRecorder::new(
                scope(std::path::Path::new("/w")),
                port.clone(),
                "s-start".into(),
                tx,
            )
        };
        let (a, b) = (new_task(), new_task());
        a.begin(info()).await;
        let (sampled_tx, sampled_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (sampled_tx, go_rx) = (
            parking_lot::Mutex::new(sampled_tx),
            parking_lot::Mutex::new(go_rx),
        );
        BEGIN_HOOKS.lock().insert(
            "s-start".into(),
            Arc::new(move || {
                let _ = sampled_tx.lock().send(());
                let _ = go_rx.lock().recv();
            }),
        );
        let opening = tokio::spawn({
            let b = b.clone();
            async move { b.begin(info()).await }
        });
        tokio::task::spawn_blocking(move || sampled_rx.recv())
            .await
            .unwrap()
            .unwrap();
        BEGIN_HOOKS.lock().remove("s-start");
        let entry = row_at(chrono::Utc::now().timestamp_millis() + 1);
        a.claim_row(&entry);
        a.finish(false, "s-start", &OneRow(entry.clone())).await;
        go_tx.send(()).unwrap();
        opening.await.unwrap();
        b.finish(false, "s-start", &OneRow(entry)).await;
        let dir = rig.sessions.join("s-start/work-record");
        for path in record_paths(&dir) {
            let record = wr::read(&std::fs::read(path).unwrap()).unwrap();
            let end = record.end().expect("ended");
            assert!(
                end.complete,
                "another task's row is not a gap: {:?}",
                end.gaps
            );
        }
    }

    /// P2b: a filesystem `EDQUOT` is a write failure; only the capacity comparison is `NoReserve`.
    #[tokio::test]
    async fn a_filesystem_quota_error_is_a_write_failure_not_no_reserve() {
        let mut rig = rig("s-edquot", 1).await;
        rig.store.work_record_quota = TERMINAL_RESERVE_BYTES + 1500;
        let mut chain = wr::Chain::new(task(1));
        let line = begin_line(&mut chain);
        let closing = interrupted_end_line(&mut chain.clone());
        FAIL_BEGIN_EDQUOT.lock().insert("s-edquot".into());
        let refused = rig
            .store
            .open_task("s-edquot", &task(1), &line, &closing)
            .await;
        FAIL_BEGIN_EDQUOT.lock().remove("s-edquot");
        assert!(
            matches!(refused, Err(WorkRecordError::Io(_))),
            "{:?}",
            refused.err()
        );
        // A genuine capacity refusal stays `NoReserve`.
        rig.store.work_record_quota = 10;
        let refused = rig
            .store
            .open_task("s-edquot", &task(1), &line, &closing)
            .await;
        assert!(
            matches!(refused, Err(WorkRecordError::NoReserve)),
            "{:?}",
            refused.err()
        );
    }

    /// P2c: a directory enumeration that fails part-way fails the begin and leaves the quota
    /// counters as they were.
    #[tokio::test]
    async fn an_incomplete_directory_scan_fails_the_begin_and_changes_no_counter() {
        let rig = rig("s-scan", 1).await;
        let (_live, _) = open(&rig.store, "s-scan", 1).await;
        let dir = rig.sessions.join("s-scan/work-record");
        std::fs::write(dir.join(".inject-readdir-failure"), b"").unwrap();
        let before = std::fs::read(dir.join(QUOTA_FILE)).unwrap();
        let mut chain = wr::Chain::new(task(2));
        let line = begin_line(&mut chain);
        let closing = interrupted_end_line(&mut chain.clone());
        let refused = rig
            .store
            .open_task("s-scan", &task(2), &line, &closing)
            .await;
        assert!(
            matches!(refused, Err(WorkRecordError::Io(_))),
            "{:?}",
            refused.err()
        );
        assert_eq!(std::fs::read(dir.join(QUOTA_FILE)).unwrap(), before);
        assert_eq!(record_paths(&dir).len(), 1, "no second record was made");
    }

    /// P2d: when the cut-off of an unsynced `end` cannot itself be synced, the notice says the
    /// `end` may reappear after a crash.
    #[tokio::test]
    async fn an_unsynced_retraction_is_named_in_the_notice() {
        let rig = rig("s-truncsync", 1).await;
        let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let recorder = TaskRecorder::new(
            scope(std::path::Path::new("/w")),
            port,
            "s-truncsync".into(),
            tx,
        );
        recorder.begin(info()).await;
        FAIL_SYNC.lock().insert("s-truncsync".into());
        FAIL_TRUNC_SYNC.lock().insert("s-truncsync".into());
        recorder
            .finish(
                false,
                "s-truncsync",
                &crate::adapters::noop::NoOpUsageLedger,
            )
            .await;
        FAIL_SYNC.lock().remove("s-truncsync");
        FAIL_TRUNC_SYNC.lock().remove("s-truncsync");
        match rx.try_recv() {
            Ok(crate::domain::events::AppEvent::SystemNotice { message, .. }) => {
                assert!(message.contains("reappear after a crash"), "{message}")
            }
            other => panic!("one notice expected: {other:?}"),
        }
    }

    /// C4: a refused `begin` whose counter repair cannot be written is a write failure, not a
    /// capacity refusal.
    #[tokio::test]
    async fn a_failed_quota_repair_is_not_reported_as_no_reserve() {
        let mut rig = rig("s-repairfail", 1).await;
        rig.store.work_record_quota = TERMINAL_RESERVE_BYTES + 1500;
        let (_live, _) = open(&rig.store, "s-repairfail", 1).await;
        let mut chain = wr::Chain::new(task(2));
        let line = begin_line(&mut chain);
        let closing = interrupted_end_line(&mut chain.clone());
        let refused = rig
            .store
            .open_task("s-repairfail", &task(2), &line, &closing)
            .await;
        assert!(
            matches!(refused, Err(WorkRecordError::NoReserve)),
            "control"
        );
        FAIL_REPAIR.lock().insert("s-repairfail".into());
        let refused = rig
            .store
            .open_task("s-repairfail", &task(2), &line, &closing)
            .await;
        FAIL_REPAIR.lock().remove("s-repairfail");
        assert!(
            matches!(refused, Err(WorkRecordError::Io(_))),
            "{:?}",
            refused.err()
        );
    }

    /// K4: a task that finishes while another is still opening its record must not close the
    /// session's claims window under the opener (which would read the finisher's row as nobody's).
    #[tokio::test]
    async fn a_task_finishing_during_anothers_open_leaves_its_claims_to_the_opener() {
        struct OneRow(crate::domain::models::UsageLedgerEntry);
        #[async_trait::async_trait]
        impl crate::domain::ports::UsageLedgerPort for OneRow {
            async fn append(
                &self,
                _: crate::domain::models::UsageLedgerEntry,
            ) -> Result<(), StorageError> {
                Ok(())
            }
            async fn read_session(
                &self,
                _: &str,
            ) -> Result<Vec<crate::domain::models::UsageLedgerEntry>, StorageError> {
                Ok(vec![self.0.clone()])
            }
            async fn read_since(
                &self,
                _: i64,
                _: crate::domain::ports::LedgerReadMode,
            ) -> Result<Vec<crate::domain::models::UsageLedgerEntry>, StorageError> {
                Ok(vec![self.0.clone()])
            }
        }
        let rig = rig("s-window", 1).await;
        let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
        let new_task = || {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            TaskRecorder::new(
                scope(std::path::Path::new("/w")),
                port.clone(),
                "s-window".into(),
                tx,
            )
        };
        let (a, b) = (new_task(), new_task());
        a.begin(info()).await;
        // B starts opening and is held inside the owned worker.
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        session_authority::fault::arm(
            &rig.sessions,
            "work_record_begin",
            session_authority::fault::Action::Pause {
                reached: reached_tx,
                release: release_rx,
            },
        );
        let opening = tokio::spawn({
            let b = b.clone();
            async move { b.begin(info()).await }
        });
        reached_rx.await.unwrap();
        // A claims a row inside B's window and finishes meanwhile.
        let entry = crate::domain::models::UsageLedgerEntry {
            timestamp_ms: chrono::Utc::now().timestamp_millis() + 1,
            session_id: "s".into(),
            conversation_id: "s".into(),
            provider_id: "p".into(),
            model: "m".into(),
            tier: crate::domain::models::ModelTier::Flagship,
            step_kind: None,
            escalation_reason: crate::domain::models::EscalationReason::None,
            usage: crate::domain::models::TokenUsage {
                tokens_in: 1,
                tokens_out: 1,
                parent_ctx: 0,
                cache_creation_tokens: None,
                cache_read_tokens: None,
                reasoning_tokens: None,
            },
            provenance: None,
            child: None,
        };
        a.claim_row(&entry);
        a.finish(false, "s-window", &OneRow(entry.clone())).await;
        release_tx.send(()).unwrap();
        opening.await.unwrap();
        b.finish(false, "s-window", &OneRow(entry)).await;
        let dir = rig.sessions.join("s-window/work-record");
        let ended: Vec<_> = record_paths(&dir)
            .into_iter()
            .map(|p| wr::read(&std::fs::read(p).unwrap()).unwrap())
            .collect();
        assert_eq!(ended.len(), 2);
        for record in ended {
            let end = record.end().expect("ended");
            assert!(
                end.complete,
                "a row of another task is not a gap: {:?}",
                end.gaps
            );
        }
    }

    /// C3: a `.quota` that is a second name of another file is refused before it is locked or
    /// written.
    #[tokio::test]
    async fn a_hard_linked_quota_file_is_refused() {
        let rig = rig("s-linked", 1).await;
        let (first, _) = open(&rig.store, "s-linked", 1).await;
        drop(first);
        let dir = rig.sessions.join("s-linked/work-record");
        std::fs::hard_link(dir.join(QUOTA_FILE), dir.join("alias")).unwrap();
        let mut chain = wr::Chain::new(task(2));
        let line = begin_line(&mut chain);
        let closing = interrupted_end_line(&mut chain.clone());
        assert!(
            rig.store
                .open_task("s-linked", &task(2), &line, &closing)
                .await
                .is_err()
        );
    }

    /// M2: a session directory that exists but has no `work-record/` creates one directory:
    /// four syncs for its first task (a flat session's five and an existing directory's three are
    /// counted in `a_task_makes_three_syncs_and_each_created_directory_adds_one`).
    #[tokio::test]
    async fn a_session_directory_without_a_record_directory_makes_four_syncs() {
        use std::os::unix::fs::PermissionsExt;
        let rig = rig("s-dir4", 2).await;
        let session_dir = rig.sessions.join("s-dir4");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let recorder =
            TaskRecorder::new(scope(std::path::Path::new("/w")), port, "s-dir4".into(), tx);
        let before = syncs("s-dir4");
        recorder.begin(info()).await;
        recorder
            .finish(false, "s-dir4", &crate::adapters::noop::NoOpUsageLedger)
            .await;
        assert_eq!(syncs("s-dir4") - before, 4);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_tasks_never_interleave_a_frame() {
        let rig = rig("s-conc", 1).await;
        let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let (port, scope) = (port.clone(), scope(std::path::Path::new("/w")));
            tasks.push(tokio::spawn(async move {
                let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
                let recorder = TaskRecorder::new(scope, port, "s-conc".into(), tx);
                recorder.begin(info()).await;
                for call in 0..60u32 {
                    let entry = crate::domain::models::UsageLedgerEntry {
                        timestamp_ms: 0,
                        session_id: "s".into(),
                        conversation_id: "s".into(),
                        provider_id: "p".into(),
                        model: format!("m{}", call % 2),
                        tier: crate::domain::models::ModelTier::Flagship,
                        step_kind: None,
                        escalation_reason: crate::domain::models::EscalationReason::None,
                        usage: crate::domain::models::TokenUsage {
                            tokens_in: call,
                            tokens_out: 0,
                            parent_ctx: 0,
                            cache_creation_tokens: None,
                            cache_read_tokens: None,
                            reasoning_tokens: None,
                        },
                        provenance: None,
                        child: None,
                    };
                    recorder.call_settled(&entry, true);
                    tokio::task::yield_now().await;
                }
                recorder
                    .finish(false, "s", &crate::adapters::noop::NoOpUsageLedger)
                    .await;
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let mut seen = 0;
        for path in record_paths(&rig.sessions.join("s-conc/work-record")) {
            let bytes = std::fs::read(path).unwrap();
            // The reader verifies every line is a whole frame and the chain is unbroken.
            let record = wr::read(&bytes).expect("no frame is interleaved or torn");
            assert!(matches!(record.status, wr::Status::Ended(_)));
            assert!(record.frames.windows(2).all(|w| w[1].seq == w[0].seq + 1));
            seen += 1;
        }
        assert_eq!(seen, 8);
    }

    #[tokio::test]
    async fn delete_removes_fork_starts_empty_rewind_keeps() {
        let rig = rig("s-life", 4).await;
        let (sink, mut chain) = open(&rig.store, "s-life", 7).await;
        sink.append(&end_line(&mut chain), true).unwrap();
        sink.release();
        let tasks = rig.store.list_work_records("s-life").await.unwrap();
        assert_eq!(tasks, Some(vec![task(7).as_str().to_owned()]));
        // Rewind (truncation) keeps the record.
        let loaded = rig
            .store
            .load_conversation("s-life")
            .await
            .unwrap()
            .unwrap();
        rig.store
            .truncate_conversation_for(&loaded.capture(), 2)
            .await
            .unwrap();
        assert_eq!(
            rig.store
                .list_work_records("s-life")
                .await
                .unwrap()
                .map(|t| t.len()),
            Some(1)
        );
        // A fork has none.
        let loaded = rig
            .store
            .load_conversation("s-life")
            .await
            .unwrap()
            .unwrap();
        let fork = rig
            .store
            .fork_conversation(&loaded.capture(), 1)
            .await
            .unwrap();
        assert_ne!(fork, "s-life");
        assert_eq!(rig.store.list_work_records(&fork).await.unwrap(), None);
        assert!(
            rig.store
                .list_work_records("s-life")
                .await
                .unwrap()
                .is_some()
        );
        // Deleting the session removes its records.
        rig.store.delete_conversation("s-life").await.unwrap();
        assert!(!rig.sessions.join("s-life").exists());
        assert_eq!(rig.store.list_work_records("s-life").await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_flat_layout_session_keeps_its_layout() {
        let rig = rig("s-flat", 2).await;
        assert_eq!(rig.store.detect_layout("s-flat").await, SessionLayout::Flat);
        let (sink, mut chain) = open(&rig.store, "s-flat", 3).await;
        sink.append(&end_line(&mut chain), true).unwrap();
        assert!(rig.sessions.join("s-flat/work-record").is_dir());
        assert_eq!(
            rig.store.detect_layout("s-flat").await,
            SessionLayout::Flat,
            "a work-record directory never turns a flat session into a directory one"
        );
        let loaded = rig
            .store
            .load_conversation("s-flat")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.messages.len(), 2);
        // The next save keeps it flat, too.
        rig.store
            .save_conversation(&loaded.capture())
            .await
            .unwrap();
        assert_eq!(rig.store.detect_layout("s-flat").await, SessionLayout::Flat);
    }

    #[tokio::test]
    async fn a_session_without_a_work_record_reports_none_not_an_empty_history() {
        let rig = rig("s-pre", 2).await;
        assert_eq!(rig.store.list_work_records("s-pre").await.unwrap(), None);
        assert_eq!(
            rig.store
                .read_work_record("s-pre", task(1).as_str())
                .await
                .unwrap(),
            None
        );
    }

    /// The record files of a work-record directory (the quota file is state, not a record).
    fn record_paths(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let Ok(read) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut files: Vec<_> = read
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .collect();
        files.sort();
        files
    }

    fn quota_counters(dir: &std::path::Path) -> (u64, u64) {
        let raw = std::fs::read(dir.join(QUOTA_FILE)).unwrap();
        (
            u64::from_le_bytes(raw[..8].try_into().unwrap()),
            u64::from_le_bytes(raw[8..16].try_into().unwrap()),
        )
    }

    /// 24.4 keystone: a visible `end` keeps its record locked (and its reserve counted) until the
    /// task settles, so an export can never see an `end` that is still retractable; a settled
    /// record is snapshotted, an unsettled one is refused as busy, and the quota stays exact.
    #[tokio::test]
    async fn a_visible_end_is_locked_until_it_settles_and_an_export_snapshot_waits() {
        for retract in [false, true] {
            let session = format!("s-settle-{retract}");
            let rig = rig(&session, 1).await;
            let (sink, mut chain) = open(&rig.store, &session, 1).await;
            sink.append(&model_line(&mut chain, 0), false).unwrap();
            sink.append(&end_line(&mut chain), true).unwrap();
            let name = task(1).as_str().to_owned();
            assert!(matches!(
                rig.store
                    .snapshot_settled_work_record(&session, &name)
                    .await,
                Err(SnapshotError::Busy)
            ));
            if retract {
                assert!(sink.retract_last());
                // The retraction settled the record in one transaction: its lock went with it.
                assert!(
                    rig.store
                        .snapshot_settled_work_record(&session, &name)
                        .await
                        .is_ok()
                );
            } else {
                sink.sync().unwrap();
            }
            sink.release();
            let dir = rig.sessions.join(&session).join("work-record");
            let on_disk = std::fs::read(record_paths(&dir).remove(0)).unwrap();
            let snapshot = rig
                .store
                .snapshot_settled_work_record(&session, &name)
                .await
                .expect("settled");
            assert_eq!(snapshot, on_disk);
            assert_eq!(
                wr::read(&snapshot).unwrap().status,
                if retract {
                    wr::Status::Open
                } else {
                    wr::Status::Ended(wr::EndOutcome::Completed)
                }
            );
            assert_eq!(quota_counters(&dir), (on_disk.len() as u64, 0));
            assert!(matches!(
                rig.store
                    .snapshot_settled_work_record(&session, "ffffffffffffffffffffffffffffffff")
                    .await,
                Err(SnapshotError::Absent)
            ));
        }
    }

    /// P3 (24.4 review): the `end` pays from the reserve in the same step as its bytes are
    /// charged, as before 24.4, while the record stays locked. A second writer at the quota
    /// boundary is admitted exactly as under 24.3, even though the first task has not settled.
    #[tokio::test]
    async fn an_unsettled_end_has_spent_its_reserve_so_the_quota_boundary_is_unchanged() {
        let mut rig = rig("s-p3", 1).await;
        let (a, mut chain_a) = open(&rig.store, "s-p3", 1).await;
        a.append(&end_line(&mut chain_a), true).unwrap();
        let dir = rig.sessions.join("s-p3").join("work-record");
        let (disk, reserves) = quota_counters(&dir);
        assert_eq!(reserves, 0, "the reserve went with the end's bytes");
        // A quota with room for exactly the second task's begin and its reserve.
        let begin_len = begin_line(&mut wr::Chain::new(task(2))).len() as u64;
        rig.store.work_record_quota = disk + begin_len + TERMINAL_RESERVE_BYTES;
        let (b, _) = open(&rig.store, "s-p3", 2).await;
        // `A` is still locked (settling) while `B` began on a recount.
        assert!(matches!(
            rig.store
                .snapshot_settled_work_record("s-p3", task(1).as_str())
                .await,
            Err(SnapshotError::Busy)
        ));
        a.sync().unwrap();
        a.release();
        b.release();
        let (_, after) = quota_counters(&dir);
        assert_eq!(after, 0, "nothing is held once both settled");
    }

    /// R1 (24.4 review round 2): a retraction settles in one quota transaction. A `begin` queued
    /// right after `retract_last()` returns, before `release()`, is admitted at the exact quota
    /// boundary: the retracted task holds neither a reserve nor the record lock.
    #[tokio::test]
    async fn a_retraction_settles_reserve_and_lock_before_any_queued_begin() {
        let mut rig = rig("s-r1", 1).await;
        let (a, mut chain_a) = open(&rig.store, "s-r1", 1).await;
        a.append(&end_line(&mut chain_a), true).unwrap();
        assert!(a.retract_last());
        let dir = rig.sessions.join("s-r1").join("work-record");
        let file_len = std::fs::metadata(record_paths(&dir).remove(0))
            .unwrap()
            .len();
        assert_eq!(
            quota_counters(&dir),
            (file_len, 0),
            "no reserve for a writer that is done"
        );
        let begin_len = begin_line(&mut wr::Chain::new(task(2))).len() as u64;
        rig.store.work_record_quota = file_len + begin_len + TERMINAL_RESERVE_BYTES;
        let (b, _) = open(&rig.store, "s-r1", 2).await;
        assert!(
            rig.store
                .snapshot_settled_work_record("s-r1", task(1).as_str())
                .await
                .is_ok(),
            "the record lock went with the retraction"
        );
        a.release();
        b.release();
        assert_eq!(quota_counters(&dir).1, 0);
    }

    /// R1(b): the counters are exact when they cannot be read after the truncation.
    #[tokio::test]
    async fn a_retraction_with_unreadable_counters_leaves_them_exact() {
        let rig = rig("s-r1b", 1).await;
        let (a, mut chain_a) = open(&rig.store, "s-r1b", 1).await;
        a.append(&end_line(&mut chain_a), true).unwrap();
        FAIL_QUOTA_READ.lock().insert("s-r1b".into());
        let cut = a.retract_last();
        FAIL_QUOTA_READ.lock().remove("s-r1b");
        assert!(cut);
        let dir = rig.sessions.join("s-r1b").join("work-record");
        let file_len = std::fs::metadata(record_paths(&dir).remove(0))
            .unwrap()
            .len();
        assert_eq!(quota_counters(&dir), (file_len, 0));
        a.release();
        assert_eq!(quota_counters(&dir), (file_len, 0));
    }

    /// F1 (24.4 review round 3): without the `.quota` lock a retraction truncates nothing, so no
    /// queued `begin` can recount a shortened record that is still locked by its writer.
    #[tokio::test]
    async fn a_retraction_without_the_quota_lock_leaves_the_record_as_it_is() {
        let mut rig = rig("s-f1", 1).await;
        let (a, mut chain_a) = open(&rig.store, "s-f1", 1).await;
        a.append(&end_line(&mut chain_a), true).unwrap();
        let dir = rig.sessions.join("s-f1").join("work-record");
        let file = record_paths(&dir).remove(0);
        let before = std::fs::read(&file).unwrap();
        let counters = quota_counters(&dir);
        FAIL_QUOTA_LOCK.lock().insert("s-f1".into());
        let cut = a.retract_last();
        FAIL_QUOTA_LOCK.lock().remove("s-f1");
        assert!(
            !cut,
            "a retraction that could not be settled is a failed one"
        );
        assert_eq!(
            std::fs::read(&file).unwrap(),
            before,
            "nothing was truncated"
        );
        assert_eq!(quota_counters(&dir), counters);
        // A begin at the exact boundary is admitted exactly as with any unsettled `end`.
        let begin_len = begin_line(&mut wr::Chain::new(task(2))).len() as u64;
        rig.store.work_record_quota = counters.0 + begin_len + TERMINAL_RESERVE_BYTES;
        let (b, _) = open(&rig.store, "s-f1", 2).await;
        a.release();
        b.release();
        assert_eq!(quota_counters(&dir).1, 0);
    }

    fn syncs(session: &str) -> u64 {
        RECORD_SYNCS.lock().get(session).copied().unwrap_or(0)
    }

    /// AC13: every fsync of a task is counted, per session. Durable `begin` before the first
    /// provider request needs the file and its directory entry (two); `end` needs the file (one):
    /// three per task, and one more for the first task of a session, which creates the directory.
    #[tokio::test]
    async fn a_task_makes_three_syncs_and_each_created_directory_adds_one() {
        let rig = rig("s-sync", 1).await;
        let port: Arc<dyn WorkRecordPort> = Arc::new(rig.store.clone());
        // A flat session creates `<id>/` and `work-record/` (five); then the directory exists (three).
        for (n, expected) in [(0u64, 5u64), (1, 3), (2, 3)] {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let recorder = TaskRecorder::new(
                scope(std::path::Path::new("/w")),
                port.clone(),
                "s-sync".into(),
                tx,
            );
            let before = syncs("s-sync");
            recorder.begin(info()).await;
            recorder.call_admitted(crate::domain::models::PermissionMode::Normal);
            recorder
                .finish(false, "s-sync", &crate::adapters::noop::NoOpUsageLedger)
                .await;
            assert_eq!(syncs("s-sync") - before, expected, "task {n}");
        }
    }

    #[tokio::test]
    async fn a_failed_write_gives_its_charge_back() {
        let rig = rig("s-rollback", 1).await;
        let (sink, mut chain) = open(&rig.store, "s-rollback", 1).await;
        let dir = rig.sessions.join("s-rollback/work-record");
        let size = |dir: &std::path::Path| {
            record_paths(dir)
                .iter()
                .map(|p| std::fs::metadata(p).unwrap().len())
                .sum::<u64>()
        };
        let line = model_line(&mut chain.clone(), 0);
        FAIL_WRITE.lock().insert("s-rollback".into());
        assert!(sink.append(&line, false).is_err());
        FAIL_WRITE.lock().remove("s-rollback");
        let (disk, reserves) = quota_counters(&dir);
        assert_eq!(disk, size(&dir), "a failed write is not charged");
        assert_eq!(reserves, TERMINAL_RESERVE_BYTES);
        let line = model_line(&mut chain, 0);
        sink.append(&line, false).unwrap();
        assert_eq!(quota_counters(&dir).0, size(&dir));
    }

    /// Two store instances (as two processes would be) and several threads each: the bytes on
    /// disk never exceed the session bound, and every task still gets its `end`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn simultaneous_writers_never_exceed_the_session_bound() {
        let quota = 2 * 4 * TERMINAL_RESERVE_BYTES + 24 * 1024;
        let rig = rig("s-race", 1).await;
        let mut stores = vec![rig.store.clone()];
        stores.push(FileSystemStorage::new(rig.sessions.clone()));
        for store in &mut stores {
            store.work_record_quota = quota;
        }
        let mut sinks = Vec::new();
        for n in 0..8u8 {
            let (sink, chain) = open(&stores[(n % 2) as usize], "s-race", n + 1).await;
            sinks.push((sink, chain));
        }
        let barrier = Arc::new(std::sync::Barrier::new(sinks.len()));
        let threads: Vec<_> = sinks
            .into_iter()
            .map(|(sink, mut chain)| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..400 {
                        let mut trial = chain.clone();
                        let line = model_line(&mut trial, 0);
                        match sink.append(&line, false) {
                            Ok(()) => chain = trial,
                            Err(WorkRecordError::Capped) => break,
                            Err(e) => panic!("{e}"),
                        }
                    }
                    (sink, chain)
                })
            })
            .collect();
        let mut full = Vec::new();
        for thread in threads {
            full.push(thread.join().unwrap());
        }
        let dir = rig.sessions.join("s-race/work-record");
        // Before any `end`: the frames already written never ate into the eight reserves.
        let frames: u64 = record_paths(&dir)
            .iter()
            .map(|p| std::fs::metadata(p).unwrap().len())
            .sum();
        assert!(
            frames + 8 * TERMINAL_RESERVE_BYTES <= quota,
            "{frames} frame bytes on disk ate into the reserves (bound {quota})"
        );
        for (sink, mut chain) in full {
            sink.append(&end_line(&mut chain), true)
                .expect("the end is never refused for a bound");
        }
        let files = record_paths(&dir);
        assert_eq!(files.len(), 8);
        let total: u64 = files
            .iter()
            .map(|p| std::fs::metadata(p).unwrap().len())
            .sum();
        assert!(
            total <= quota,
            "{total} bytes on disk exceed the bound {quota}"
        );
        for file in files {
            let record = wr::read(&std::fs::read(file).unwrap()).unwrap();
            assert!(matches!(record.status, wr::Status::Ended(_)));
        }
        let (disk, reserves) = quota_counters(&dir);
        assert_eq!(disk, total, "the shared counter matches the disk");
        assert_eq!(reserves, 0, "every reserve was spent or given back");
    }

    /// A writer that crashed holds no lock: the next `begin` repairs the counters from disk,
    /// and a live writer of another store instance keeps its reserve.
    #[tokio::test]
    async fn a_later_begin_repairs_a_crashed_writers_reserve_and_keeps_a_live_ones() {
        let mut rig = rig("s-repair", 1).await;
        rig.store.work_record_quota = 4 * TERMINAL_RESERVE_BYTES + 8 * 1024;
        let other = FileSystemStorage::new(rig.sessions.clone());
        let (live, _live_chain) = open(&other, "s-repair", 1).await;
        let (crashed, _) = open(&rig.store, "s-repair", 2).await;
        drop(crashed); // its reserve is given back on drop; simulate a crash by corrupting below
        let dir = rig.sessions.join("s-repair/work-record");
        // A crash leaves the reserve charged: put it back as a crashed process would have.
        let raw = std::fs::read(dir.join(QUOTA_FILE)).unwrap();
        let mut forged = raw.clone();
        let leaked = u64::from_le_bytes(raw[8..16].try_into().unwrap()) + TERMINAL_RESERVE_BYTES;
        forged[8..16].copy_from_slice(&leaked.to_le_bytes());
        std::fs::write(dir.join(QUOTA_FILE), forged).unwrap();
        let (third, _) = open(&rig.store, "s-repair", 3).await;
        let (_, reserves) = quota_counters(&dir);
        assert_eq!(
            reserves,
            2 * TERMINAL_RESERVE_BYTES,
            "the live tasks' reserves, no more and no less"
        );
        drop((live, third));
    }

    /// The ratchet: a record file is opened for write only with `O_APPEND`, and nothing in the
    /// store renames, truncates or rewrites one. A planted rewrite fails the check.
    fn violations_of_append_only(source: &str) -> Vec<String> {
        let production = source.split("#[cfg(test)]\nmod tests").next().unwrap();
        let mut found = Vec::new();
        for needle in [
            "File::create",
            "OpenOptions",
            "fs::write(",
            "fs::rename(",
            "renameat",
            "O_TRUNC",
            ".truncate(",
        ] {
            if production.contains(needle) {
                found.push(format!("uses `{needle}`"));
            }
        }
        let mut rest = production;
        while let Some(at) = rest.find("open_at(") {
            let call = &rest[at..];
            let end = call.find(");").unwrap_or(call.len());
            let call = &call[..end];
            // The quota file is state, not a record: it is the one object opened read-write.
            if (call.contains("O_WRONLY") || call.contains("O_RDWR"))
                && !call.contains("O_APPEND")
                && !call.contains("QUOTA_FILE")
            {
                found.push(format!("opens for write without O_APPEND: {call}"));
            }
            rest = &rest[at + "open_at(".len()..];
        }
        found
    }

    #[test]
    fn work_record_files_are_opened_only_for_append() {
        let source = include_str!("work_record.rs");
        assert_eq!(violations_of_append_only(source), Vec::<String>::new());
        // A planted whole-file rewrite is caught.
        let planted = format!(
            "{source}\nfn rewrite(dir: &File) {{ let _ = session_authority::open_at(dir, \"x\", libc::O_WRONLY | libc::O_TRUNC, 0o600); }}"
        );
        // The planted function sits after the test module, so move it into the production part.
        let planted = planted.replacen("#[cfg(test)]\nmod tests", "fn rewrite(dir: &File) { let _ = session_authority::open_at(dir, \"x\", libc::O_WRONLY | libc::O_TRUNC, 0o600); }\n#[cfg(test)]\nmod tests", 1);
        assert!(!violations_of_append_only(&planted).is_empty());
        // The quota file is the one exception, and only by name.
        let quota_only = "fn f() { open_at(&d, QUOTA_FILE, libc::O_RDWR | libc::O_CREAT, 0o600); }";
        assert!(
            violations_of_append_only(&format!("{quota_only}#[cfg(test)]\nmod tests")).is_empty()
        );
    }
}
