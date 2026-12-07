//! Tool-output offload store (Epic 23 R5, ADR-23-3-01).
//!
//! An oversized text result lives in `<sessions>/<id>/tool-output/`, inside the protected
//! external session bucket (D-44) and under the session's own directory, so deleting the
//! session removes it and a fork (a different id) never sees it. Per reference:
//!
//! * `<handle>.body`: the original bytes, committed first;
//! * `<handle>.receipt`: the private receipt binding handle, session, producing call, status,
//!   trust, length and digest. **It is the commit point**: a body without a receipt is
//!   unreachable and swept by the next write under the session authority;
//! * `<handle>.revoked`: written before a cut that discards the call becomes visible.
//!
//! Every read re-derives authority from the calling session and the files alone (never from
//! the reference string): the receipt must name this session, the call must not be revoked,
//! and the body must match the receipt's length and digest before any byte is returned.

use std::path::{Path, PathBuf};

use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use super::{FileSystemStorage, SessionLayout, WriteStage, session_authority};
use crate::domain::errors::StorageError;
use crate::domain::models::tool_output::{
    OFFLOAD_BODY_MAX_BYTES, OffloadHandle, OffloadPage, OffloadReadError, OffloadReceipt,
    OffloadRequest, page_range,
};

const OBJECT_DIR: &str = "tool-output";
const MAX_RECEIPT_BYTES: u64 = 16 * 1024;

fn object(dir: &Path, handle: &OffloadHandle, extension: &str) -> PathBuf {
    dir.join(format!("{}.{extension}", handle.as_str()))
}

fn io_error(context: &str, error: std::io::Error) -> StorageError {
    StorageError::IoError(format!("{context}: {error}"))
}
/// Owner-only, like every other file of the protected session bucket.
async fn make_private(path: &Path) -> Result<(), StorageError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .await
            .map_err(|e| io_error("failed to restrict a stored tool output", e))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn write_error(what: &str, (stage, error): (WriteStage, std::io::Error)) -> StorageError {
    let step = match stage {
        WriteStage::Write => "write",
        WriteStage::Rename => "commit",
    };
    io_error(&format!("failed to {step} the {what}"), error)
}

/// Why an object could not be read whole.
enum ObjectError {
    Missing,
    Unreadable,
    TooLarge,
}

/// The bytes of one regular file of at most `cap` bytes (a link or directory is refused).
async fn read_object(path: &Path, cap: u64) -> Result<Vec<u8>, ObjectError> {
    let meta = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => ObjectError::Missing,
            _ => ObjectError::Unreadable,
        })?;
    if !meta.file_type().is_file() {
        return Err(ObjectError::Unreadable);
    }
    if meta.len() > cap {
        return Err(ObjectError::TooLarge);
    }
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| ObjectError::Unreadable)?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(cap + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| ObjectError::Unreadable)?;
    if bytes.len() as u64 > cap {
        return Err(ObjectError::TooLarge);
    }
    Ok(bytes)
}

impl FileSystemStorage {
    /// The session's object directory; `None` for an id that is not a physical session key.
    fn offload_dir(&self, id: &str) -> Option<PathBuf> {
        crate::infrastructure::utils::sanitize_id(id).ok()?;
        Some(self.session_dir(id).join(OBJECT_DIR))
    }

    /// Commit `request.body` and its receipt, in that order, and issue the reference.
    ///
    /// `Ok(None)`: this store does not offload, or the session is not persisted (a dry run or
    /// an unsaved child owns no reference), so the caller keeps the result inline.
    pub(super) async fn offload_body(
        &self,
        id: &str,
        request: OffloadRequest<'_>,
    ) -> Result<Option<OffloadHandle>, StorageError> {
        if self.tool_output_threshold.is_none() {
            return Ok(None);
        }
        let Some(dir) = self.offload_dir(id) else {
            return Ok(None);
        };
        if request.body.len() as u64 > OFFLOAD_BODY_MAX_BYTES {
            return Err(StorageError::IoError(format!(
                "the output is {} bytes, more than the {OFFLOAD_BODY_MAX_BYTES} byte offload limit",
                request.body.len()
            )));
        }
        if self.detect_layout(id).await == SessionLayout::Missing {
            return Ok(None);
        }
        // Serialized with every other writer of the session, and refused once it is deleted.
        let mut held = session_authority::acquire(&self.sessions_dir, id).await?;
        self.recover(&mut held).await?;
        if held.live().is_some_and(|r| r.tombstone) {
            return Err(StorageError::Stale("the session was deleted".into()));
        }
        let mut dirs = tokio::fs::DirBuilder::new();
        dirs.recursive(true);
        #[cfg(unix)]
        dirs.mode(0o700);
        dirs.create(&dir)
            .await
            .map_err(|e| io_error("failed to create the tool-output directory", e))?;
        self.sweep_uncommitted(&dir).await;

        let mut random = [0u8; 16];
        OsRng.fill_bytes(&mut random);
        let handle = OffloadHandle::from_random(random);
        let sha256 = hex::encode(Sha256::digest(request.body.as_bytes()));
        let receipt = OffloadReceipt::new(&handle, id, &request, sha256);
        let receipt_json = serde_json::to_vec(&receipt)
            .map_err(|e| StorageError::SerializationError(e.to_string()))?;

        #[cfg(test)]
        if session_authority::fault::hit(held.root(), "tool_output_before_body").await {
            return Err(StorageError::Indeterminate(
                "injected stop before the body".into(),
            ));
        }
        let body_path = object(&dir, &handle, "body");
        let receipt_path = object(&dir, &handle, "receipt");
        Self::atomic_write(
            &self.sessions_dir,
            body_path.clone(),
            request.body.as_bytes().to_vec(),
        )
        .await
        .map_err(|e| write_error("tool output", e))?;
        #[cfg(test)]
        if session_authority::fault::hit(held.root(), "tool_output_before_receipt").await {
            return Err(StorageError::Indeterminate(
                "injected stop before the receipt".into(),
            ));
        }
        let committed = match make_private(&body_path).await {
            Ok(()) => Self::atomic_write(&self.sessions_dir, receipt_path.clone(), receipt_json)
                .await
                .map_err(|e| write_error("tool output receipt", e)),
            Err(error) => Err(error),
        };
        let committed = match committed {
            Ok(()) => make_private(&receipt_path).await,
            Err(error) => Err(error),
        };
        if let Err(error) = committed {
            // The receipt is the commit point: with it gone nothing refers to the body.
            let _ = tokio::fs::remove_file(&receipt_path).await;
            let _ = tokio::fs::remove_file(&body_path).await;
            return Err(error);
        }
        Ok(Some(handle))
    }

    /// Remove what a writer that stopped mid-commit left. Called only while the session
    /// authority is held, so nothing here can belong to a live writer.
    async fn sweep_uncommitted(&self, dir: &Path) {
        let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let uncommitted = match name.rsplit_once('.') {
                Some((_, "tmp")) => true,
                Some((stem, "body" | "revoked")) => {
                    !tokio::fs::try_exists(dir.join(format!("{stem}.receipt")))
                        .await
                        .unwrap_or(true)
                }
                _ => false,
            };
            if uncommitted && let Err(e) = tokio::fs::remove_file(entry.path()).await {
                tracing::warn!("tool-output sweep could not remove {name}: {e}");
            }
        }
    }

    /// The receipt of `reference` if, and only if, the calling session may read it now.
    pub(super) async fn offloaded_receipt(
        &self,
        id: &str,
        reference: &str,
    ) -> Result<OffloadReceipt, OffloadReadError> {
        let handle = OffloadHandle::parse(reference).ok_or(OffloadReadError::Denied)?;
        let dir = self.offload_dir(id).ok_or(OffloadReadError::Denied)?;
        // Anything but a definite "not revoked" denies.
        if !matches!(
            tokio::fs::try_exists(object(&dir, &handle, "revoked")).await,
            Ok(false)
        ) {
            return Err(OffloadReadError::Denied);
        }
        let bytes = read_object(&object(&dir, &handle, "receipt"), MAX_RECEIPT_BYTES)
            .await
            .map_err(|e| match e {
                ObjectError::Missing => OffloadReadError::Denied,
                ObjectError::Unreadable => OffloadReadError::Io,
                ObjectError::TooLarge => OffloadReadError::Integrity,
            })?;
        let receipt: OffloadReceipt =
            serde_json::from_slice(&bytes).map_err(|_| OffloadReadError::Integrity)?;
        if !receipt.supported() || receipt.handle != handle.as_str() || receipt.session_id != id {
            return Err(OffloadReadError::Denied);
        }
        Ok(receipt)
    }

    /// One bounded page. The whole body is verified against the receipt on every call, so a
    /// later page after tampering returns nothing, never a partial result.
    pub(super) async fn read_offloaded_page(
        &self,
        id: &str,
        reference: &str,
        offset: u64,
        max_bytes: usize,
    ) -> Result<OffloadPage, OffloadReadError> {
        let receipt = self.offloaded_receipt(id, reference).await?;
        let handle = OffloadHandle::parse(&receipt.handle).ok_or(OffloadReadError::Integrity)?;
        let dir = self.offload_dir(id).ok_or(OffloadReadError::Denied)?;
        if receipt.byte_len > OFFLOAD_BODY_MAX_BYTES {
            return Err(OffloadReadError::Integrity);
        }
        let bytes = read_object(&object(&dir, &handle, "body"), receipt.byte_len)
            .await
            .map_err(|e| match e {
                ObjectError::Unreadable => OffloadReadError::Io,
                ObjectError::Missing | ObjectError::TooLarge => OffloadReadError::Integrity,
            })?;
        if bytes.len() as u64 != receipt.byte_len
            || hex::encode(Sha256::digest(&bytes)) != receipt.sha256
        {
            return Err(OffloadReadError::Integrity);
        }
        let body = String::from_utf8(bytes).map_err(|_| OffloadReadError::Integrity)?;
        let range = page_range(&body, offset, max_bytes)?;
        Ok(OffloadPage {
            range: range.start as u64..range.end as u64,
            total_len: receipt.byte_len,
            text: body[range].to_owned(),
            is_error: receipt.is_error,
            tainted: receipt.tainted,
            sha256: receipt.sha256,
        })
    }

    /// Stop `handles` of this session authorizing reads. Run before a cut that discards their
    /// calls can become visible; a handle with no receipt here is not this session's and is
    /// left alone.
    pub(super) async fn revoke_tool_outputs(
        &self,
        id: &str,
        handles: &[OffloadHandle],
    ) -> Result<(), StorageError> {
        let Some(dir) = self.offload_dir(id).filter(|_| !handles.is_empty()) else {
            return Ok(());
        };
        for handle in handles {
            if !tokio::fs::try_exists(object(&dir, handle, "receipt"))
                .await
                .unwrap_or(true)
            {
                continue;
            }
            match tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(object(&dir, handle, "revoked"))
                .await
            {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(io_error("failed to revoke a discarded tool output", e)),
            }
        }
        Ok(())
    }

    /// Give `handles` back after a refusal that proves the cut changed nothing.
    pub(super) async fn restore_tool_outputs(&self, id: &str, handles: &[OffloadHandle]) {
        let Some(dir) = self.offload_dir(id) else {
            return;
        };
        for handle in handles {
            if let Err(e) = tokio::fs::remove_file(object(&dir, handle, "revoked")).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!("could not restore a tool-output reference: {e}");
            }
        }
    }

    /// Reclaim the bodies of discarded calls. Reachability here is the accepted history of
    /// this session: no other retained view holds a reference, so nothing else keeps them.
    pub(super) async fn reclaim_tool_outputs(&self, id: &str, handles: &[OffloadHandle]) {
        let Some(dir) = self.offload_dir(id) else {
            return;
        };
        for handle in handles {
            for extension in ["receipt", "body", "revoked"] {
                if let Err(e) = tokio::fs::remove_file(object(&dir, handle, extension)).await
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::warn!("could not reclaim a discarded tool output ({extension}): {e}");
                }
            }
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
    use tempfile::TempDir;

    const LIMIT: usize = 256;

    fn store(dir: &TempDir) -> FileSystemStorage {
        FileSystemStorage::new(dir.path().join("sessions"))
            .with_tool_output_offload(LIMIT)
            .unwrap()
    }

    /// Create the session (a user row) or append one assistant row per result to it.
    async fn session(store: &FileSystemStorage, id: &str, results: &[&str]) {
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
                    id: format!("call-{n}"),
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
                    provider_id: None,
                }],
                ..Default::default()
            });
        }
        store.save_conversation(&conv).await.unwrap();
    }

    fn request<'a>(body: &'a str, tool: &'a str, is_error: bool) -> OffloadRequest<'a> {
        OffloadRequest {
            tool_use_id: "call-0",
            tool_name: tool,
            is_error,
            body,
        }
    }

    fn body(len: usize) -> String {
        "aé€😀 line\n".chars().cycle().take(len).collect()
    }

    async fn reconstruct(store: &FileSystemStorage, id: &str, handle: &OffloadHandle) -> String {
        let mut text = String::new();
        let mut offset = 0;
        loop {
            let page = store
                .read_offloaded_tool_output(id, handle.as_str(), offset, 700)
                .await
                .unwrap();
            text.push_str(&page.text);
            offset = page.range.end;
            if offset == page.total_len {
                return text;
            }
        }
    }

    #[tokio::test]
    async fn pages_reconstruct_the_original_after_a_restart_with_status_and_trust_kept() {
        let dir = TempDir::new().unwrap();
        let writer = store(&dir);
        session(&writer, "s1", &[]).await;
        let original = body(5000);
        let handle = writer
            .offload_tool_output("s1", request(&original, "a2a__peer__skill", false))
            .await
            .unwrap()
            .unwrap();
        let failed = writer
            .offload_tool_output("s1", request(&original, "Bash", true))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(handle, failed, "repeated bodies never alias");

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
        assert!(reopened.tool_output_tainted("s1", handle.as_str()).await);
        assert!(!reopened.tool_output_tainted("s1", failed.as_str()).await);
    }

    #[tokio::test]
    async fn another_session_a_forged_or_a_malformed_reference_reads_nothing() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        session(&store, "s2", &[]).await;
        let original = body(2000);
        let handle = store
            .offload_tool_output("s1", request(&original, "Read", false))
            .await
            .unwrap()
            .unwrap();
        assert!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await
                .is_ok()
        );

        let forged = format!("tout1-{}", "0".repeat(32));
        let path = dir.path().join("sessions/s1/tool-output");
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
        // A receipt copied under another session still names its own session.
        let copy = dir.path().join("sessions/s2/tool-output");
        std::fs::create_dir_all(&copy).unwrap();
        for ext in ["body", "receipt"] {
            let name = format!("{}.{ext}", handle.as_str());
            std::fs::copy(path.join(&name), copy.join(&name)).unwrap();
        }
        assert_eq!(
            store
                .read_offloaded_tool_output("s2", handle.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied)
        );
    }

    #[tokio::test]
    async fn a_corrupt_body_or_receipt_returns_no_bytes_on_any_page() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let original = body(3000);
        let handle = store
            .offload_tool_output("s1", request(&original, "Read", false))
            .await
            .unwrap()
            .unwrap();
        assert!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 100)
                .await
                .is_ok()
        );
        let objects = dir.path().join("sessions/s1/tool-output");
        let body_file = objects.join(format!("{}.body", handle.as_str()));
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
        let receipt_file = objects.join(format!("{}.receipt", handle.as_str()));
        std::fs::write(&receipt_file, b"{").unwrap();
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 100)
                .await,
            Err(OffloadReadError::Integrity)
        );
    }

    #[tokio::test]
    async fn a_failure_before_the_receipt_commits_leaves_no_usable_reference_and_is_swept() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let sessions = dir.path().join("sessions");
        let objects = sessions.join("s1/tool-output");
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
        let names = |d: &Path| {
            let mut n: Vec<_> = std::fs::read_dir(d)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            n.sort();
            n
        };
        let orphan = names(&objects);
        assert_eq!(orphan.len(), 1, "{orphan:?}");
        assert!(orphan[0].ends_with(".body"));
        let handle = OffloadHandle::parse(orphan[0].trim_end_matches(".body")).unwrap();
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", handle.as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied),
            "a body without a receipt is not a reference"
        );

        let issued = store
            .offload_tool_output("s1", request(&original, "Read", false))
            .await
            .unwrap()
            .unwrap();
        let after = names(&objects);
        assert_eq!(
            after,
            [
                format!("{}.body", issued.as_str()),
                format!("{}.receipt", issued.as_str())
            ],
            "the next write swept the orphan"
        );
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
        assert!(
            FileSystemStorage::new(dir.path().join("x"))
                .with_tool_output_offload(1)
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_cut_revokes_what_it_discards_only_and_deleting_the_session_reclaims_all() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let original = body(2000);
        let mut handles = Vec::new();
        for _ in 0..2 {
            handles.push(
                store
                    .offload_tool_output("s1", request(&original, "Read", false))
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        let marked: Vec<String> = handles
            .iter()
            .map(|h| format!("[{}]", h.as_str()))
            .collect();
        session(&store, "s1", &[&marked[0], &marked[1]]).await;
        let objects = dir.path().join("sessions/s1/tool-output");
        let exists =
            |h: &OffloadHandle, ext: &str| objects.join(format!("{}.{ext}", h.as_str())).exists();

        // Keep the user row and the first call; the second call is discarded.
        store.truncate_conversation("s1", 1).await.unwrap();
        assert!(
            store
                .read_offloaded_tool_output("s1", handles[0].as_str(), 0, 10)
                .await
                .is_ok()
        );
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", handles[1].as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied),
            "possession of the reference no longer reads the discarded call"
        );
        assert!(!exists(&handles[1], "body") && !exists(&handles[1], "receipt"));
        assert!(exists(&handles[0], "body"));

        store.delete_conversation("s1").await.unwrap();
        assert!(!objects.exists());
        assert_eq!(
            store
                .read_offloaded_tool_output("s1", handles[0].as_str(), 0, 10)
                .await,
            Err(OffloadReadError::Denied)
        );
    }

    #[tokio::test]
    async fn a_session_moved_under_the_same_id_keeps_its_references() {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        session(&store, "s1", &[]).await;
        let original = body(4000);
        let handle = store
            .offload_tool_output("s1", request(&original, "Read", false))
            .await
            .unwrap()
            .unwrap();
        let moved = TempDir::new().unwrap();
        let from = dir.path().join("sessions/s1/tool-output");
        let to = moved.path().join("sessions/s1/tool-output");
        std::fs::create_dir_all(&to).unwrap();
        for entry in std::fs::read_dir(&from).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
        let elsewhere = self::store(&moved);
        assert_eq!(reconstruct(&elsewhere, "s1", &handle).await, original);
    }
}
