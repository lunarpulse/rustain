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
use crate::domain::errors::StorageError;
use crate::domain::models::tool_output::{
    OFFLOAD_BODY_MAX_BYTES, OFFLOAD_CHUNK_BYTES, OffloadHandle, OffloadPage, OffloadReadError,
    OffloadReceipt, OffloadRequest, READ_PAGE_MAX_BYTES, handles_in, page_len,
};

const OBJECT_DIR: &str = "tool-output";
const MAX_RECEIPT_BYTES: u64 = 16 * 1024;

#[cfg(test)]
thread_local! {
    static LAST_DENIAL: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
}

/// The uniform, body-free denial; under test the branch that fired is recorded.
fn deny(_reason: &'static str) -> OffloadReadError {
    #[cfg(test)]
    LAST_DENIAL.with(|c| c.set(_reason));
    OffloadReadError::Denied
}

fn io_error(context: &str, error: std::io::Error) -> StorageError {
    StorageError::IoError(format!("{context}: {error}"))
}

fn invalid(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

/// Run blocking descriptor work off the async executor.
async fn blocking<T: Send + 'static>(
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

fn open_child_dir(parent: &File, name: &str, create: bool) -> std::io::Result<Option<File>> {
    match open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
        Ok(dir) => Ok(Some(dir)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            mkdir_at(parent, name)?;
            // The new entry is durable only once its parent is.
            parent.sync_all()?;
            open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY, 0).map(Some)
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
enum Capped {
    Missing,
    TooLarge,
    Bytes(Vec<u8>),
}

/// The verified object directory of one session.
struct ObjectDir {
    root: File,
    dir: File,
}

impl ObjectDir {
    /// Open (or, with `create`, make) `<root>/<id>/tool-output` without following a link at
    /// any component, verifying type, owner, mode and mount of what was actually opened.
    /// `None` when it does not exist and `create` is not set.
    fn open(sessions_dir: &Path, id: &str, create: bool) -> std::io::Result<Option<Self>> {
        let root = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(sessions_dir)
        {
            Ok(root) => root,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some(session) = open_child_dir(&root, id, create)? else {
            return Ok(None);
        };
        validate_object(&session, &root, true)?;
        let Some(dir) = open_child_dir(&session, OBJECT_DIR, create)? else {
            return Ok(None);
        };
        validate_object(&dir, &root, true)?;
        require_private(&dir)?;
        Ok(Some(Self { root, dir }))
    }

    /// An existing regular object, checked on the descriptor.
    fn open_file(&self, name: &str) -> std::io::Result<Option<File>> {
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

    fn read_capped(&self, name: &str, cap: u64) -> std::io::Result<Capped> {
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

    fn names(&self) -> std::io::Result<Vec<String>> {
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
        // SAFETY: `stream` is a valid open directory stream until `closedir`.
        unsafe {
            libc::rewinddir(stream);
            loop {
                let entry = libc::readdir(stream);
                if entry.is_null() {
                    break;
                }
                let name = std::ffi::CStr::from_ptr((*entry).d_name.as_ptr())
                    .to_string_lossy()
                    .into_owned();
                if name != "." && name != ".." {
                    names.push(name);
                }
            }
            libc::closedir(stream);
        }
        Ok(names)
    }

    /// Remove what a writer that stopped mid-commit left. Only names this store writes are
    /// touched; called while the session authority is held, so none belongs to a live writer.
    fn sweep_uncommitted(&self) -> std::io::Result<()> {
        let names = self.names()?;
        let receipts: HashSet<&str> = names
            .iter()
            .filter_map(|n| n.strip_suffix(".receipt"))
            .collect();
        for name in &names {
            let stale = name.starts_with(".tmp-")
                || name.strip_suffix(".body").is_some_and(|stem| {
                    OffloadHandle::parse(stem).is_some() && !receipts.contains(stem)
                });
            if stale {
                self.remove(name)?;
            }
        }
        Ok(())
    }
}

fn cstring(name: &str) -> std::io::Result<std::ffi::CString> {
    std::ffi::CString::new(name).map_err(|_| invalid("invalid name"))
}

fn chunk_digests(body: &[u8]) -> Vec<String> {
    body.chunks(OFFLOAD_CHUNK_BYTES as usize)
        .map(|chunk| hex::encode(Sha256::digest(chunk)))
        .collect()
}

/// One verified page of `receipt`'s body: reads and checks only the chunks the page touches.
fn read_page(
    dir: &ObjectDir,
    receipt: &OffloadReceipt,
    handle: &OffloadHandle,
    offset: u64,
    max_bytes: usize,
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
    if file.metadata().map_err(|_| OffloadReadError::Io)?.len() != len {
        return Err(OffloadReadError::Integrity);
    }
    let end = (offset + max_bytes.min(READ_PAGE_MAX_BYTES) as u64 + 1).min(len);
    let (first, last) = (offset / chunk, (end - 1) / chunk);
    let base = first * chunk;
    let mut buffer = Vec::new();
    for index in first..=last {
        let start = index * chunk;
        let mut piece = vec![0u8; chunk.min(len - start) as usize];
        file.read_exact_at(&mut piece, start)
            .map_err(|_| OffloadReadError::Integrity)?;
        if hex::encode(Sha256::digest(&piece)) != receipt.chunks[index as usize] {
            return Err(OffloadReadError::Integrity);
        }
        buffer.extend_from_slice(&piece);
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
    async fn has_session_footprint(&self, id: &str) -> Result<bool, StorageError> {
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
    /// inline. A persisted session that is deleted, unreadable or ambiguous is an error with no
    /// body in it.
    pub(super) async fn offload_body(
        &self,
        id: &str,
        request: OffloadRequest<'_>,
    ) -> Result<Option<OffloadHandle>, StorageError> {
        if !self.offload_dir_valid(id) {
            return Ok(None);
        }
        if request.body.len() as u64 > OFFLOAD_BODY_MAX_BYTES {
            return Err(StorageError::IoError(format!(
                "the output is {} bytes, more than the {OFFLOAD_BODY_MAX_BYTES} byte offload limit",
                request.body.len()
            )));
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
                    if self.persist_refused.lock().contains(id) {
                        return Err(StorageError::Indeterminate(
                            "the session could not be persisted, so its output is withheld".into(),
                        ));
                    }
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
        );
        let receipt_json = serde_json::to_vec(&receipt)
            .map_err(|e| StorageError::SerializationError(e.to_string()))?;
        if receipt_json.len() as u64 > MAX_RECEIPT_BYTES {
            return Err(StorageError::IoError(
                "the receipt for this call would exceed the receipt size limit".into(),
            ));
        }

        #[cfg(test)]
        if session_authority::fault::hit(held.root(), "tool_output_before_body").await {
            return Err(StorageError::Indeterminate(
                "injected stop before the body".into(),
            ));
        }
        let (sessions, owned_id) = (self.sessions_dir.clone(), id.to_owned());
        let (body_name, receipt_name) = (
            format!("{}.body", handle.as_str()),
            format!("{}.receipt", handle.as_str()),
        );
        let body = bytes.to_vec();
        let write_body = {
            let (sessions, owned_id, body_name) =
                (sessions.clone(), owned_id.clone(), body_name.clone());
            blocking(move || {
                let dir = ObjectDir::open(&sessions, &owned_id, true)?
                    .ok_or_else(|| invalid("the object directory could not be created"))?;
                dir.sweep_uncommitted()?;
                dir.write_new(&body_name, &body)
            })
        };
        write_body
            .await
            .map_err(|e| io_error("failed to write the tool output", e))?;
        #[cfg(test)]
        if session_authority::fault::hit(held.root(), "tool_output_before_receipt").await {
            return Err(StorageError::Indeterminate(
                "injected stop before the receipt".into(),
            ));
        }
        let committed = {
            let (sessions, owned_id, body_name) = (sessions, owned_id, body_name.clone());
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
        };
        committed
            .await
            .map_err(|e| io_error("failed to commit the tool output receipt", e))?;
        self.tool_output_pending
            .lock()
            .insert((id.to_owned(), handle.as_str().to_owned()));
        Ok(Some(handle))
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

    /// Whether the producing call is in the accepted history, or was issued by this process
    /// and not yet adopted into it.
    async fn in_accepted_view(&self, id: &str, handle: &OffloadHandle, tool_use_id: &str) -> bool {
        let in_history = match self.read_inner(id).await {
            Ok(Some(loaded)) => loaded
                .conv
                .messages
                .iter()
                .flat_map(|m| &m.tool_calls)
                .filter(|call| call.wire_id() == tool_use_id)
                .filter_map(|call| call.result.as_ref())
                .any(|result| handles_in(&result.content).contains(handle)),
            _ => false,
        };
        let key = (id.to_owned(), handle.as_str().to_owned());
        let mut pending = self.tool_output_pending.lock();
        if in_history {
            pending.remove(&key);
            true
        } else {
            pending.contains(&key)
        }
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
        if !self
            .in_accepted_view(id, &handle, &receipt.tool_use_id)
            .await
        {
            return Err(deny("not-in-accepted-view"));
        }
        let sessions = self.sessions_dir.clone();
        let owned_id = id.to_owned();
        // `held` stays alive across the read: no writer or cut interleaves with a page.
        let page = blocking(move || {
            Ok(ObjectDir::open(&sessions, &owned_id, false)?
                .map(|dir| read_page(&dir, &receipt, &handle, offset, max_bytes)))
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

    /// Put the issued references into accepted history, as a finished turn does.
    async fn adopt(store: &FileSystemStorage, id: &str, handles: &[&OffloadHandle]) {
        let marked: Vec<String> = handles
            .iter()
            .map(|h| format!("[{}]", h.as_str()))
            .collect();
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
                    content: format!("[{}]", handle.as_str()),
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
    async fn a_page_reads_and_verifies_only_the_chunks_it_touches_and_rejects_bad_ranges() {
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
        assert!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), late, 500)
                .await
                .is_ok(),
            "damage in the first chunk does not touch a page in the last"
        );
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 500)
                .await,
            Err(OffloadReadError::Integrity)
        );
        let past = original.len() as u64;
        assert!(matches!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), past, 500)
                .await,
            Err(OffloadReadError::Range(_))
        ));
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
    async fn a_receipt_too_large_to_read_back_is_refused_before_anything_is_written() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let original = body(2000);
        let long_call = "c".repeat(20 * 1024);
        let refused = store
            .offload_tool_output(
                "s1",
                OffloadRequest {
                    tool_use_id: &long_call,
                    tool_name: "Read",
                    is_error: false,
                    origin_tainted: false,
                    body: &original,
                },
            )
            .await;
        assert!(refused.is_err());
        assert!(!objects(&dir, "s1").exists(), "no file was written");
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
    async fn a_legacy_turns_empty_row_keeps_its_wire_id_and_its_reference() {
        let dir = TempDir::new().unwrap();
        let writer = store(&dir);
        session(&writer, "s1", &[]).await;
        let handle = issue(&writer, "s1", &body(2000), "Read").await;
        // The persisted shape of a row with no provider id and no turns.
        session_rows(&writer, "s1", &[&format!("[{}]", handle.as_str())], false).await;
        let restarted = store(&dir);
        assert!(
            restarted
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await
                .is_ok()
        );
    }
}
