//! Tool-output offload store (Epic 23 R5, ADR-23-3-01).
//!
//! An oversized text result lives in `<sessions>/<id>/tool-output/`, inside the protected
//! external session bucket (D-44), under the session's own directory so that deleting the
//! session removes it and a fork (a different id) never sees it. Per reference:
//!
//! * `<handle>.body`: the original bytes, committed first;
//! * `<handle>.receipt`: the private receipt binding handle, session incarnation, producing
//!   call, status, trust, length and per-chunk digests. **It is the commit point**: a body
//!   without a receipt is unreachable and swept by the next write under the session authority.
//!
//! # Containment
//!
//! Every object operation runs against verified directory descriptors opened from the trusted
//! sessions root with `O_NOFOLLOW` (so a link in place of any component is refused, never
//! followed), and every opened object is checked for type, owner, mode and link count on the
//! descriptor itself. Files are created `0600` from the first open, directories `0700`; the
//! body is synced before the receipt, and the directory after each rename. A sweep removes only
//! names this store would have written.
//!
//! # Authority
//!
//! A read is authorized on every page, under the session authority: the session must have a
//! live (not deleted, not mid-recovery) record whose epoch is the one that issued the receipt,
//! the receipt must name this session, and the producing call, by id and reference, must be in
//! the accepted history (or be issued by this process and not yet adopted into it).
//! Cutting the history therefore revokes a discarded call atomically with the cut.
//!
//! The producing occurrence is the history row of the receipt's call id (compared by digest)
//! that carries exactly the excerpt published for the reference, never a handle merely
//! mentioned in result text. A provisional grant (this process, live turn) also needs the
//! session's cut generation to be unchanged since issuance, so a cut by any process ends it.
//! Objects that never entered accepted history are reclaimed by the next issuance's sweep.
//!
//! Accepted limitations: directory names under `session-stores` stay enumerable (Landlock
//! grants `ReadDir` from `/`; file reads are denied); a same-UID `chmod` can make reads fail
//! (availability only); one body is at most 64 MiB and one session at most 1 GiB of bodies.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};

use super::FileSystemStorage;
use super::session_authority::{self, Held, open_at, validate_object};

#[cfg(any(target_os = "linux", target_os = "android"))]
fn errno_slot() -> *mut libc::c_int {
    // SAFETY: returns the calling thread's errno location.
    unsafe { libc::__errno_location() }
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn errno_slot() -> *mut libc::c_int {
    // SAFETY: returns the calling thread's errno location.
    unsafe { libc::__error() }
}
use crate::domain::errors::StorageError;
use crate::domain::models::tool_output::{
    EXCERPT_MARK, OFFLOAD_BODY_MAX_BYTES, OFFLOAD_CHUNK_BYTES, OffloadHandle, OffloadPage,
    OffloadReadError, OffloadReceipt, OffloadRequest, READ_PAGE_MAX_BYTES, excerpt, page_len,
    text_digest,
};

const OBJECT_DIR: &str = "tool-output";
const MAX_RECEIPT_BYTES: u64 = 16 * 1024;

#[cfg(test)]
thread_local! {
    static LAST_DENIAL: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
}

/// The uniform, body-free denial; under test the branch that fired is recorded.
/// Give back a registered debt that never wrote anything; the retired mark goes with the last
/// debt of its session. Lock order: issued, then retired (retirement takes pending first).
fn release_issuance(
    issued: &parking_lot::Mutex<HashSet<(String, String)>>,
    retired: &parking_lot::Mutex<HashSet<String>>,
    session: &str,
    handle: &str,
) {
    let mut issued = issued.lock();
    issued.remove(&(session.to_owned(), handle.to_owned()));
    if !issued.iter().any(|(s, _)| s == session) {
        retired.lock().remove(session);
    }
}

fn deny(_reason: &'static str) -> OffloadReadError {
    #[cfg(test)]
    LAST_DENIAL.with(|c| c.set(_reason));
    OffloadReadError::Denied
}

pub(super) fn io_error(context: &str, error: std::io::Error) -> StorageError {
    StorageError::IoError(format!("{context}: {error}"))
}

pub(super) fn invalid(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

/// Run blocking descriptor work off the async executor.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
}

fn mkdir_at(parent: &File, name: &str) -> std::io::Result<()> {
    let name = std::ffi::CString::new(name).map_err(|_| invalid("invalid name"))?;
    // SAFETY: the descriptor and NUL-terminated name are valid.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    Ok(())
}

/// The child directory and whether this call created it (and so synced `parent`).
fn open_child_dir(
    parent: &File,
    name: &str,
    create: bool,
) -> std::io::Result<Option<(File, bool)>> {
    match open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
        Ok(dir) => Ok(Some((dir, false))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            mkdir_at(parent, name)?;
            // The new entry is durable only once its parent is.
            parent.sync_all()?;
            open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY, 0).map(|d| Some((d, true)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// No access for group or others.
fn require_private(file: &File) -> std::io::Result<()> {
    if file.metadata()?.mode() & 0o077 != 0 {
        return Err(invalid("a stored tool output is accessible to others"));
    }
    Ok(())
}

/// What a bounded read of one object found.
pub(super) enum Capped {
    Missing,
    TooLarge,
    Bytes(Vec<u8>),
}

/// The verified object directory of one session.
pub(super) struct ObjectDir {
    pub(super) root: File,
    pub(super) dir: File,
    /// Directories this open created, each of which synced its parent.
    pub(super) created: u32,
}

impl ObjectDir {
    /// Open (or, with `create`, make) `<root>/<id>/tool-output` without following a link at
    /// any component, verifying type, owner, mode and mount of what was actually opened.
    /// `None` when it does not exist and `create` is not set.
    fn open(sessions_dir: &Path, id: &str, create: bool) -> std::io::Result<Option<Self>> {
        Self::open_in(sessions_dir, id, OBJECT_DIR, create)
    }

    /// [`Self::open`] for the session's object directory `name`.
    pub(super) fn open_in(
        sessions_dir: &Path,
        id: &str,
        name: &str,
        create: bool,
    ) -> std::io::Result<Option<Self>> {
        let root = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(sessions_dir)
        {
            Ok(root) => root,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some((session, made_session)) = open_child_dir(&root, id, create)? else {
            return Ok(None);
        };
        validate_object(&session, &root, true)?;
        let Some((dir, made_dir)) = open_child_dir(&session, name, create)? else {
            return Ok(None);
        };
        validate_object(&dir, &root, true)?;
        require_private(&dir)?;
        Ok(Some(Self {
            root,
            dir,
            created: u32::from(made_session) + u32::from(made_dir),
        }))
    }

    /// The directory's state file `name` (created `0600` if absent), checked on the descriptor
    /// like a record: a regular file of this user, private, on this mount, with one link.
    pub(super) fn open_state(&self, name: &str, flags: libc::c_int) -> std::io::Result<File> {
        let file = open_at(&self.dir, name, flags | libc::O_CREAT, 0o600)?;
        validate_object(&file, &self.root, false)?;
        require_private(&file)?;
        if file.metadata()?.nlink() != 1 {
            return Err(invalid("a state file has more than one link"));
        }
        Ok(file)
    }

    /// An existing regular object, checked on the descriptor.
    pub(super) fn open_file(&self, name: &str) -> std::io::Result<Option<File>> {
        match open_at(&self.dir, name, libc::O_RDONLY, 0) {
            Ok(file) => {
                validate_object(&file, &self.root, false)?;
                require_private(&file)?;
                Ok(Some(file))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(super) fn read_capped(&self, name: &str, cap: u64) -> std::io::Result<Capped> {
        let Some(file) = self.open_file(name)? else {
            return Ok(Capped::Missing);
        };
        if file.metadata()?.len() > cap {
            return Ok(Capped::TooLarge);
        }
        let mut bytes = Vec::new();
        (&file).take(cap + 1).read_to_end(&mut bytes)?;
        Ok(if bytes.len() as u64 > cap {
            Capped::TooLarge
        } else {
            Capped::Bytes(bytes)
        })
    }

    /// Create `name` exclusively as `0600`, sync it, rename it into place and sync the
    /// directory, so that a name that exists is complete and durable.
    fn write_new(&self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        let mut random = [0u8; 8];
        OsRng.fill_bytes(&mut random);
        let tmp = format!(".tmp-{}", hex::encode(random));
        let mut file = open_at(
            &self.dir,
            &tmp,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )?;
        let written = file
            .write_all(bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                let (from, to) = (cstring(&tmp)?, cstring(name)?);
                let fd = self.dir.as_raw_fd();
                // SAFETY: both descriptors and names are valid.
                if unsafe { libc::renameat(fd, from.as_ptr(), fd, to.as_ptr()) } != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        if let Err(error) = written {
            let _ = self.remove(&tmp);
            return Err(error);
        }
        self.dir.sync_all()
    }

    fn remove(&self, name: &str) -> std::io::Result<()> {
        let name = cstring(name)?;
        // SAFETY: the descriptor and NUL-terminated name are valid.
        if unsafe { libc::unlinkat(self.dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error);
            }
        }
        Ok(())
    }

    pub(super) fn names(&self) -> std::io::Result<Vec<String>> {
        // SAFETY: dup of a valid descriptor; fdopendir takes ownership of the duplicate.
        let fd = unsafe { libc::dup(self.dir.as_raw_fd()) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` is a valid directory descriptor owned here.
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            let error = std::io::Error::last_os_error();
            // SAFETY: fdopendir failed, so the descriptor is still ours to close.
            unsafe { libc::close(fd) };
            return Err(error);
        }
        let mut names = Vec::new();
        let mut failure = None;
        // SAFETY: `stream` is a valid open directory stream until `closedir`.
        unsafe {
            libc::rewinddir(stream);
            loop {
                // A null return is end of directory only if errno stayed clear.
                *errno_slot() = 0;
                let entry = libc::readdir(stream);
                if entry.is_null() {
                    let errno = *errno_slot();
                    if errno != 0 {
                        failure = Some(std::io::Error::from_raw_os_error(errno));
                    }
                    break;
                }
                let name = std::ffi::CStr::from_ptr((*entry).d_name.as_ptr())
                    .to_string_lossy()
                    .into_owned();
                #[cfg(test)]
                if name == ".inject-readdir-failure" {
                    failure = Some(std::io::Error::other("injected enumeration failure"));
                    break;
                }
                if name != "." && name != ".." {
                    names.push(name);
                }
            }
            libc::closedir(stream);
        }
        match failure {
            // An incomplete listing is never returned as a complete one.
            Some(error) => Err(error),
            None => Ok(names),
        }
    }

    /// The session's cut generation (0 before any cut); anything unreadable never matches.
    fn read_generation(&self) -> std::io::Result<u64> {
        Ok(match self.read_capped(".generation", 32)? {
            Capped::Bytes(bytes) => std::str::from_utf8(&bytes)
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(u64::MAX),
            Capped::Missing => 0,
            Capped::TooLarge => u64::MAX,
        })
    }

    fn bump_generation(&self) -> std::io::Result<()> {
        let next = self.read_generation()?.saturating_add(1);
        self.write_new(".generation", next.to_string().as_bytes())
    }

    /// Delete the named references (this turn's own issuances) whose receipt is not adopted and
    /// that are not still provisional; nothing else in the directory is touched.
    fn remove_own_unadopted(
        &self,
        own: &HashSet<String>,
        adopted: &HashSet<String>,
        live: &HashSet<String>,
    ) -> std::io::Result<()> {
        for stem in own {
            if live.contains(stem) || OffloadHandle::parse(stem).is_none() {
                continue;
            }
            let receipt = format!("{stem}.receipt");
            let drop_it = match self.read_capped(&receipt, MAX_RECEIPT_BYTES)? {
                Capped::Bytes(bytes) => match serde_json::from_slice::<OffloadReceipt>(&bytes) {
                    Ok(r) => !adopted.contains(&r.published_sha256),
                    // Unreadable: not ours to judge.
                    Err(_) => false,
                },
                Capped::Missing => true,
                Capped::TooLarge => false,
            };
            if drop_it {
                self.remove(&receipt)?;
                self.remove(&format!("{stem}.body"))?;
            }
        }
        // Under the session authority no commit is in flight: a body with no receipt and a
        // temporary file are leftovers of a commit that failed, never another writer's.
        let names = self.names()?;
        let receipt_stems: HashSet<&str> = names
            .iter()
            .filter_map(|n| n.strip_suffix(".receipt"))
            .collect();
        for name in &names {
            if name.starts_with(".tmp-") {
                self.remove(name)?;
            } else if let Some(stem) = name.strip_suffix(".body")
                && OffloadHandle::parse(stem).is_some()
                && !receipt_stems.contains(stem)
            {
                self.remove(name)?;
            }
        }
        Ok(())
    }

    /// Remove what a writer that stopped mid-commit left and, when `reclaim_unadopted`, every
    /// complete object that never entered accepted history and is not provisional in this
    /// process. Only names this
    /// store writes are touched; called while the session authority is held. Returns the bytes
    /// of the objects kept.
    fn sweep(
        &self,
        adopted: &HashSet<String>,
        pending: &HashSet<String>,
        reclaim_unadopted: bool,
    ) -> std::io::Result<u64> {
        let names = self.names()?;
        let receipts: HashSet<&str> = names
            .iter()
            .filter_map(|n| n.strip_suffix(".receipt"))
            .collect();
        let generation = self.read_generation()?;
        let mut kept = 0u64;
        for name in &names {
            if name.starts_with(".tmp-") {
                self.remove(name)?;
            } else if let Some(stem) = name.strip_suffix(".body") {
                if OffloadHandle::parse(stem).is_some() && !receipts.contains(stem) {
                    self.remove(name)?;
                }
            } else if let Some(stem) = name.strip_suffix(".receipt")
                && OffloadHandle::parse(stem).is_some()
            {
                let keep = match self.read_capped(name, MAX_RECEIPT_BYTES)? {
                    Capped::Bytes(bytes) => {
                        match serde_json::from_slice::<OffloadReceipt>(&bytes) {
                            Ok(r)
                                if adopted.contains(&r.published_sha256)
                                    || (pending.contains(stem)
                                        && r.cut_generation == generation) =>
                            {
                                kept = kept.saturating_add(r.byte_len);
                                true
                            }
                            // An issuance-time sweep never judges another turn's or process's
                            // receipt of the current cut generation: only recovery reclaims
                            // what history does not carry; a cut generation's dead pairs go.
                            Ok(r) if !reclaim_unadopted && r.cut_generation == generation => {
                                kept = kept.saturating_add(r.byte_len);
                                true
                            }
                            Ok(_) => false,
                            // An unreadable receipt is not ours to judge: keep it.
                            Err(_) => true,
                        }
                    }
                    _ => true,
                };
                if !keep {
                    self.remove(name)?;
                    self.remove(&format!("{stem}.body"))?;
                }
            }
        }
        Ok(kept)
    }
}

pub(super) fn cstring(name: &str) -> std::io::Result<std::ffi::CString> {
    std::ffi::CString::new(name).map_err(|_| invalid("invalid name"))
}

fn chunk_digests(body: &[u8]) -> Vec<String> {
    body.chunks(OFFLOAD_CHUNK_BYTES as usize)
        .map(|chunk| hex::encode(Sha256::digest(chunk)))
        .collect()
}

/// Identity of one stored body for the once-per-process whole-body verification.
type VerifiedKey = (String, String, u64, u64, i64);

/// One verified page of `receipt`'s body. The first read of an object in this process checks
/// every chunk, so a corrupt body discloses no byte; later pages check the chunks they touch.
fn read_page(
    dir: &ObjectDir,
    receipt: &OffloadReceipt,
    handle: &OffloadHandle,
    offset: u64,
    max_bytes: usize,
    verified: &parking_lot::Mutex<HashSet<VerifiedKey>>,
) -> Result<OffloadPage, OffloadReadError> {
    let len = receipt.byte_len;
    if offset >= len {
        return Err(OffloadReadError::Range(format!(
            "offset {offset} is outside the stored output, which holds {len} bytes \
             (use the next_offset of the previous page)"
        )));
    }
    let chunk = receipt.chunk_bytes;
    if len > OFFLOAD_BODY_MAX_BYTES
        || chunk != OFFLOAD_CHUNK_BYTES
        || receipt.chunks.len() as u64 != len.div_ceil(chunk)
    {
        return Err(OffloadReadError::Integrity);
    }
    let file = dir
        .open_file(&format!("{}.body", handle.as_str()))
        .map_err(|_| OffloadReadError::Io)?
        .ok_or(OffloadReadError::Integrity)?;
    let meta = file.metadata().map_err(|_| OffloadReadError::Io)?;
    if meta.len() != len {
        return Err(OffloadReadError::Integrity);
    }
    let read_chunk = |index: u64| -> Result<Vec<u8>, OffloadReadError> {
        let start = index * chunk;
        let mut piece = vec![0u8; chunk.min(len - start) as usize];
        file.read_exact_at(&mut piece, start)
            .map_err(|_| OffloadReadError::Integrity)?;
        if hex::encode(Sha256::digest(&piece)) != receipt.chunks[index as usize] {
            return Err(OffloadReadError::Integrity);
        }
        Ok(piece)
    };
    let key = (
        receipt.session_id.clone(),
        handle.as_str().to_owned(),
        meta.ino(),
        len,
        meta.mtime_nsec() + meta.mtime() * 1_000_000_000,
    );
    if !verified.lock().contains(&key) {
        for index in 0..receipt.chunks.len() as u64 {
            read_chunk(index)?;
        }
        verified.lock().insert(key);
    }
    let end = (offset + max_bytes.min(READ_PAGE_MAX_BYTES) as u64 + 1).min(len);
    let (first, last) = (offset / chunk, (end - 1) / chunk);
    let base = first * chunk;
    let mut buffer = Vec::new();
    for index in first..=last {
        buffer.extend_from_slice(&read_chunk(index)?);
    }
    let window = &buffer[(offset - base) as usize..(end - base) as usize];
    let page = page_len(window, max_bytes)?;
    let text = std::str::from_utf8(&window[..page]).map_err(|_| OffloadReadError::Integrity)?;
    Ok(OffloadPage {
        range: offset..offset + page as u64,
        total_len: len,
        text: text.to_owned(),
        is_error: receipt.is_error,
        tainted: receipt.tainted,
        sha256: receipt.sha256.clone(),
    })
}

impl FileSystemStorage {
    fn offload_dir_valid(&self, id: &str) -> bool {
        self.tool_output_threshold.is_some()
            && crate::infrastructure::utils::sanitize_id(id).is_ok()
    }

    /// Whether any physical trace of the session exists. Only a definite "absent" answers
    /// `false`; an inspection failure is an error, never "nonpersisting".
    pub(super) async fn has_session_footprint(&self, id: &str) -> Result<bool, StorageError> {
        for name in [
            id.to_owned(),
            format!("{id}.meta.json"),
            format!("{id}.session.json"),
        ] {
            match tokio::fs::symlink_metadata(self.sessions_dir.join(&name)).await {
                Ok(_) => return Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_error("could not inspect the session", e)),
            }
        }
        Ok(false)
    }

    /// Commit `request.body` and its receipt, in that order, and issue the reference.
    ///
    /// `Ok(None)`: this store does not offload, or the invocation is nonpersisting (the
    /// session has no trace on disk and no authority record), so the caller keeps the result
    /// inline. A persisted session that is deleted, unreadable, replaced since the turn began,
    /// refused its initial save or over the per-session quota is an error with no body in it.
    pub(super) async fn offload_body(
        &self,
        id: &str,
        request: OffloadRequest<'_>,
    ) -> Result<Option<OffloadHandle>, StorageError> {
        let Some(threshold) = self.tool_output_threshold else {
            return Ok(None);
        };
        if crate::infrastructure::utils::sanitize_id(id).is_err() {
            return Ok(None);
        }
        if request.body.len() as u64 > OFFLOAD_BODY_MAX_BYTES {
            return Err(StorageError::IoError(format!(
                "the output is {} bytes, more than the {OFFLOAD_BODY_MAX_BYTES} byte offload limit",
                request.body.len()
            )));
        }
        // A session whose initial save was refused never issues: its view was not accepted.
        if self.persist_refused.lock().contains(id) {
            return Err(StorageError::Indeterminate(
                "the session could not be persisted, so its output is withheld".into(),
            ));
        }
        let existing = if tokio::fs::try_exists(&self.sessions_dir)
            .await
            .map_err(|e| io_error("could not inspect the session store", e))?
        {
            session_authority::acquire_existing(&self.sessions_dir, id).await?
        } else {
            None
        };
        let mut held = match existing {
            Some(held) => held,
            None => {
                if !self.has_session_footprint(id).await? {
                    return Ok(None);
                }
                session_authority::acquire(&self.sessions_dir, id).await?
            }
        };
        self.recover(&mut held).await?;
        if held.record().is_some_and(|r| r.tombstone) {
            return Err(StorageError::Stale("the session was deleted".into()));
        }
        let incarnation = held.live().map(|r| r.epoch.clone()).ok_or_else(|| {
            StorageError::Indeterminate("the session has no accepted view".into())
        })?;
        // The epoch the turn was authorized against must still be the session's.
        if self
            .tool_output_base
            .lock()
            .get(id)
            .is_some_and(|base| *base != incarnation)
        {
            return Err(StorageError::Stale(
                "the session was replaced since this turn began".into(),
            ));
        }
        let adopted: HashSet<String> = self
            .accepted_issuances(id)
            .await
            .map_err(|()| StorageError::Indeterminate("the accepted history is unreadable".into()))?
            .into_iter()
            .map(|(_, published)| published)
            .collect();
        let pending: HashSet<String> = self
            .tool_output_pending
            .lock()
            .iter()
            .filter(|(session, _)| session == id)
            .map(|(_, handle)| handle.clone())
            .collect();

        let mut random = [0u8; 16];
        OsRng.fill_bytes(&mut random);
        let handle = OffloadHandle::from_random(random);
        let bytes = request.body.as_bytes();
        let receipt = OffloadReceipt::new(
            &handle,
            id,
            &incarnation,
            &request,
            hex::encode(Sha256::digest(bytes)),
            chunk_digests(bytes),
            text_digest(&excerpt(request.body, &handle, threshold)),
            u64::MAX,
        );
        if serde_json::to_vec(&receipt)
            .map_err(|e| StorageError::SerializationError(e.to_string()))?
            .len() as u64
            > MAX_RECEIPT_BYTES
        {
            return Err(StorageError::IoError(
                "the receipt for this call would exceed the receipt size limit".into(),
            ));
        }
        let (sessions, owned_id) = (self.sessions_dir.clone(), id.to_owned());
        let (body_name, receipt_name) = (
            format!("{}.body", handle.as_str()),
            format!("{}.receipt", handle.as_str()),
        );
        let body = bytes.to_vec();
        let issued = handle.clone();
        let quota = self.tool_output_quota;
        let pending_set = self.tool_output_pending.clone();
        let issued_set = self.tool_output_issued.clone();
        let retired_set = self.tool_output_retired.clone();
        let (pending_id, pending_handle) = (id.to_owned(), issued.as_str().to_owned());
        // Owed from before the writer is detached (so a caller dropped between the spawn and
        // the task's first poll still leaves the debt visible), through any cleanup. Only a
        // refusal that wrote nothing gives it back.
        issued_set
            .lock()
            .insert((pending_id.clone(), pending_handle.clone()));
        let attempted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let write_attempted = attempted.clone();
        // The finishing task owns the authority: a dropped turn cannot release the lock under
        // a running worker.
        session_authority::owned(held, move |guard| async move {
            let mut receipt = receipt;
            #[cfg(test)]
            if session_authority::fault::hit(guard.root(), "tool_output_before_body").await {
                return Err(StorageError::Indeterminate(
                    "injected stop before the body".into(),
                ));
            }
            let new_len = body.len() as u64;
            let (write_sessions, write_id, write_name) =
                (sessions.clone(), owned_id.clone(), body_name.clone());
            let written = blocking(move || {
                let dir = ObjectDir::open(&write_sessions, &write_id, true)?
                    .ok_or_else(|| invalid("the object directory could not be created"))?;
                let kept = dir.sweep(&adopted, &pending, false)?;
                if kept.saturating_add(new_len) > quota {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::QuotaExceeded,
                        "the session's stored tool output is at its limit",
                    ));
                }
                let generation = dir.read_generation()?;
                write_attempted.store(true, std::sync::atomic::Ordering::SeqCst);
                dir.write_new(&write_name, &body)?;
                Ok(generation)
            })
            .await;
            let generation = match written {
                Ok(generation) => generation,
                Err(e) => {
                    // A refusal before any byte was written (quota, listing, directory) is not
                    // an issuance: nothing is owed. A failed or partial write stays owed.
                    if !attempted.load(std::sync::atomic::Ordering::SeqCst) {
                        release_issuance(&issued_set, &retired_set, &pending_id, &pending_handle);
                    }
                    return Err(io_error("failed to write the tool output", e));
                }
            };
            // Test-instrumentation builds only: the receipt commit is refused while the named
            // file exists (the body is already on disk, so nothing may refer to it).
            #[cfg(feature = "test-instrumentation")]
            if std::env::var_os("RUSTAIN_TEST_OFFLOAD_RECEIPT_FAULT")
                .is_some_and(|path| std::path::Path::new(&path).exists())
            {
                return Err(StorageError::Indeterminate(
                    "injected refusal of the receipt commit".into(),
                ));
            }
            #[cfg(test)]
            if session_authority::fault::hit(guard.root(), "tool_output_before_receipt").await {
                return Err(StorageError::Indeterminate(
                    "injected stop before the receipt".into(),
                ));
            }
            receipt.cut_generation = generation;
            let receipt_json = serde_json::to_vec(&receipt)
                .map_err(|e| StorageError::SerializationError(e.to_string()))?;
            blocking(move || {
                let dir = ObjectDir::open(&sessions, &owned_id, false)?
                    .ok_or_else(|| invalid("the object directory vanished"))?;
                if let Err(error) = dir.write_new(&receipt_name, &receipt_json) {
                    // The receipt is the commit point: with it absent nothing refers to the body.
                    let _ = dir.remove(&receipt_name);
                    let _ = dir.remove(&body_name);
                    return Err(error);
                }
                Ok(())
            })
            .await
            .map_err(|e| io_error("failed to commit the tool output receipt", e))?;
            // Provisional before the authority is released: the next writer's sweep keeps
            // only adopted or pending receipts, and must never find this committed one in
            // neither set.
            #[cfg(test)]
            let _ = session_authority::fault::hit(guard.root(), "tool_output_before_pending").await;
            // A turn that already ended (its guard retired the session's grants) rejects a
            // late grant: the finalizer must never mistake a straggling commit for a live turn.
            // One critical section: the pending lock covers the retired check and the grant
            // insertion, and retirement takes the same lock (pending, then retired).
            {
                let mut pending = pending_set.lock();
                if !retired_set.lock().contains(&pending_id) {
                    #[cfg(test)]
                    session_authority::fault::hit_sync(guard.root(), "tool_output_grant_commit");
                    pending.insert((pending_id, pending_handle));
                }
            }
            #[cfg(test)]
            let _ =
                session_authority::fault::hit(guard.root(), "tool_output_receipt_committed").await;
            drop(guard);
            Ok(())
        })
        .await?;
        Ok(Some(issued))
    }

    /// The accepted history's issuances: `(call-id digest, published-row digest)` of every row
    /// that begins with an excerpt this store would publish. `Err` when history is unreadable.
    async fn accepted_issuances(&self, id: &str) -> Result<HashSet<(String, String)>, ()> {
        // Test-instrumentation builds only: the read is refused while the named file exists.
        #[cfg(any(test, feature = "test-instrumentation"))]
        if std::env::var_os("RUSTAIN_TEST_OFFLOAD_ACCEPTED_READ_FAULT")
            .is_some_and(|path| std::path::Path::new(&path).exists())
        {
            return Err(());
        }
        #[cfg(test)]
        {
            let root = std::fs::canonicalize(&self.sessions_dir)
                .unwrap_or_else(|_| self.sessions_dir.clone());
            if session_authority::fault::hit(&root, "tool_output_accepted_read").await {
                return Err(());
            }
        }
        match self.read_inner(id).await {
            Ok(Some(loaded)) => Ok(loaded
                .conv
                .messages
                .iter()
                .flat_map(|m| &m.tool_calls)
                .filter_map(|call| {
                    let result = call.result.as_ref()?;
                    result
                        .content
                        .starts_with(EXCERPT_MARK)
                        .then(|| (text_digest(call.wire_id()), text_digest(&result.content)))
                })
                .collect()),
            _ => Err(()),
        }
    }

    /// Move the session's cut generation: provisional grants issued before a cut die with it,
    /// in this process and any other.
    pub(super) async fn bump_cut_generation(&self, id: &str) {
        if crate::infrastructure::utils::sanitize_id(id).is_err() {
            return;
        }
        let (sessions, owned_id) = (self.sessions_dir.clone(), id.to_owned());
        let bumped = blocking(
            move || match ObjectDir::open(&sessions, &owned_id, false)? {
                Some(dir) => dir.bump_generation(),
                None => Ok(()),
            },
        )
        .await;
        if let Err(e) = bumped {
            tracing::warn!("could not advance the tool-output cut generation: {e}");
        }
    }

    /// Delete this session's stored output that accepted history does not carry (the turn
    /// ended, completed or interrupted, and its save decision is made). Output another live
    /// turn of this process still holds provisionally is kept. When the accepted history's
    /// issuances cannot be read nothing is deleted, this process's provisional grants for the
    /// session are revoked, and the failure is returned: an unreadable history is never taken
    /// for an empty one, and the next settlement recovers.
    pub(super) async fn settle_unadopted(
        &self,
        id: &str,
        own_only: bool,
    ) -> Result<(), StorageError> {
        if self.tool_output_threshold.is_none()
            || crate::infrastructure::utils::sanitize_id(id).is_err()
        {
            return Ok(());
        }
        // A turn that issued nothing has nothing to finalize: no listing, no authority.
        if own_only && !crate::domain::ports::StoragePort::tool_output_owed(self, id) {
            return Ok(());
        }
        // An inspection error is not "no store": nothing is established, so nothing is judged.
        match tokio::fs::try_exists(&self.sessions_dir).await {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(error) => {
                return Err(self.settlement_unknown(
                    id,
                    format!("the session store could not be inspected: {error}"),
                ));
            }
        }
        let held = match session_authority::acquire_existing(&self.sessions_dir, id).await {
            Ok(Some(held)) => held,
            // No live session record: nothing was accepted and nothing is owed a sweep.
            Ok(None) => return Ok(()),
            Err(error) => return Err(self.settlement_unknown(id, error.to_string())),
        };
        let issued = match self.accepted_issuances(id).await {
            Ok(issued) => issued,
            Err(()) => {
                drop(held);
                return Err(self.settlement_unknown(
                    id,
                    "the accepted history's tool-output issuances could not be read".into(),
                ));
            }
        };
        let adopted: HashSet<String> = issued.into_iter().map(|(_, p)| p).collect();
        let live: HashSet<String> = self
            .pending_tool_output_handles(id)
            .into_iter()
            .map(|h| h.as_str().to_owned())
            .collect();
        let own: HashSet<String> = self
            .tool_output_issued
            .lock()
            .iter()
            .filter(|(session, _)| session == id)
            .map(|(_, handle)| handle.clone())
            .collect();
        let (sessions, owned_id) = (self.sessions_dir.clone(), id.to_owned());
        let live_kept = live.clone();
        let swept = blocking({
            let own = own.clone();
            move || match ObjectDir::open(&sessions, &owned_id, false)? {
                Some(dir) if own_only => dir.remove_own_unadopted(&own, &adopted, &live),
                Some(dir) => dir.sweep(&adopted, &live, true).map(|_| ()),
                None => Ok(()),
            }
        })
        .await;
        drop(held);
        if swept.as_ref().is_ok() {
            let mut issued = self.tool_output_issued.lock();
            issued.retain(|(session, handle)| {
                session != id || !own.contains(handle) || live_kept.contains(handle)
            });
            // No commit of this session is outstanding any more: nothing is left to reject.
            if !issued.iter().any(|(session, _)| session == id) {
                self.tool_output_retired.lock().remove(id);
            }
        }
        // A failed deletion is a leftover for recovery, not an unknown accepted set.
        if let Err(e) = swept {
            tracing::warn!("could not settle stored tool output: {e}");
        }
        Ok(())
    }

    /// The accepted set could not be established: retire this process's provisional access to
    /// the session's references (nothing is deleted) and say so.
    fn settlement_unknown(&self, id: &str, why: String) -> StorageError {
        self.forget_pending_tool_outputs(id);
        self.tool_output_base.lock().remove(id);
        tracing::error!("tool-output settlement could not establish accepted history: {why}");
        StorageError::Indeterminate(format!(
            "tool-output settlement could not establish accepted history ({why}); stored \
             output is retained for recovery"
        ))
    }

    /// Record the epoch a turn was authorized against.
    pub(super) async fn capture_turn_base(&self, id: &str) {
        self.tool_output_retired.lock().remove(id);
        if self.tool_output_threshold.is_none() || !self.tool_output_dir_ok(id).await {
            return;
        }
        if let Ok(Some(held)) = session_authority::acquire_existing(&self.sessions_dir, id).await
            && let Some(live) = held.live()
        {
            self.tool_output_base
                .lock()
                .insert(id.to_owned(), live.epoch.clone());
        }
    }

    async fn tool_output_dir_ok(&self, id: &str) -> bool {
        crate::infrastructure::utils::sanitize_id(id).is_ok()
            && tokio::fs::try_exists(&self.sessions_dir)
                .await
                .unwrap_or(false)
    }

    /// The receipt of `handle`, if this session's live record (same incarnation, not deleted,
    /// not mid-recovery) issued it.
    async fn receipt_under(
        &self,
        held: &Held,
        id: &str,
        handle: &OffloadHandle,
    ) -> Result<OffloadReceipt, OffloadReadError> {
        let live = held.live().ok_or_else(|| deny("no-live-record"))?;
        if held
            .record()
            .is_some_and(|r| r.tombstone || r.prepared.is_some() || !r.pending.is_empty())
        {
            return Err(deny("tombstone-prepared-or-pending"));
        }
        let (sessions, owned_id) = (self.sessions_dir.clone(), id.to_owned());
        let name = format!("{}.receipt", handle.as_str());
        let found = blocking(move || {
            Ok(match ObjectDir::open(&sessions, &owned_id, false)? {
                Some(dir) => dir.read_capped(&name, MAX_RECEIPT_BYTES)?,
                None => Capped::Missing,
            })
        })
        .await
        .map_err(|_| OffloadReadError::Io)?;
        let bytes = match found {
            Capped::Missing => return Err(deny("receipt-missing")),
            Capped::TooLarge => return Err(OffloadReadError::Integrity),
            Capped::Bytes(bytes) => bytes,
        };
        let receipt: OffloadReceipt =
            serde_json::from_slice(&bytes).map_err(|_| OffloadReadError::Integrity)?;
        if !receipt.supported()
            || receipt.handle != handle.as_str()
            || receipt.session_id != id
            || receipt.incarnation != live.epoch
        {
            return Err(deny("receipt-binding-or-epoch"));
        }
        Ok(receipt)
    }

    /// Whether the producing occurrence is in the accepted history (a row of the receipt's call
    /// id carrying exactly the published excerpt), or was issued by this process in a live turn
    /// and no cut has happened since. Unreadable history denies.
    async fn in_accepted_view(
        &self,
        id: &str,
        handle: &OffloadHandle,
        receipt: &OffloadReceipt,
    ) -> bool {
        let Ok(issued) = self.accepted_issuances(id).await else {
            return false;
        };
        let key = (id.to_owned(), handle.as_str().to_owned());
        if issued.contains(&(
            receipt.call_sha256.clone(),
            receipt.published_sha256.clone(),
        )) {
            self.tool_output_pending.lock().remove(&key);
            return true;
        }
        if !self.tool_output_pending.lock().contains(&key) {
            return false;
        }
        let (sessions, owned_id) = (self.sessions_dir.clone(), id.to_owned());
        let now = blocking(move || {
            ObjectDir::open(&sessions, &owned_id, false)?
                .map(|dir| dir.read_generation())
                .transpose()
        })
        .await;
        matches!(now, Ok(Some(generation)) if generation == receipt.cut_generation)
    }

    /// Open the session authority for a read; `None` when the session has none.
    async fn reader_authority(&self, id: &str) -> Result<Option<Held>, OffloadReadError> {
        if !self.offload_dir_valid(id)
            || !tokio::fs::try_exists(&self.sessions_dir)
                .await
                .unwrap_or(false)
        {
            return Ok(None);
        }
        session_authority::acquire_existing(&self.sessions_dir, id)
            .await
            .map_err(|_| OffloadReadError::Io)
    }

    /// One bounded page, authorized now against the calling session's live view.
    pub(super) async fn read_offloaded_page(
        &self,
        id: &str,
        reference: &str,
        offset: u64,
        max_bytes: usize,
    ) -> Result<OffloadPage, OffloadReadError> {
        let handle = OffloadHandle::parse(reference).ok_or(OffloadReadError::Denied)?;
        let held = self
            .reader_authority(id)
            .await?
            .ok_or_else(|| deny("no-authority"))?;
        let receipt = self.receipt_under(&held, id, &handle).await?;
        if !self.in_accepted_view(id, &handle, &receipt).await {
            return Err(deny("not-in-accepted-view"));
        }
        let sessions = self.sessions_dir.clone();
        let owned_id = id.to_owned();
        let verified = std::sync::Arc::clone(&self.tool_output_verified);
        // `held` stays alive across the read: no writer or cut interleaves with a page.
        let page = blocking(move || {
            Ok(ObjectDir::open(&sessions, &owned_id, false)?
                .map(|dir| read_page(&dir, &receipt, &handle, offset, max_bytes, &verified)))
        })
        .await
        .map_err(|_| OffloadReadError::Io)?;
        drop(held);
        page.ok_or_else(|| deny("object-dir-missing"))?
    }

    /// The authenticated classification of `reference`'s producer; `None` when unknown.
    pub(super) async fn offloaded_taint(&self, id: &str, reference: &str) -> Option<bool> {
        let handle = OffloadHandle::parse(reference)?;
        let held = self.reader_authority(id).await.ok()??;
        self.receipt_under(&held, id, &handle)
            .await
            .ok()
            .map(|receipt| receipt.tainted)
    }

    /// Retire one reference (cancelled while committing): receipt first, then the body.
    pub(super) async fn withdraw_offloaded(&self, id: &str, reference: &str) {
        let Some(handle) = OffloadHandle::parse(reference) else {
            return;
        };
        self.reclaim_tool_outputs(id, std::slice::from_ref(&handle))
            .await;
    }

    /// The not-yet-adopted references this process issued for `id`.
    pub(super) fn pending_tool_output_handles(&self, id: &str) -> Vec<OffloadHandle> {
        self.tool_output_pending
            .lock()
            .iter()
            .filter(|(session, _)| session == id)
            .filter_map(|(_, handle)| OffloadHandle::parse(handle))
            .collect()
    }

    /// Drop the not-yet-adopted references of `id` (its history was refused or cut).
    pub(super) fn forget_pending_tool_outputs(&self, id: &str) {
        self.tool_output_pending
            .lock()
            .retain(|(session, _)| session != id);
    }

    /// Reclaim the bodies of calls a cut discarded. Reachability is the accepted history of
    /// this session: no other retained view holds a reference. Runs after the cut is visible,
    /// inside the cut's own authority hold; failure leaves only unreadable bytes.
    pub(super) async fn reclaim_tool_outputs(&self, id: &str, handles: &[OffloadHandle]) {
        if handles.is_empty() || crate::infrastructure::utils::sanitize_id(id).is_err() {
            return;
        }
        self.tool_output_pending.lock().retain(|(session, handle)| {
            session != id || !handles.iter().any(|h| h.as_str() == handle)
        });
        let (sessions, owned_id) = (self.sessions_dir.clone(), id.to_owned());
        let names: Vec<String> = handles
            .iter()
            .flat_map(|h| {
                [
                    format!("{}.receipt", h.as_str()),
                    format!("{}.body", h.as_str()),
                ]
            })
            .collect();
        let reclaimed = blocking(move || {
            if let Some(dir) = ObjectDir::open(&sessions, &owned_id, false)? {
                for name in &names {
                    dir.remove(name)?;
                }
            }
            Ok(())
        })
        .await;
        if let Err(e) = reclaimed {
            tracing::warn!("could not reclaim discarded tool outputs: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::{
        ChatMessage, Conversation, MessageRole, ToolCallInfo, ToolResultInfo,
    };
    use crate::domain::ports::StoragePort;
    use session_authority::fault::{self, Action};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use tempfile::TempDir;

    const LIMIT: usize = 256;

    fn store(dir: &TempDir) -> FileSystemStorage {
        FileSystemStorage::new(dir.path().join("sessions"))
            .with_tool_output_offload_unverified(LIMIT)
            .unwrap()
    }

    /// Create the session (a user row) or append one assistant row per result to it; every
    /// row is the call `call-0`, the call `request` names.
    async fn session(store: &FileSystemStorage, id: &str, results: &[&str]) {
        session_rows(store, id, results, true).await;
    }

    /// `wire_id`: record the provider id on each row, as `ask` does; without it the row is the
    /// legacy persisted shape whose call id a load renames.
    async fn session_rows(store: &FileSystemStorage, id: &str, results: &[&str], wire_id: bool) {
        let mut conv = match store.load_conversation(id).await.unwrap() {
            Some(existing) => existing,
            None => {
                let mut fresh = Conversation {
                    id: id.into(),
                    title: "t".into(),
                    created_at: 1,
                    updated_at: 1,
                    ..Default::default()
                };
                fresh.messages.push(ChatMessage {
                    id: "u0".into(),
                    role: MessageRole::User,
                    content: "go".into(),
                    ..Default::default()
                });
                fresh
            }
        };
        for (n, result) in results.iter().enumerate() {
            conv.messages.push(ChatMessage {
                id: format!("a{n}"),
                role: MessageRole::Assistant,
                tool_calls: vec![ToolCallInfo {
                    id: "call-0".into(),
                    name: "Read".into(),
                    input: serde_json::json!({}),
                    result: Some(ToolResultInfo {
                        content: (*result).into(),
                        is_error: false,
                        images: vec![],
                        diff: Default::default(),
                    }),
                    started_at_ms: None,
                    completed_at_ms: None,
                    status: None,
                    // As `ask` records it: a load renames `id` but keeps the wire id here.
                    provider_id: wire_id.then(|| "call-0".to_owned()),
                }],
                ..Default::default()
            });
        }
        store.save_conversation(&conv).await.unwrap();
    }

    /// The excerpt the model was given for `handle`, rebuilt from the stored body.
    fn published(store: &FileSystemStorage, id: &str, handle: &OffloadHandle) -> String {
        let path = store
            .session_dir(id)
            .join(OBJECT_DIR)
            .join(format!("{}.body", handle.as_str()));
        excerpt(&std::fs::read_to_string(path).unwrap(), handle, LIMIT)
    }

    /// Put the issued references into accepted history, as a finished turn does.
    async fn adopt(store: &FileSystemStorage, id: &str, handles: &[&OffloadHandle]) {
        let marked: Vec<String> = handles.iter().map(|h| published(store, id, h)).collect();
        let refs: Vec<&str> = marked.iter().map(String::as_str).collect();
        session(store, id, &refs).await;
    }

    fn request<'a>(body: &'a str, tool: &'a str, is_error: bool) -> OffloadRequest<'a> {
        OffloadRequest {
            tool_use_id: "call-0",
            tool_name: tool,
            is_error,
            origin_tainted: false,
            body,
        }
    }

    fn body(len: usize) -> String {
        "aé€😀 line\n".chars().cycle().take(len).collect()
    }

    async fn issue(store: &FileSystemStorage, id: &str, text: &str, tool: &str) -> OffloadHandle {
        store
            .offload_tool_output(id, request(text, tool, false))
            .await
            .unwrap()
            .unwrap()
    }

    async fn reconstruct(store: &FileSystemStorage, id: &str, handle: &OffloadHandle) -> String {
        let mut text = String::new();
        let mut offset = 0;
        loop {
            let page = store
                .read_offloaded_tool_output(id, handle.as_str(), offset, 700)
                .await
                .unwrap_or_else(|e| {
                    panic!(
                        "page at offset {offset} of {id}: {e:?} ({})",
                        LAST_DENIAL.with(|c| c.get())
                    )
                });
            text.push_str(&page.text);
            offset = page.range.end;
            if offset == page.total_len {
                return text;
            }
        }
    }

    fn objects(dir: &TempDir, id: &str) -> std::path::PathBuf {
        dir.path().join("sessions").join(id).join(OBJECT_DIR)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut n: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        n.sort();
        n
    }

    #[tokio::test]
    async fn a_committed_receipt_is_provisional_before_the_session_authority_is_released() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let (reached_tx, reached) = tokio::sync::oneshot::channel();
        let (release_tx, release) = tokio::sync::oneshot::channel();
        session_authority::fault::arm(
            &dir.path().join("sessions"),
            "tool_output_receipt_committed",
            session_authority::fault::Action::Pause {
                reached: reached_tx,
                release,
            },
        );
        let writer = {
            let store = store.clone();
            tokio::spawn(async move { issue(&store, "s1", &body(2000), "Read").await })
        };
        reached.await.unwrap();
        // Another writer may take the authority the instant it is released and sweep
        // every receipt that is neither adopted nor pending: the committed one must
        // already be pending here, not registered after the release.
        assert_eq!(
            store.pending_tool_output_handles("s1").len(),
            1,
            "a swept window: the receipt is committed but not yet provisional"
        );
        release_tx.send(()).unwrap();
        let handle = writer.await.unwrap();
        assert!(
            objects(&dir, "s1")
                .join(format!("{}.receipt", handle.as_str()))
                .exists()
        );
    }

    #[tokio::test]
    async fn pages_reconstruct_the_original_after_a_restart_with_status_and_trust_kept() {
        let dir = TempDir::new().unwrap();
        let writer = store(&dir);
        session(&writer, "s1", &[]).await;
        let original = body(5000);
        let handle = issue(&writer, "s1", &original, "a2a__peer__skill").await;
        let failed = writer
            .offload_tool_output("s1", request(&original, "Bash", true))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(handle, failed, "repeated bodies never alias");
        adopt(&writer, "s1", &[&handle, &failed]).await;

        let reopened = store(&dir);
        assert_eq!(reconstruct(&reopened, "s1", &handle).await, original);
        let page = reopened
            .read_offloaded_tool_output("s1", failed.as_str(), 0, 100)
            .await
            .unwrap();
        assert!(page.is_error && !page.tainted, "an error is not a taint");
        assert_eq!(
            page.sha256,
            hex::encode(Sha256::digest(original.as_bytes()))
        );
        assert_eq!(page.total_len, original.len() as u64);
        assert_eq!(
            reopened.tool_output_taint("s1", handle.as_str()).await,
            Some(true)
        );
        assert_eq!(
            reopened.tool_output_taint("s1", failed.as_str()).await,
            Some(false)
        );
        let forged = format!("tout1-{}", "0".repeat(32));
        assert_eq!(reopened.tool_output_taint("s1", &forged).await, None);
        assert_eq!(
            reopened.tool_output_taint("s2", handle.as_str()).await,
            None
        );
    }

    #[tokio::test]
    async fn another_session_a_forged_or_a_malformed_reference_reads_nothing() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        session(&store, "s2", &[]).await;
        let original = body(2000);
        let handle = issue(&store, "s1", &original, "Read").await;
        assert!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await
                .is_ok()
        );

        let forged = format!("tout1-{}", "0".repeat(32));
        let path = objects(&dir, "s1");
        for (who, reference) in [
            ("s2", handle.as_str()),
            ("s1", forged.as_str()),
            ("s1", "tout1-../../s1/tool-output/x"),
            ("s1", path.to_str().unwrap()),
            ("../s1", handle.as_str()),
            ("", handle.as_str()),
        ] {
            assert_eq!(
                store
                    .read_offloaded_tool_output(who, reference, 0, 10)
                    .await,
                Err(OffloadReadError::Denied),
                "{who} / {reference}"
            );
        }
        // Receipt and body copied under another session still name their own session.
        let copy = objects(&dir, "s2");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&copy)
            .unwrap();
        for ext in ["body", "receipt"] {
            let name = format!("{}.{ext}", handle.as_str());
            std::fs::copy(path.join(&name), copy.join(&name)).unwrap();
            std::fs::set_permissions(copy.join(&name), std::fs::Permissions::from_mode(0o600))
                .unwrap();
        }
        assert_eq!(
            store
                .read_offloaded_tool_output("s2", handle.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied)
        );
    }

    #[tokio::test]
    async fn a_reference_outside_the_accepted_view_reads_nothing_even_in_its_session() {
        let dir = TempDir::new().unwrap();
        let writer = store(&dir);
        session(&writer, "s1", &[]).await;
        let handle = issue(&writer, "s1", &body(2000), "Read").await;
        assert!(
            writer
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await
                .is_ok()
        );
        // A fresh process: nothing is pending and history never adopted the call (a refused or
        // lost final save), so the object authorizes nothing.
        let restarted = store(&dir);
        assert_eq!(
            restarted
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied)
        );
        // A history that shows a *different* call with the reference does not authorize it.
        let mut conv = writer.load_conversation("s1").await.unwrap().unwrap();
        conv.messages.push(ChatMessage {
            id: "x".into(),
            role: MessageRole::Assistant,
            tool_calls: vec![ToolCallInfo {
                id: "another-call".into(),
                name: "Read".into(),
                input: serde_json::json!({}),
                result: Some(ToolResultInfo {
                    content: published(&writer, "s1", &handle),
                    is_error: false,
                    images: vec![],
                    diff: Default::default(),
                }),
                started_at_ms: None,
                completed_at_ms: None,
                status: None,
                provider_id: None,
            }],
            ..Default::default()
        });
        writer.save_conversation(&conv).await.unwrap();
        assert_eq!(
            restarted
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied)
        );
        adopt(&writer, "s1", &[&handle]).await;
        assert!(
            restarted
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_deleted_session_authorizes_nothing_and_accepts_no_new_output() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let handle = issue(&store, "s1", &body(2000), "Read").await;
        adopt(&store, "s1", &[&handle]).await;
        store.delete_conversation("s1").await.unwrap();
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied)
        );
        assert!(
            !objects(&dir, "s1").exists(),
            "deleting the session reclaimed its outputs"
        );
        let refused = store
            .offload_tool_output("s1", request(&body(2000), "Read", false))
            .await;
        assert!(
            refused.is_err(),
            "a deleted persisted session is an error, not 'nonpersisting'"
        );
    }

    #[tokio::test]
    async fn a_corrupt_loose_or_chunk_damaged_object_returns_no_bytes() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let original = body(3000);
        let handle = issue(&store, "s1", &original, "Read").await;
        assert!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 100)
                .await
                .is_ok()
        );
        let body_file = objects(&dir, "s1").join(format!("{}.body", handle.as_str()));

        std::fs::set_permissions(&body_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 100)
                .await,
            Err(OffloadReadError::Io),
            "an object accessible to others is not trusted"
        );
        std::fs::set_permissions(&body_file, std::fs::Permissions::from_mode(0o600)).unwrap();

        let mut bytes = std::fs::read(&body_file).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&body_file, &bytes).unwrap();
        for offset in [0, 1000] {
            assert_eq!(
                store
                    .read_offloaded_tool_output("s1", handle.as_str(), offset, 100)
                    .await,
                Err(OffloadReadError::Integrity)
            );
        }
        let receipt_file = objects(&dir, "s1").join(format!("{}.receipt", handle.as_str()));
        std::fs::write(&receipt_file, b"{").unwrap();
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 100)
                .await,
            Err(OffloadReadError::Integrity)
        );
    }

    #[tokio::test]
    async fn a_corrupt_body_discloses_no_byte_from_any_chunk_and_bad_ranges_are_rejected() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let original = "x".repeat(3 * OFFLOAD_CHUNK_BYTES as usize + 4096);
        let handle = issue(&store, "s1", &original, "Read").await;
        let body_file = objects(&dir, "s1").join(format!("{}.body", handle.as_str()));
        let mut bytes = std::fs::read(&body_file).unwrap();
        bytes[10] ^= 1;
        std::fs::write(&body_file, &bytes).unwrap();
        let late = 3 * OFFLOAD_CHUNK_BYTES + 100;
        for offset in [late, 0] {
            assert_eq!(
                store
                    .read_offloaded_tool_output("s1", handle.as_str(), offset, 500)
                    .await,
                Err(OffloadReadError::Integrity),
                "damage in the first chunk withholds a page in the last"
            );
        }
        let past = original.len() as u64;
        assert!(matches!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), past, 500)
                .await,
            Err(OffloadReadError::Range(_)) | Err(OffloadReadError::Integrity)
        ));
    }

    #[tokio::test]
    async fn a_credential_shaped_call_id_never_reaches_the_receipt() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let original = body(2000);
        let call = format!("toolu_{}", "AKIAABCDEFGHIJKLMNOP");
        let handle = store
            .offload_tool_output(
                "s1",
                OffloadRequest {
                    tool_use_id: &call,
                    tool_name: "Read",
                    is_error: false,
                    origin_tainted: false,
                    body: &original,
                },
            )
            .await
            .unwrap()
            .unwrap();
        let receipt = std::fs::read_to_string(
            objects(&dir, "s1").join(format!("{}.receipt", handle.as_str())),
        )
        .unwrap();
        assert!(
            !receipt.contains("AKIA") && !receipt.contains(&call),
            "{receipt}"
        );
        assert!(receipt.contains(&text_digest(&call)));
    }

    #[tokio::test]
    async fn a_failure_before_the_receipt_commits_leaves_no_usable_reference_and_is_swept() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let sessions = dir.path().join("sessions");
        let objects = objects(&dir, "s1");
        let original = body(2000);

        fault::arm(&sessions, "tool_output_before_body", Action::Fail);
        assert!(
            store
                .offload_tool_output("s1", request(&original, "Read", false))
                .await
                .is_err()
        );
        assert!(std::fs::read_dir(&objects).map_or(true, |mut d| d.next().is_none()));

        fault::arm(&sessions, "tool_output_before_receipt", Action::Fail);
        assert!(
            store
                .offload_tool_output("s1", request(&original, "Read", false))
                .await
                .is_err()
        );
        let orphan = names(&objects);
        assert_eq!(orphan.len(), 1, "{orphan:?}");
        assert!(orphan[0].ends_with(".body"));
        assert_eq!(
            std::fs::metadata(objects.join(&orphan[0]))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let handle = OffloadHandle::parse(orphan[0].trim_end_matches(".body")).unwrap();
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied),
            "a body without a receipt is not a reference"
        );

        let issued = issue(&store, "s1", &original, "Read").await;
        assert_eq!(
            names(&objects),
            [
                format!("{}.body", issued.as_str()),
                format!("{}.receipt", issued.as_str())
            ],
            "the next write swept the orphan"
        );
    }

    #[tokio::test]
    async fn a_linked_object_directory_is_refused_and_nothing_outside_is_touched() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let elsewhere = dir.path().join("elsewhere");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&elsewhere)
            .unwrap();
        let lookalike = format!("tout1-{}.body", "a".repeat(32));
        std::fs::write(elsewhere.join(&lookalike), b"not ours").unwrap();
        std::fs::write(elsewhere.join("keep.txt"), b"keep").unwrap();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(dir.path().join("sessions/s1"))
            .unwrap();
        std::os::unix::fs::symlink(&elsewhere, objects(&dir, "s1")).unwrap();

        let original = body(2000);
        assert!(
            store
                .offload_tool_output("s1", request(&original, "Read", false))
                .await
                .is_err()
        );
        assert_eq!(names(&elsewhere), ["keep.txt".to_owned(), lookalike]);
    }

    #[tokio::test]
    async fn an_unsaved_session_and_an_unprotected_store_keep_the_result_inline() {
        let dir = TempDir::new().unwrap();
        let enabled = store(&dir);
        let original = body(2000);
        assert!(
            enabled
                .offload_tool_output("never-saved", request(&original, "Read", false))
                .await
                .unwrap()
                .is_none()
        );
        assert!(!dir.path().join("sessions").exists(), "nothing was created");
        let plain = FileSystemStorage::new(dir.path().join("sessions"));
        session(&plain, "s1", &[]).await;
        assert_eq!(plain.tool_output_threshold(), None);
        assert!(
            plain
                .offload_tool_output("s1", request(&original, "Read", false))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            plain
                .read_offloaded_tool_output("s1", &format!("tout1-{}", "0".repeat(32)), 0, 1)
                .await,
            Err(OffloadReadError::Denied)
        );
        assert!(
            FileSystemStorage::new(dir.path().join("x"))
                .with_tool_output_offload_unverified(1)
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_cut_revokes_what_it_discards_only_and_deleting_the_session_reclaims_all() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let original = body(2000);
        let first = issue(&store, "s1", &original, "Read").await;
        let second = issue(&store, "s1", &original, "Read").await;
        adopt(&store, "s1", &[&first, &second]).await;
        let exists = |h: &OffloadHandle, ext: &str| {
            objects(&dir, "s1")
                .join(format!("{}.{ext}", h.as_str()))
                .exists()
        };

        // Keep the user row and the first call; the second call is discarded.
        store.truncate_conversation("s1", 1).await.unwrap();
        assert!(
            store
                .read_offloaded_tool_output("s1", first.as_str(), 0, 10)
                .await
                .is_ok()
        );
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", second.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied),
            "possession of the reference no longer reads the discarded call"
        );
        assert!(!exists(&second, "body") && !exists(&second, "receipt"));
        assert!(exists(&first, "body"));

        store.delete_conversation("s1").await.unwrap();
        assert!(!objects(&dir, "s1").exists());
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", first.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied)
        );
    }

    #[tokio::test]
    async fn a_whole_session_moved_under_the_same_id_keeps_its_references() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let original = body(4000);
        let handle = issue(&store, "s1", &original, "Read").await;
        adopt(&store, "s1", &[&handle]).await;

        fn copy(from: &Path, to: &Path) {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(to)
                .unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), &target).unwrap();
                }
            }
        }
        let moved = TempDir::new().unwrap();
        copy(&dir.path().join("sessions"), &moved.path().join("sessions"));
        let elsewhere = self::store(&moved);
        assert_eq!(reconstruct(&elsewhere, "s1", &handle).await, original);

        // The objects alone, without the session that issued them, authorize nothing.
        let bare = TempDir::new().unwrap();
        copy(&objects(&dir, "s1"), &objects(&bare, "s1"));
        assert_eq!(
            self::store(&bare)
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied)
        );
    }

    #[tokio::test]
    async fn provisional_references_end_with_their_turn_even_in_the_same_store() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let handle = issue(&store, "s1", &body(2000), "Read").await;
        assert!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await
                .is_ok()
        );
        // The turn ended (completed, failed or cancelled) and history never adopted the call.
        store.retire_provisional_tool_outputs("s1");
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied)
        );
        // Adopted history keeps authorizing it.
        adopt(&store, "s1", &[&handle]).await;
        assert!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await
                .is_ok()
        );
        // A failed save of the session retires what was still provisional.
        let second = issue(&store, "s1", &body(2000), "Read").await;
        store.forget_pending_tool_outputs("s1");
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", second.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied)
        );
    }

    #[tokio::test]
    async fn a_withdrawn_reference_and_an_unpersistable_session_publish_nothing() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let handle = issue(&store, "s1", &body(2000), "Read").await;
        store.withdraw_tool_output("s1", handle.as_str()).await;
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied)
        );
        assert!(
            names(&objects(&dir, "s1")).is_empty(),
            "no body or receipt remains"
        );

        store.note_persistence_refused("lost");
        let refused = store
            .offload_tool_output("lost", request(&body(2000), "Read", false))
            .await;
        assert!(
            refused.is_err(),
            "an intended durable session without a record withholds"
        );
    }

    #[tokio::test]
    async fn the_producers_origin_taint_is_recorded_whatever_the_tool() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let text = body(2000);
        let handle = store
            .offload_tool_output(
                "s1",
                OffloadRequest {
                    origin_tainted: true,
                    ..request(&text, "Read", false)
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            store.tool_output_taint("s1", handle.as_str()).await,
            Some(true)
        );
    }

    #[tokio::test]
    async fn a_cut_by_another_process_ends_a_provisional_grant_and_unadopted_objects_are_reclaimed()
    {
        let dir = TempDir::new().unwrap();
        let first = store(&dir);
        session(&first, "s1", &[]).await;
        let handle = issue(&first, "s1", &body(2000), "Read").await;
        assert!(
            first
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await
                .is_ok()
        );
        // Another process cuts the session: this process's pending set cannot know.
        let other = store(&dir);
        other.truncate_conversation("s1", 0).await.unwrap();
        assert_eq!(
            first
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied),
            "a grant issued before the cut is dead after it"
        );
        // The turn ended without adoption: the next issuance reclaims the dead pair.
        let second = issue(&first, "s1", &body(2000), "Read").await;
        assert!(
            !objects(&dir, "s1")
                .join(format!("{}.receipt", handle.as_str()))
                .exists()
        );
        assert!(
            !objects(&dir, "s1")
                .join(format!("{}.body", handle.as_str()))
                .exists()
        );
        assert!(
            objects(&dir, "s1")
                .join(format!("{}.receipt", second.as_str()))
                .exists()
        );
    }

    #[tokio::test]
    async fn the_per_session_quota_withholds_with_a_body_free_error() {
        let dir = TempDir::new().unwrap();
        let mut limited = store(&dir);
        limited.tool_output_quota = 5000;
        session(&limited, "s1", &[]).await;
        let text = body(2000);
        let first = issue(&limited, "s1", &text, "Read").await;
        adopt(&limited, "s1", &[&first]).await;
        let second = limited
            .offload_tool_output("s1", request(&text, "Read", false))
            .await;
        let third = limited
            .offload_tool_output("s1", request(&text, "Read", false))
            .await;
        assert!(
            second.is_err() || third.is_err(),
            "adopted objects accumulate until the quota refuses: {second:?} {third:?}"
        );
        for refusal in [second, third].into_iter().filter_map(Result::err) {
            assert!(!refusal.to_string().contains("line"), "{refusal}");
        }
    }

    #[tokio::test]
    async fn a_session_replaced_since_the_turn_began_issues_nothing() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        store.begin_tool_output_turn("s1").await;
        store.delete_conversation("s1").await.unwrap();
        store
            .create_conversation(&Conversation {
                id: "s1".into(),
                title: "t".into(),
                created_at: 1,
                updated_at: 1,
                ..Default::default()
            })
            .await
            .unwrap();
        let refused = store
            .offload_tool_output("s1", request(&body(2000), "Read", false))
            .await;
        assert!(
            refused.is_err(),
            "the old turn must not commit under the new epoch"
        );
        store.retire_provisional_tool_outputs("s1");
    }

    #[tokio::test]
    async fn a_crash_between_body_and_receipt_leaves_nothing_readable_after_reload() {
        let dir = TempDir::new().unwrap();
        let writer = store(&dir);
        session(&writer, "s1", &[]).await;
        fault::arm(
            &dir.path().join("sessions"),
            "tool_output_before_receipt",
            Action::Fail,
        );
        assert!(
            writer
                .offload_tool_output("s1", request(&body(2000), "Read", false))
                .await
                .is_err()
        );
        // A new process loads the session: the orphan body is no reference, and settling
        // the turn (which accepted history never carried) removes it.
        let reloaded = store(&dir);
        let orphan = names(&objects(&dir, "s1"));
        assert_eq!(orphan.len(), 1, "{orphan:?}");
        let handle = OffloadHandle::parse(orphan[0].trim_end_matches(".body")).unwrap();
        assert_eq!(
            reloaded
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied)
        );
        reloaded.recover_tool_outputs("s1").await.unwrap();
        assert!(names(&objects(&dir, "s1")).is_empty());
    }

    #[tokio::test]
    async fn a_receipt_of_another_format_version_reads_nothing() {
        let dir = TempDir::new().unwrap();
        let writer = store(&dir);
        session(&writer, "s1", &[]).await;
        let handle = issue(&writer, "s1", &body(2000), "Read").await;
        adopt(&writer, "s1", &[&handle]).await;
        let receipt = objects(&dir, "s1").join(format!("{}.receipt", handle.as_str()));
        let json = std::fs::read_to_string(&receipt).unwrap();
        assert!(json.contains("\"version\":1"));
        let restarted = store(&dir);
        assert!(
            restarted
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await
                .is_ok()
        );
        std::fs::write(&receipt, json.replace("\"version\":1", "\"version\":2")).unwrap();
        assert_eq!(
            store(&dir)
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied),
            "an unknown receipt format fails closed"
        );
    }

    #[tokio::test]
    async fn a_retained_session_keeps_its_reference_when_its_fork_is_cut() {
        let dir = TempDir::new().unwrap();
        let writer = store(&dir);
        session(&writer, "s1", &[]).await;
        let handle = issue(&writer, "s1", &body(2000), "Read").await;
        adopt(&writer, "s1", &[&handle]).await;
        let conv = writer.load_conversation("s1").await.unwrap().unwrap();
        let fork = writer.fork_conversation(&conv, 1).await.unwrap();
        writer.truncate_conversation(&fork, 0).await.unwrap();
        // After a resume (new process) the retained original still reads; the fork never could.
        let resumed = store(&dir);
        assert!(
            resumed
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await
                .is_ok()
        );
        assert_eq!(
            resumed
                .read_offloaded_tool_output(&fork, handle.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied)
        );
    }

    #[tokio::test]
    async fn a_commit_straggling_past_its_turns_retirement_is_collected_not_kept() {
        let dir = TempDir::new().unwrap();
        let store = std::sync::Arc::new(store(&dir));
        session(&store, "s1", &[]).await;
        store.begin_tool_output_turn("s1").await;
        let live = issue(&store, "s1", &body(2000), "Read").await;
        let (reached_tx, reached) = tokio::sync::oneshot::channel();
        let (release_tx, release) = tokio::sync::oneshot::channel();
        session_authority::fault::arm(
            &dir.path().join("sessions"),
            "tool_output_before_pending",
            session_authority::fault::Action::Pause {
                reached: reached_tx,
                release,
            },
        );
        let writer = store.clone();
        let commit = tokio::spawn(async move {
            writer
                .offload_tool_output("s1", request(&body(2000), "Read", false))
                .await
        });
        reached.await.unwrap();
        // The producer is interrupted: its guard retires the turn's grants mid-commit.
        store.retire_provisional_tool_outputs("s1");
        release_tx.send(()).unwrap();
        let straggler = commit.await.unwrap().unwrap().unwrap();
        store.settle_tool_outputs("s1").await.unwrap();
        let have = |h: &OffloadHandle| {
            objects(&dir, "s1")
                .join(format!("{}.receipt", h.as_str()))
                .exists()
        };
        assert!(
            !have(&straggler),
            "no body, receipt or grant outlives the turn"
        );
        assert!(store.pending_tool_output_handles("s1").is_empty());
        // Control: a live turn's pending issuance is still kept by a settlement.
        store.begin_tool_output_turn("s1").await;
        let live2 = issue(&store, "s1", &body(2000), "Read").await;
        store.settle_tool_outputs("s1").await.unwrap();
        assert!(have(&live2), "a live turn's pending issuance survives");
        let _ = live;
    }

    #[tokio::test]
    async fn a_commit_is_owed_a_settlement_from_before_its_first_write() {
        let dir = TempDir::new().unwrap();
        let store = std::sync::Arc::new(store(&dir));
        session(&store, "s1", &[]).await;
        assert!(!store.tool_output_owed("s1"));
        let (reached_tx, reached) = tokio::sync::oneshot::channel();
        let (release_tx, release) = tokio::sync::oneshot::channel();
        session_authority::fault::arm(
            &dir.path().join("sessions"),
            "tool_output_before_receipt",
            session_authority::fault::Action::Pause {
                reached: reached_tx,
                release,
            },
        );
        let writer = store.clone();
        let commit = tokio::spawn(async move {
            writer
                .offload_tool_output("s1", request(&body(2000), "Read", false))
                .await
        });
        reached.await.unwrap();
        // The body is written, the receipt is not: the finalizer already owes this session.
        assert!(store.tool_output_owed("s1"));
        release_tx.send(()).unwrap();
        commit.await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn live_finalization_is_linear_and_skips_listing_when_nothing_was_issued() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let issued = issue(&store, "s1", &body(2000), "Read").await;
        store.retire_provisional_tool_outputs("s1");
        // Thousands of other bodies with their receipts (as many adopted pairs would leave).
        let objects_dir = objects(&dir, "s1");
        for n in 0..20_000u32 {
            let stem = format!("tout1-{n:032x}");
            std::fs::write(objects_dir.join(format!("{stem}.body")), b"x").unwrap();
            std::fs::write(objects_dir.join(format!("{stem}.receipt")), b"{}").unwrap();
        }
        let started = std::time::Instant::now();
        store.settle_tool_outputs("s1").await.unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
        assert!(
            !objects_dir
                .join(format!("{}.receipt", issued.as_str()))
                .exists()
        );
        assert!(
            objects_dir.join(format!("tout1-{:032x}.body", 7)).exists(),
            "others untouched"
        );
        // The filler pairs were written world-readable (recovery would refuse them): drop them.
        for n in 0..20_000u32 {
            let stem = format!("tout1-{n:032x}");
            std::fs::remove_file(objects_dir.join(format!("{stem}.body"))).unwrap();
            std::fs::remove_file(objects_dir.join(format!("{stem}.receipt"))).unwrap();
        }
        // Nothing issued any more: a recognizable orphan body (no receipt) appears, and a
        // finalization of a turn that issued nothing must not even look at the directory.
        let orphan = objects_dir.join("tout1-deadbeefdeadbeefdeadbeefdeadbeef.body");
        std::fs::write(&orphan, b"orphan").unwrap();
        std::fs::set_permissions(&orphan, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!store.tool_output_owed("s1"));
        store.settle_tool_outputs("s1").await.unwrap();
        assert!(orphan.exists(), "a no-issuance finalization lists nothing");
        // Explicit recovery (the pre-turn crash backstop) is what reclaims it.
        store.recover_tool_outputs("s1").await.unwrap();
        assert!(!orphan.exists(), "recovery removes the orphan body");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retirement_and_grant_insertion_are_atomic() {
        use session_authority::fault::{SyncPause, arm_sync};
        let dir = TempDir::new().unwrap();
        let store = std::sync::Arc::new(store(&dir));
        session(&store, "s1", &[]).await;
        store.begin_tool_output_turn("s1").await;
        let (reached_tx, reached_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        // Parked after the retired check, before the grant insertion.
        arm_sync(
            &dir.path().join("sessions"),
            "tool_output_grant_commit",
            SyncPause {
                reached: reached_tx,
                release: release_rx,
            },
        );
        let writer = store.clone();
        let commit = tokio::spawn(async move {
            writer
                .offload_tool_output("s1", request(&body(2000), "Read", false))
                .await
        });
        tokio::task::spawn_blocking(move || reached_rx.recv().unwrap())
            .await
            .unwrap();
        // The turn ends while the commit is parked between its check and its insertion.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let retiring = store.clone();
        let retire = std::thread::spawn(move || {
            retiring.retire_provisional_tool_outputs("s1");
            done_tx.send(()).unwrap();
        });
        let retired_while_parked = done_rx
            .recv_timeout(std::time::Duration::from_millis(300))
            .is_ok();
        release_tx.send(()).unwrap();
        retire.join().unwrap();
        let old = commit.await.unwrap().unwrap().unwrap();
        // A new turn of the same session issues after the old one ended.
        store.begin_tool_output_turn("s1").await;
        let fresh = issue(&store, "s1", &body(2000), "Read").await;
        store.settle_tool_outputs("s1").await.unwrap();
        let have = |h: &OffloadHandle, ext: &str| {
            objects(&dir, "s1")
                .join(format!("{}.{ext}", h.as_str()))
                .exists()
        };
        assert!(
            !have(&old, "receipt") && !have(&old, "body"),
            "the old turn's receipt and body disappear"
        );
        assert!(
            store
                .read_offloaded_tool_output("s1", old.as_str(), 0, 10)
                .await
                .is_err(),
            "a read through the retired handle is denied"
        );
        assert!(have(&fresh, "receipt"), "a new turn's grant survives");
        assert!(
            store
                .read_offloaded_tool_output("s1", fresh.as_str(), 0, 10)
                .await
                .is_ok()
        );
        assert!(
            !retired_while_parked,
            "retirement waits for the commit's critical section"
        );
    }

    #[tokio::test]
    async fn a_producer_dropped_between_spawn_and_first_poll_still_owes_and_leaves_nothing() {
        let dir = TempDir::new().unwrap();
        let store = std::sync::Arc::new(store(&dir));
        session(&store, "s1", &[]).await;
        store.begin_tool_output_turn("s1").await;
        let (reached_tx, reached) = tokio::sync::oneshot::channel();
        let (release_tx, release) = tokio::sync::oneshot::channel();
        session_authority::fault::arm(
            &dir.path().join("sessions"),
            "owned_task_start",
            session_authority::fault::Action::Pause {
                reached: reached_tx,
                release,
            },
        );
        let writer = store.clone();
        let producer = tokio::spawn(async move {
            writer
                .offload_tool_output("s1", request(&body(2000), "Read", false))
                .await
        });
        reached.await.unwrap();
        // The producer is aborted: the writer is detached and has not run a single step.
        producer.abort();
        let _ = producer.await;
        store.retire_provisional_tool_outputs("s1");
        assert!(
            store.tool_output_owed("s1"),
            "the debt is registered before the writer is detached"
        );
        let finalizer = store.clone();
        let settle = tokio::spawn(async move { finalizer.settle_tool_outputs("s1").await });
        release_tx.send(()).unwrap();
        settle.await.unwrap().unwrap();
        assert!(
            names(&objects(&dir, "s1")).is_empty(),
            "no body or receipt survives the finalization: {:?}",
            names(&objects(&dir, "s1"))
        );
        assert!(store.pending_tool_output_handles("s1").is_empty());
        assert!(!store.tool_output_owed("s1"));
        assert!(store.tool_output_retired.lock().is_empty());
    }

    #[tokio::test]
    async fn a_clean_quota_refusal_is_not_an_issuance() {
        let dir = TempDir::new().unwrap();
        let mut limited = store(&dir);
        limited.tool_output_quota = 100;
        session(&limited, "s1", &[]).await;
        limited.begin_tool_output_turn("s1").await;
        let refused = limited
            .offload_tool_output("s1", request(&body(2000), "Read", false))
            .await;
        assert!(refused.is_err(), "{refused:?}");
        assert!(
            !limited.tool_output_owed("s1"),
            "a refusal that wrote nothing owes nothing"
        );
        assert!(names(&objects(&dir, "s1")).is_empty());
    }

    #[tokio::test]
    async fn one_turn_sessions_leave_no_retirement_bookkeeping() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        for n in 0..25 {
            let id = format!("one-turn-{n}");
            session(&store, &id, &[]).await;
            store.begin_tool_output_turn(&id).await;
            if n % 2 == 0 {
                issue(&store, &id, &body(2000), "Read").await;
            }
            store.retire_provisional_tool_outputs(&id);
            store.settle_tool_outputs(&id).await.unwrap();
        }
        assert!(
            store.tool_output_retired.lock().is_empty(),
            "{:?}",
            store.tool_output_retired.lock()
        );
        assert!(store.tool_output_issued.lock().is_empty());
    }

    #[tokio::test]
    async fn a_finishing_process_never_collects_another_processs_pending_issuance() {
        let dir = TempDir::new().unwrap();
        let (a, b) = (store(&dir), store(&dir));
        session(&a, "s1", &[]).await;
        // Two processes resume one session. A issues and then fails; B issues after A.
        let mine = issue(&a, "s1", &body(2000), "Read").await;
        let theirs = issue(&b, "s1", &body(2000), "Read").await;
        a.retire_provisional_tool_outputs("s1");
        a.settle_tool_outputs("s1").await.unwrap();
        let have = |h: &OffloadHandle| {
            objects(&dir, "s1")
                .join(format!("{}.receipt", h.as_str()))
                .exists()
        };
        assert!(!have(&mine), "A's own unadopted pair is collected");
        assert!(
            have(&theirs),
            "B's issued-but-unsaved pair survives A's finalizer"
        );
        // B saves its excerpt and pages the body.
        adopt(&b, "s1", &[&theirs]).await;
        assert!(
            b.read_offloaded_tool_output("s1", theirs.as_str(), 0, 10)
                .await
                .is_ok(),
            "B's excerpt still pages after A finalized"
        );
    }

    #[tokio::test]
    async fn settling_keeps_a_live_turns_pending_output_and_removes_a_retired_turns() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let pending = issue(&store, "s1", &body(2000), "Read").await;
        // An old finalizer settles while another turn's issuance is still provisional: the
        // live turn's output is not reclaimed.
        store.settle_tool_outputs("s1").await.unwrap();
        let receipt = objects(&dir, "s1").join(format!("{}.receipt", pending.as_str()));
        assert!(
            receipt.exists(),
            "a live turn's pending output survives a settlement"
        );
        // Once that turn retires without being adopted, the settlement removes it.
        store.retire_provisional_tool_outputs("s1");
        store.settle_tool_outputs("s1").await.unwrap();
        assert!(!receipt.exists());
    }

    #[tokio::test]
    async fn an_unreadable_accepted_history_settles_nothing_and_revokes_provisional_access() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let adopted = issue(&store, "s1", &body(2000), "Read").await;
        adopt(&store, "s1", &[&adopted]).await;
        let orphan = issue(&store, "s1", &body(2000), "Read").await;
        assert!(
            store
                .read_offloaded_tool_output("s1", orphan.as_str(), 0, 10)
                .await
                .is_ok(),
            "control: the provisional grant reads before the settlement"
        );
        // The accepted history cannot be read at the finalizer (this one lookup only).
        fault::arm(
            &dir.path().join("sessions"),
            "tool_output_accepted_read",
            Action::Fail,
        );
        let failure = store.settle_tool_outputs("s1").await.unwrap_err();
        assert!(
            matches!(failure, StorageError::Indeterminate(_)),
            "a distinguishable failure, not an empty history: {failure:?}"
        );
        let have = |h: &OffloadHandle| {
            objects(&dir, "s1")
                .join(format!("{}.receipt", h.as_str()))
                .exists()
        };
        assert!(
            have(&adopted) && have(&orphan),
            "nothing uncertain was swept"
        );
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", orphan.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied),
            "the retired provisional grant reads nothing"
        );
        // The lookup works again: recovery keeps the adopted pair and removes the orphan.
        store.settle_tool_outputs("s1").await.unwrap();
        assert!(have(&adopted) && !have(&orphan));
    }

    #[tokio::test]
    async fn settling_removes_only_what_accepted_history_does_not_carry() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let kept = issue(&store, "s1", &body(2000), "Read").await;
        let dropped = issue(&store, "s1", &body(2000), "Read").await;
        adopt(&store, "s1", &[&kept]).await;
        store.retire_provisional_tool_outputs("s1");
        store.settle_tool_outputs("s1").await.unwrap();
        let have = |h: &OffloadHandle| {
            objects(&dir, "s1")
                .join(format!("{}.receipt", h.as_str()))
                .exists()
        };
        assert!(have(&kept) && !have(&dropped));
        assert!(
            store
                .read_offloaded_tool_output("s1", kept.as_str(), 0, 10)
                .await
                .is_ok()
        );
    }
}
