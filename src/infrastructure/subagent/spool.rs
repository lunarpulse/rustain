//! Subagent spool — append-only file storage with 8 KB in-memory ring tail.
//!
//! Spool files are NOT cleaned up across restarts (deferred to a follow-up story).
//!
//! Output of an owned background child (a reserved id, see `protected_ids`) is
//! kept in its own directory, so a legacy foreground lookup of any name never
//! reaches it and an owned id never reaches a foreground file.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::io::AsyncWriteExt;

use crate::domain::models::{AgentId, NodeState, SubagentError};
use crate::infrastructure::subagent::protected_ids::ProtectedNamespace;

/// Directory that holds only protected output, beside the spool and not inside it: the
/// sandbox denies it to tool commands, and a denied path carves out every directory on the way
/// to it, so it must not lie in the ordinary spool, which grows with every task ever run.
pub const PROTECTED_DIR: &str = "owned-spool";

const RING_CAP: usize = 8192;

/// In-memory ring buffer capped at 8 KB.
struct RingBuffer8K {
    buf: VecDeque<u8>,
}

impl RingBuffer8K {
    fn new() -> Self {
        Self {
            buf: VecDeque::new(),
        }
    }

    fn append(&mut self, chunk: &[u8]) {
        self.buf.extend(chunk);
        while self.buf.len() > RING_CAP {
            self.buf.pop_front();
        }
    }

    fn snapshot(&self) -> Vec<u8> {
        self.buf.iter().copied().collect()
    }
}

pub struct SubagentSpool {
    spool_dir: PathBuf,
    protected_dir: PathBuf,
    tails: tokio::sync::RwLock<HashMap<String, RingBuffer8K>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpoolMeta {
    pub status: NodeState,
    pub tokens_in: u32,
    pub tokens_out: u32,
    pub started_at: i64, // epoch millis
    pub ended_at: Option<i64>,
    pub subagent_type: String,
    pub agent_id: String,
}

impl SubagentSpool {
    pub async fn new(spool_dir: PathBuf) -> Result<Self, std::io::Error> {
        fs::create_dir_all(&spool_dir).await?;
        Ok(Self {
            protected_dir: spool_dir.with_file_name(PROTECTED_DIR),
            spool_dir,
            tails: tokio::sync::RwLock::new(HashMap::new()),
        })
    }

    /// The directory a task's files live in: reserved ids only ever map to the
    /// protected directory, every other id to the ordinary one.
    fn dir_for(&self, task_id: &str) -> &std::path::Path {
        if ProtectedNamespace::is_reserved(task_id) {
            &self.protected_dir
        } else {
            &self.spool_dir
        }
    }

    /// Create the protected directory (owner-only) the first time protected
    /// output is written.
    async fn ensure_dir_for(&self, task_id: &str) -> Result<(), std::io::Error> {
        if !ProtectedNamespace::is_reserved(task_id) {
            return Ok(());
        }
        fs::create_dir_all(&self.protected_dir).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.protected_dir, std::fs::Permissions::from_mode(0o700))
                .await?;
        }
        Ok(())
    }

    /// Append a chunk to the spool file and update the 8 KB ring buffer tail.
    pub async fn append(&self, task_id: &str, chunk: &[u8]) -> Result<(), std::io::Error> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.ensure_dir_for(task_id).await?;

        // Update in-memory ring buffer
        {
            let mut guard = self.tails.write().await;
            let buf = guard
                .entry(task_id.to_string())
                .or_insert_with(RingBuffer8K::new);
            buf.append(chunk);
        }

        // Append to disk
        let path = self.dir_for(task_id).join(format!("{}.out", task_id));
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&path)
                .await?
        };
        #[cfg(not(unix))]
        let mut file = {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .await?
        };
        file.write_all(chunk).await?;
        file.sync_data().await?;
        Ok(())
    }

    /// Atomically write the JSON meta sidecar (write-temp + rename pattern).
    pub async fn write_meta(&self, task_id: &str, meta: &SpoolMeta) -> Result<(), std::io::Error> {
        self.ensure_dir_for(task_id).await?;
        let dir = self.dir_for(task_id);
        let path = dir.join(format!("{}.meta", task_id));
        let tmp = dir.join(format!(".{}.meta.tmp", task_id));
        let json = serde_json::to_vec(meta)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            use std::io::Write;
            f.write_all(&json)?;
            f.sync_all()?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, &json)?;
        }
        fs::rename(&tmp, &path).await?;
        Ok(())
    }

    /// Snapshot of the 8 KB in-memory tail for the LLM's bounded ToolResult.
    pub async fn tail(&self, task_id: &str) -> Vec<u8> {
        let guard = self.tails.read().await;
        guard.get(task_id).map(|b| b.snapshot()).unwrap_or_default()
    }

    pub async fn read_tail(
        &self,
        task_id: &str,
        max_bytes: usize,
    ) -> Result<String, std::io::Error> {
        if max_bytes == 0 {
            return Ok(String::new());
        }
        let data = self.tail(task_id).await;
        let data = if data.len() > max_bytes {
            data[data.len() - max_bytes..].to_vec()
        } else {
            data
        };
        Ok(String::from_utf8_lossy(&data).into_owned())
    }

    /// The last `max_bytes` of the spool file read directly from disk (never from the
    /// in-memory ring, which a restart empties), as UTF-8 text, with the file's total
    /// size. A cut that lands inside a character drops that character's remaining
    /// bytes, so the text starts on a boundary.
    pub async fn read_file_tail(
        &self,
        task_id: &str,
        max_bytes: usize,
    ) -> Result<(String, u64), std::io::Error> {
        let path = self.dir_for(task_id).join(format!("{}.out", task_id));
        let total = fs::metadata(&path).await?.len();
        let start = total.saturating_sub(max_bytes as u64);
        let bytes = self.pread(task_id, start, max_bytes).await?;
        let skip = if start == 0 {
            0
        } else {
            bytes
                .iter()
                .take(3)
                .take_while(|byte| *byte & 0xC0 == 0x80)
                .count()
        };
        Ok((String::from_utf8_lossy(&bytes[skip..]).into_owned(), total))
    }

    pub async fn read_full(&self, task_id: &str) -> Result<String, std::io::Error> {
        let path = self.dir_for(task_id).join(format!("{}.out", task_id));
        match fs::metadata(&path).await {
            Ok(meta) if meta.len() > 16 * 1024 * 1024 => {
                // Cap at 16 MB to prevent OOM on massive spool files
                tracing::warn!(
                    "Spool file {} exceeds 16 MB cap, returning head only",
                    path.display()
                );
                let mut file = fs::File::open(&path).await?;
                let mut buf = Vec::with_capacity(16 * 1024 * 1024);
                use tokio::io::AsyncReadExt;
                let _ = file.read_to_end(&mut buf).await?;
                Ok(String::from_utf8_lossy(&buf).into_owned())
            }
            _ => match fs::read_to_string(&path).await {
                Ok(s) => Ok(s),
                Err(e) => Err(e),
            },
        }
    }

    /// Resolve the durable spool id for a recovered node through its metadata.
    pub async fn task_id_for_agent(
        &self,
        agent_id: &AgentId,
    ) -> Result<Option<String>, std::io::Error> {
        let mut entries = fs::read_dir(&self.spool_dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("meta") {
                continue;
            }
            let bytes = fs::read(&path).await?;
            let meta: SpoolMeta = match serde_json::from_slice(&bytes) {
                Ok(meta) => meta,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "Skipping malformed spool metadata");
                    continue;
                }
            };
            if meta.agent_id == agent_id.as_str() {
                return Ok(path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .map(str::to_owned));
            }
        }
        Ok(None)
    }

    /// Byte-range read from disk.
    /// Unix: `std::os::unix::fs::FileExt::read_at`. Windows: `std::os::windows::fs::FileExt::seek_read`.
    /// Per NFR33, Windows is P2 — implement Unix only in v0, gate the Windows arm behind
    /// `#[cfg(windows)]` returning `Err(io::ErrorKind::Unsupported)` with a clear message.
    pub async fn pread(
        &self,
        task_id: &str,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, std::io::Error> {
        let path = self.dir_for(task_id).join(format!("{}.out", task_id));
        let result = tokio::task::spawn_blocking(move || {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileExt;
                let file = std::fs::File::open(&path)?;
                let mut buf = vec![0u8; len];
                let n = file.read_at(&mut buf, offset)?;
                buf.truncate(n);
                Ok(buf)
            }
            #[cfg(not(unix))]
            {
                let _ = (offset, len);
                Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "pread not implemented for this platform",
                ))
            }
        })
        .await
        .map_err(|e| std::io::Error::other(e))?;
        result
    }
}

#[async_trait::async_trait]
impl crate::domain::ports::OutputTail for SubagentSpool {
    async fn read_tail(&self, task_id: &str, max_bytes: usize) -> Result<String, std::io::Error> {
        SubagentSpool::read_tail(self, task_id, max_bytes).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(agent: &AgentId) -> SpoolMeta {
        SpoolMeta {
            status: NodeState::Completed,
            tokens_in: 0,
            tokens_out: 0,
            started_at: 0,
            ended_at: None,
            subagent_type: "worker".into(),
            agent_id: agent.as_str().to_owned(),
        }
    }

    #[tokio::test]
    async fn protected_output_is_kept_in_its_own_directory() {
        let dir = tempfile::tempdir().unwrap();
        let spool = SubagentSpool::new(dir.path().join("spool")).await.unwrap();
        let namespace = ProtectedNamespace::fresh();
        let id = namespace.spool_id();
        spool.append(id, b"secret").await.unwrap();
        spool.append("plain", b"open").await.unwrap();

        assert!(
            dir.path()
                .join(PROTECTED_DIR)
                .join(format!("{id}.out"))
                .exists()
        );
        assert!(!dir.path().join(format!("spool/{id}.out")).exists());
        assert!(dir.path().join("spool/plain.out").exists());
        assert_eq!(spool.read_full(id).await.unwrap(), "secret");
        assert_eq!(spool.pread(id, 1, 3).await.unwrap(), b"ecr");
        assert_eq!(spool.read_tail(id, 3).await.unwrap(), "ret");
    }

    #[tokio::test]
    async fn the_file_tail_is_bounded_read_from_disk_and_starts_on_a_character() {
        let dir = tempfile::tempdir().unwrap();
        let spool = SubagentSpool::new(dir.path().to_path_buf()).await.unwrap();
        // 30000 bytes of a 3-byte character: the 8192-byte cut falls one byte into one.
        spool
            .append("long", "€".repeat(10_000).as_bytes())
            .await
            .unwrap();
        spool.append("short", b"hello").await.unwrap();

        let (text, total) = spool.read_file_tail("long", 8192).await.unwrap();
        assert_eq!((total, text), (30_000, "€".repeat(2_730)));
        let (text, total) = spool.read_file_tail("short", 8192).await.unwrap();
        assert_eq!((total, text.as_str()), (5, "hello"));
        // A fresh spool over the same directory (a restart) reads the same bytes.
        let reopened = SubagentSpool::new(dir.path().to_path_buf()).await.unwrap();
        assert_eq!(reopened.read_file_tail("short", 3).await.unwrap().0, "llo");
        let missing = spool.read_file_tail("none", 8192).await.unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn a_protected_sidecar_is_never_found_by_the_ordinary_recovery_scan() {
        let dir = tempfile::tempdir().unwrap();
        // The protected sidecar is a sibling of the spool directory, so the spool lives one
        // level down: a temp directory's own root would put the sidecar in its parent.
        let spool = SubagentSpool::new(dir.path().join("spool")).await.unwrap();
        let namespace = ProtectedNamespace::fresh();
        let (owned, ordinary) = (AgentId::new(), AgentId::new());
        spool
            .write_meta(namespace.spool_id(), &meta(&owned))
            .await
            .unwrap();
        spool.write_meta("plain", &meta(&ordinary)).await.unwrap();

        assert_eq!(spool.task_id_for_agent(&owned).await.unwrap(), None);
        assert_eq!(
            spool.task_id_for_agent(&ordinary).await.unwrap().as_deref(),
            Some("plain")
        );
    }
}
