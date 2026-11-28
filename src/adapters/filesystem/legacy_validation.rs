//! Read-only validation of the private, byte-verified legacy import stage.
//!
//! This code never opens an authority or invokes recovery: imported instructions are
//! untrusted data. The staging owner must keep the tree private and immutable while
//! validation runs, and must separately verify its copies against the pinned source.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail, ensure};
use base64::Engine as _;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use super::{CheckpointLog, PersistedConversation, SessionMeta, content_hash, session_authority};
use crate::domain::models::transaction::{RewindTxn, RewindTxnPhase};

// Bound both individual allocations and traversal work. The importer also bounds its copy.
const MAX_JSON: u64 = 96 * 1024 * 1024;
const MAX_IMAGE: u64 = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 1_000_000;

#[derive(Default)]
struct Session {
    flat: Option<PathBuf>,
    flat_meta: Option<PathBuf>,
    directory: Option<PathBuf>,
    record: Option<PathBuf>,
    sequence: Option<PathBuf>,
    lock: bool,
}

struct Provenance {
    fork_source: Option<crate::domain::models::conversation::ForkSource>,
    checkpoints: BTreeMap<u64, usize>,
}

struct SnapshotClaim {
    session: String,
    origin: String,
    checkpoint: u64,
    name: String,
    path: PathBuf,
}

fn entries(dir: &Path, budget: &mut usize) -> Result<Vec<(String, PathBuf, bool)>> {
    let mut result = Vec::new();
    for entry in fs::read_dir(dir).map_err(|_| anyhow::anyhow!("cannot read staged directory"))? {
        let entry = entry.map_err(|_| anyhow::anyhow!("cannot read staged entry"))?;
        *budget = budget
            .checked_sub(1)
            .ok_or_else(|| anyhow::anyhow!("staged entry limit exceeded"))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid staged name"))?;
        let ty = entry
            .file_type()
            .map_err(|_| anyhow::anyhow!("cannot inspect staged entry"))?;
        ensure!(ty.is_file() || ty.is_dir(), "invalid staged entry type");
        result.push((name, entry.path(), ty.is_dir()));
    }
    Ok(result)
}

fn read_bytes(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let metadata =
        fs::symlink_metadata(path).map_err(|_| anyhow::anyhow!("cannot inspect staged file"))?;
    ensure!(
        metadata.file_type().is_file() && metadata.len() <= limit,
        "invalid staged file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(metadata.nlink() == 1, "linked staged file");
    }
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(|_| anyhow::anyhow!("cannot open staged file"))?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| anyhow::anyhow!("cannot read staged file"))?;
    ensure!(bytes.len() as u64 <= limit, "staged file too large");
    Ok(bytes)
}

fn json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    serde_json::from_slice(&read_bytes(path, MAX_JSON)?)
        .map_err(|_| anyhow::anyhow!("invalid staged JSON"))
}

fn safe_id(id: &str) -> Result<()> {
    crate::infrastructure::utils::sanitize_id(id)
        .map_err(|_| anyhow::anyhow!("invalid staged session ID"))?;
    Ok(())
}

fn normal_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}
/// Check the current workspace objects as well as the recorded lexical path.
/// This is an observation, not a race-free filesystem capability.
pub(super) fn validate_snapshot_target(workspace: &Path, target: &Path) -> Result<()> {
    ensure!(
        normal_absolute(workspace)
            && normal_absolute(target)
            && target.starts_with(workspace)
            && target != workspace,
        "snapshot target outside workspace"
    );
    let canonical = fs::canonicalize(workspace)
        .map_err(|e| anyhow::anyhow!("cannot resolve snapshot workspace: {e}"))?;
    ensure!(canonical == workspace, "ambiguous snapshot workspace");
    let relative = target.strip_prefix(workspace)?;
    let mut current = workspace.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if components.peek().is_some() {
                    ensure!(metadata.file_type().is_dir(), "invalid snapshot parent");
                } else {
                    ensure!(
                        metadata.file_type().is_file(),
                        "invalid snapshot target type"
                    );
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && components.peek().is_none() => {}
            Err(e) => bail!("cannot inspect snapshot target ancestry: {e}"),
        }
    }
    Ok(())
}

fn sha256(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}
fn hash_string(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// Validate an unpublished, private staged sessions tree without modifying it.
///
/// `workspace` is the original canonical workspace, not the external store path.
/// Any uncertain transition is refused rather than replayed or silently discarded.
pub(crate) fn validate_legacy_staging(sessions: &Path, workspace: &Path) -> Result<()> {
    ensure!(normal_absolute(workspace), "invalid workspace identity");
    let root = fs::symlink_metadata(sessions)
        .map_err(|_| anyhow::anyhow!("cannot inspect staged root"))?;
    ensure!(root.file_type().is_dir(), "invalid staged root");
    let mut budget = MAX_ENTRIES;
    let mut all = BTreeMap::<String, Session>::new();
    for (name, path, is_dir) in entries(sessions, &mut budget)? {
        if name == session_authority::AUTHORITY_DIR {
            ensure!(is_dir, "invalid authority directory");
            for (name, path, is_dir) in entries(&path, &mut budget)? {
                ensure!(!is_dir, "invalid authority entry");
                let (id, kind) = if let Some(id) = name.strip_suffix(".auth.json") {
                    (id, 0)
                } else if let Some(id) = name.strip_suffix(".seq") {
                    (id, 1)
                } else if let Some(id) = name.strip_suffix(".lock") {
                    (id, 2)
                } else {
                    bail!("unrecognized authority entry")
                };
                safe_id(id)?;
                let session = all.entry(id.to_owned()).or_default();
                match kind {
                    0 => session.record = Some(path),
                    1 => session.sequence = Some(path),
                    _ => {
                        read_bytes(&path, 0)?;
                        session.lock = true;
                    }
                }
            }
        } else if is_dir {
            safe_id(&name)?;
            all.entry(name).or_default().directory = Some(path);
        } else {
            let (id, sidecar) = if let Some(id) = name.strip_suffix(".meta.json") {
                (id, false)
            } else if let Some(id) = name.strip_suffix(".session.json") {
                (id, true)
            } else {
                bail!("unrecognized staged session entry")
            };
            safe_id(id)?;
            let session = all.entry(id.to_owned()).or_default();
            if sidecar {
                session.flat_meta = Some(path);
            } else {
                session.flat = Some(path);
            }
        }
    }
    let mut provenance = BTreeMap::new();
    let mut claims = Vec::new();
    for (id, session) in all {
        let data = validate_session(&id, session, workspace, &mut budget, &mut claims)
            .map_err(|e| anyhow::anyhow!("session {id}: {e:#}"))?;
        if let Some(data) = data {
            provenance.insert(id, data);
        }
    }
    validate_lineage(&provenance, &claims, &mut budget)?;
    Ok(())
}

fn validate_session(
    id: &str,
    session: Session,
    workspace: &Path,
    budget: &mut usize,
    claims: &mut Vec<SnapshotClaim>,
) -> Result<Option<Provenance>> {
    let mut conversation_path = None;
    let mut directory_meta = None;
    let mut checkpoints = None;
    let mut snapshots = None;
    let mut images = None;
    let mut journal = None;
    if let Some(dir) = &session.directory {
        for (name, path, is_dir) in entries(dir, budget)? {
            match (name.as_str(), is_dir) {
                ("conversation.json", false) => conversation_path = Some(path),
                ("meta.json", false) => directory_meta = Some(path),
                ("checkpoints.json", false) => checkpoints = Some(path),
                ("rewind_txn.json", false) => journal = Some(path),
                ("images", true) => images = Some(path),
                ("snapshots", true) => snapshots = Some(path),
                _ => bail!("unrecognized session artifact"),
            }
        }
    }
    // Both transcripts are only accepted when their serialized bytes agree exactly.
    if let (Some(flat), Some(dir)) = (&session.flat, &conversation_path) {
        ensure!(
            read_bytes(flat, MAX_JSON)? == read_bytes(dir, MAX_JSON)?,
            "conflicting transcript layouts"
        );
    }
    ensure!(
        conversation_path.is_none() || session.flat_meta.is_none() || directory_meta.is_some(),
        "directory transcript has flat-only metadata; stage must preserve the metadata in the directory layout"
    );
    if let (Some(flat), Some(dir)) = (&session.flat_meta, &directory_meta) {
        ensure!(
            read_bytes(flat, MAX_JSON)? == read_bytes(dir, MAX_JSON)?,
            "conflicting metadata layouts"
        );
    }
    let transcript = conversation_path.as_ref().or(session.flat.as_ref());
    let conversation: Option<PersistedConversation> = transcript.map(|p| json(p)).transpose()?;
    if let Some(conv) = &conversation {
        ensure!(conv.id == id, "transcript identity mismatch");
    }
    ensure!(
        conversation.is_some()
            || (session.flat_meta.is_none()
                && directory_meta.is_none()
                && checkpoints.is_none()
                && images.is_none()
                && snapshots.is_none()
                && journal.is_none()),
        "orphaned session artifacts"
    );
    for meta in [session.flat_meta.as_ref(), directory_meta.as_ref()]
        .into_iter()
        .flatten()
    {
        let _: SessionMeta = json(meta)?;
    }

    let sequence = session
        .sequence
        .as_ref()
        .map(|p| read_bytes(p, 8))
        .transpose()?;
    let highwater = match sequence {
        Some(bytes) => {
            let cell: [u8; 8] = bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid sequence cell"))?;
            Some(u64::from_ne_bytes(cell))
        }
        None => None,
    };
    ensure!(highwater != Some(u64::MAX), "sequence highwater exhausted");
    ensure!(
        highwater.is_none() || session.lock,
        "authority lock missing"
    );
    let record: Option<session_authority::Record> =
        session.record.as_ref().map(|p| json(p)).transpose()?;
    if let Some(record) = &record {
        ensure!(session.lock, "authority lock missing");
        ensure!(
            record.prepared.is_none() && record.pending.is_empty(),
            "unsettled authority transition; restore a known-good backup or use trusted recovery"
        );
        ensure!(
            !record.epoch.is_empty()
                && record.version > 0
                && record.version < u64::MAX
                && record.run_start < record.version,
            "invalid authority version"
        );
        safe_id(&record.epoch)?;
        if let Some(writer) = &record.last_writer {
            safe_id(&writer.lineage)?;
            ensure!(writer.op > 0, "invalid writer operation");
        }
        ensure!(
            record.tombstone || record.accepted_seq.is_some(),
            "live authority sequence missing"
        );
        if let Some(accepted) = record.accepted_seq {
            ensure!(
                accepted > 0 && highwater.is_some_and(|n| n >= accepted),
                "invalid sequence highwater"
            );
        }
        ensure!(
            record.tombstone != conversation.is_some(),
            "authority and transcript disagree"
        );
    }
    if let Some(path) = journal {
        let txn: RewindTxn = json(&path)?;
        ensure!(
            txn.conversation_id == id && txn.phase == RewindTxnPhase::Committed,
            "unsettled rewind journal; restore a known-good backup or use trusted recovery"
        );
        if let Some(binding) = txn.bound {
            let rec = record
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("unbound rewind authority"))?;
            ensure!(
                binding.epoch == rec.epoch && binding.version <= rec.version && binding.version > 0,
                "rewind authority mismatch"
            );
        }
    }
    let mut checkpoint_ids = BTreeSet::new();
    let mut checkpoint_positions = BTreeMap::new();
    if let Some(path) = checkpoints {
        let log: CheckpointLog = json(&path)?;
        let mut last = None;
        for cp in log.entries {
            ensure!(
                cp.id.0 > 0 && last.is_none_or(|n| cp.id.0 > n),
                "invalid checkpoint order"
            );
            if let Some(conv) = &conversation {
                ensure!(
                    (conv.messages.is_empty() && cp.message_index == 0)
                        || cp.message_index < conv.messages.len(),
                    "checkpoint message index out of range"
                );
            }
            last = Some(cp.id.0);
            checkpoint_ids.insert(cp.id.0);
            checkpoint_positions.insert(cp.id.0, cp.message_index);
        }
    }
    if let Some(dir) = images {
        let mut found = BTreeMap::new();
        for (name, path, is_dir) in entries(&dir, budget)? {
            ensure!(!is_dir, "invalid image entry");
            let (hash, ext) = name
                .split_once('.')
                .ok_or_else(|| anyhow::anyhow!("invalid image name"))?;
            ensure!(
                hash.len() == 16
                    && hash
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    && matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "webp" | "bin"),
                "invalid image name"
            );
            let bytes = read_bytes(&path, MAX_IMAGE)?;
            ensure!(content_hash(&bytes) == hash, "image digest mismatch");
            found.insert(name, bytes.len());
        }
        if let Some(conv) = &conversation {
            for image in conv.messages.iter().flat_map(|m| &m.images) {
                ensure!(
                    found.get(&image.file_name) == Some(&image.original_size),
                    "missing or inconsistent image"
                );
                let extension = image
                    .file_name
                    .rsplit_once('.')
                    .map(|(_, ext)| ext)
                    .unwrap_or("");
                let expected = super::normalize_extension(&image.media_type);
                ensure!(
                    extension == expected || (extension == "jpeg" && expected == "jpg"),
                    "image media type mismatch"
                );
            }
        }
    } else if conversation
        .as_ref()
        .is_some_and(|c| c.messages.iter().any(|m| !m.images.is_empty()))
    {
        bail!("missing image directory");
    }
    if let Some(dir) = snapshots {
        for (name, path, is_dir) in entries(&dir, budget)? {
            ensure!(!is_dir, "invalid snapshot entry");
            let (origin, checkpoint) = validate_snapshot(&name, &path, workspace, &checkpoint_ids)
                .map_err(|e| anyhow::anyhow!("snapshot {name}: {e:#}"))?;
            claims.push(SnapshotClaim {
                session: id.to_owned(),
                origin,
                checkpoint,
                name,
                path,
            });
        }
    }
    Ok(conversation.map(|conv| Provenance {
        fork_source: conv.fork_source,
        checkpoints: checkpoint_positions,
    }))
}

// Fork copies retain their original envelope. Surviving parent edges establish
// ancestry even when retention has removed an ancestor's old checkpoint.
fn validate_lineage(
    provenance: &BTreeMap<String, Provenance>,
    claims: &[SnapshotClaim],
    budget: &mut usize,
) -> Result<()> {
    let snapshots: BTreeMap<(&str, &str), &SnapshotClaim> = claims
        .iter()
        .map(|claim| ((claim.session.as_str(), claim.name.as_str()), claim))
        .collect();
    for claim in claims {
        if claim.origin == claim.session {
            continue;
        }
        let error = || {
            anyhow::anyhow!(
                "session {} snapshot {}: cannot verify inherited origin {}",
                claim.session,
                claim.name,
                claim.origin
            )
        };
        let mut current = claim.session.as_str();
        let mut seen = BTreeSet::new();
        let position = *provenance
            .get(current)
            .and_then(|child| child.checkpoints.get(&claim.checkpoint))
            .ok_or_else(&error)?;
        loop {
            *budget = budget
                .checked_sub(1)
                .ok_or_else(|| anyhow::anyhow!("staged entry limit exceeded"))?;
            ensure!(seen.insert(current), "{}", error());
            let child = provenance.get(current).ok_or_else(&error)?;
            let fork = child.fork_source.as_ref().ok_or_else(&error)?;
            safe_id(&fork.conversation_id).map_err(|_| error())?;
            if let Some(stored) = child.checkpoints.get(&claim.checkpoint) {
                ensure!(*stored == position, "{}", error());
            }
            ensure!(position <= fork.message_index, "{}", error());
            let parent = fork.conversation_id.as_str();
            if let Some(source) = provenance.get(parent) {
                if let Some(stored) = source.checkpoints.get(&claim.checkpoint) {
                    ensure!(*stored == position, "{}", error());
                }
                if let Some(other) = snapshots.get(&(parent, claim.name.as_str())) {
                    ensure!(
                        other.origin == claim.origin
                            && read_bytes(&other.path, MAX_JSON)?
                                == read_bytes(&claim.path, MAX_JSON)?,
                        "{}",
                        error()
                    );
                }
                if parent == claim.origin {
                    break;
                }
                current = parent;
            } else {
                // The missing parent may have been independently deleted. The
                // origin's identical snapshot and checkpoint are the remaining
                // observable producer evidence.
                let source = provenance.get(&claim.origin).ok_or_else(&error)?;
                ensure!(
                    source.checkpoints.get(&claim.checkpoint) == Some(&position),
                    "{}",
                    error()
                );
                let original = snapshots
                    .get(&(claim.origin.as_str(), claim.name.as_str()))
                    .ok_or_else(&error)?;
                ensure!(
                    original.origin == claim.origin
                        && read_bytes(&original.path, MAX_JSON)?
                            == read_bytes(&claim.path, MAX_JSON)?,
                    "{}",
                    error()
                );
                break;
            }
        }
    }
    Ok(())
}

fn validate_snapshot(
    name: &str,
    path: &Path,
    workspace: &Path,
    checkpoints: &BTreeSet<u64>,
) -> Result<(String, u64)> {
    let (cp, hash) = name
        .split_once('_')
        .ok_or_else(|| anyhow::anyhow!("invalid snapshot name"))?;
    let cp: u64 = cp
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid snapshot checkpoint"))?;
    ensure!(
        cp.to_string() == name.split('_').next().unwrap_or("") && checkpoints.contains(&cp),
        "snapshot checkpoint mismatch"
    );
    let value: serde_json::Value = json(path)?;
    let version = match value.get("schema_version") {
        None => 1,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("invalid snapshot version"))?,
    };
    ensure!((1..=3).contains(&version), "unsupported snapshot version");
    ensure!(
        value.get("checkpoint_id").and_then(|v| v.as_u64()) == Some(cp),
        "snapshot checkpoint mismatch"
    );
    let origin = value
        .get("conversation_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing snapshot identity"))?;
    safe_id(origin)?;
    let target = value
        .get("path")
        .and_then(|v| v.as_str())
        .map(Path::new)
        .ok_or_else(|| anyhow::anyhow!("missing snapshot target"))?;
    validate_snapshot_target(workspace, target)?;
    ensure!(
        hash == content_hash(target.as_os_str().as_encoded_bytes())
            && value.get("path_hash").and_then(|v| v.as_str()) == Some(hash),
        "snapshot path digest mismatch"
    );
    let encoded = value
        .get("original_content_b64")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing snapshot content"))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| anyhow::anyhow!("invalid snapshot content"))?;
    ensure!(
        value.get("original_hash").and_then(|v| v.as_str()) == Some(sha256(&bytes).as_str()),
        "snapshot content digest mismatch"
    );
    let expected = value.get("expected_current_hash");
    ensure!(
        expected.is_none_or(
            |v| v.is_null() || v.as_str().is_some_and(|s| s == "absent" || hash_string(s))
        ),
        "invalid expected snapshot hash"
    );
    if version >= 3 {
        ensure!(
            expected
                .and_then(|v| v.as_str())
                .is_some_and(|s| s == "absent" || hash_string(s)),
            "unsettled snapshot mutation; restore a known-good backup or use trusted recovery"
        );
    }
    let existed = value.get("file_existed");
    if version >= 2 || existed.is_some() {
        let existed = existed
            .and_then(|v| v.as_bool())
            .ok_or_else(|| anyhow::anyhow!("invalid snapshot presence"))?;
        ensure!(
            existed || bytes.is_empty(),
            "snapshot presence contradicts content"
        );
    }
    for marker in ["mutation_pending", "rewind_in_flight"] {
        ensure!(
            value.get(marker).is_none_or(|v| v.is_null() || v == false),
            "unsettled snapshot mutation; restore a known-good backup or use trusted recovery"
        );
    }
    Ok((origin.to_owned(), cp))
}

#[cfg(test)]
mod tests {
    use super::super::FileSystemStorage;
    use super::*;
    use crate::domain::models::{ChatMessage, Conversation, MessageRole};
    use crate::domain::ports::StoragePort;
    use tempfile::tempdir;

    fn transcript(root: &Path, id: &str) {
        let bytes = serde_json::to_vec(&serde_json::json!({
            "id": id, "title": "example", "messages": [], "createdAt": 1
        }))
        .unwrap();
        fs::write(root.join(format!("{id}.meta.json")), bytes).unwrap();
    }

    fn fork_fixture(root: &Path, id: &str, parent: Option<&str>, origin: &str) {
        let dir = root.join(id);
        fs::create_dir(&dir).unwrap();
        let fork = parent.map(|parent| {
            serde_json::json!({
                "conversationId": parent, "messageIndex": 0, "checkpointId": 0
            })
        });
        let conv = serde_json::json!({
            "id": id, "title": "example", "createdAt": 1,
            "messages": [{"id":"msg1","role":"user","content":"Hello",
                "contentBlocks":[],"toolCalls":[],"createdAt":1,"tokenCount":null}],
            "forkSource": fork
        });
        fs::write(
            dir.join("conversation.json"),
            serde_json::to_vec(&conv).unwrap(),
        )
        .unwrap();
        fs::write(
            dir.join("checkpoints.json"),
            br#"{"entries":[{"id":1,"message_index":0,"created_at":1}]}"#,
        )
        .unwrap();
        let snapshots = dir.join("snapshots");
        fs::create_dir(&snapshots).unwrap();
        let target = root.join("file.txt");
        let hash = content_hash(target.as_os_str().as_encoded_bytes());
        let envelope = serde_json::json!({
            "schema_version": 3, "conversation_id": origin, "checkpoint_id": 1,
            "path": target.to_str().unwrap(), "path_hash": hash,
            "original_hash": sha256(b"content"), "original_content_b64": "Y29udGVudA==",
            "file_existed": true, "expected_current_hash": sha256(b"edited")
        });
        fs::write(
            snapshots.join(format!("1_{hash}")),
            serde_json::to_vec(&envelope).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn producer_forks_survive_independent_ancestor_retention() {
        let root = tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let storage =
            FileSystemStorage::with_workspace_root(sessions.clone(), root.path().to_path_buf())
                .with_snapshot_retention(Some(1));
        let conversation = Conversation {
            id: "origin".into(),
            title: "example".into(),
            messages: vec![ChatMessage {
                id: "message".into(),
                role: MessageRole::User,
                content: "hello".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        storage.save_conversation(&conversation).await.unwrap();
        let checkpoint = storage.create_checkpoint("origin").await.unwrap();
        let target = root.path().join("file");
        fs::write(&target, b"original").unwrap();
        storage
            .snapshot_file("origin", checkpoint, &target, b"original")
            .await
            .unwrap();
        fs::write(&target, b"edited").unwrap();
        storage
            .finalize_snapshot("origin", checkpoint, &target, b"edited")
            .await
            .unwrap();
        let origin = storage.load_conversation("origin").await.unwrap().unwrap();
        let middle = storage.fork_conversation(&origin, 0).await.unwrap();
        let middle_conversation = storage.load_conversation(&middle).await.unwrap().unwrap();
        let leaf = storage
            .fork_conversation(&middle_conversation, 0)
            .await
            .unwrap();
        let original_snapshot = fs::read_dir(sessions.join("origin/snapshots"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        // Staging never copies process-local scratch guards from a legacy store.
        let omit_scratch_guard = || {
            fs::remove_file(
                sessions
                    .join(session_authority::AUTHORITY_DIR)
                    .join(format!(".scratch-{}.guard", std::process::id())),
            )
            .unwrap();
        };
        omit_scratch_guard();
        validate_legacy_staging(&sessions, root.path()).unwrap();
        let original_bytes = fs::read(&original_snapshot).unwrap();
        let mut changed: serde_json::Value = serde_json::from_slice(&original_bytes).unwrap();
        changed["expected_current_hash"] = serde_json::Value::String(sha256(b"different"));
        fs::write(&original_snapshot, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(validate_legacy_staging(&sessions, root.path()).is_err());
        fs::write(&original_snapshot, original_bytes).unwrap();
        storage.create_checkpoint("origin").await.unwrap();
        storage.create_checkpoint(&middle).await.unwrap();
        omit_scratch_guard();
        assert!(!original_snapshot.exists());
        assert!(
            storage
                .list_checkpoints("origin")
                .await
                .unwrap()
                .iter()
                .all(|c| c.id != checkpoint)
        );
        assert!(
            storage
                .list_checkpoints(&middle)
                .await
                .unwrap()
                .iter()
                .all(|c| c.id != checkpoint)
        );
        assert!(
            storage
                .list_checkpoints(&leaf)
                .await
                .unwrap()
                .iter()
                .any(|c| c.id == checkpoint)
        );
        assert_eq!(
            fs::read_dir(sessions.join(&middle).join("snapshots"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            fs::read_dir(sessions.join(&leaf).join("snapshots"))
                .unwrap()
                .count(),
            1
        );
        validate_legacy_staging(&sessions, root.path()).unwrap();
        let middle_path = sessions.join(&middle).join("conversation.json");
        let mut middle_json: serde_json::Value =
            serde_json::from_slice(&fs::read(&middle_path).unwrap()).unwrap();
        middle_json["forkSource"]["conversationId"] = "unknown".into();
        fs::write(middle_path, serde_json::to_vec(&middle_json).unwrap()).unwrap();
        let error = validate_legacy_staging(&sessions, root.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains(&leaf) && error.contains("origin"));
    }

    #[test]
    fn sequence_without_record_requires_existing_lock() {
        let root = tempdir().unwrap();
        transcript(root.path(), "blocked");
        let authority = root.path().join(session_authority::AUTHORITY_DIR);
        fs::create_dir(&authority).unwrap();
        fs::write(authority.join("blocked.seq"), 1u64.to_ne_bytes()).unwrap();
        let error = validate_legacy_staging(root.path(), root.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("blocked") && error.contains("authority lock missing"));
        fs::write(authority.join("blocked.lock"), []).unwrap();
        validate_legacy_staging(root.path(), root.path()).unwrap();
    }

    #[test]
    fn inherited_snapshots_survive_multi_generation_and_deleted_intermediate() {
        let root = tempdir().unwrap();
        fork_fixture(root.path(), "origin", None, "origin");
        fork_fixture(root.path(), "middle", Some("origin"), "origin");
        fork_fixture(root.path(), "leaf", Some("middle"), "origin");
        validate_legacy_staging(root.path(), root.path()).unwrap();
        fs::remove_dir_all(root.path().join("middle")).unwrap();
        validate_legacy_staging(root.path(), root.path()).unwrap();
        let authority = root.path().join(session_authority::AUTHORITY_DIR);
        fs::create_dir(&authority).unwrap();
        fs::write(authority.join("middle.lock"), []).unwrap();
        let record = session_authority::Record {
            epoch: "epoch".into(),
            version: 2,
            tombstone: true,
            run_start: 1,
            ..Default::default()
        };
        fs::write(
            authority.join("middle.auth.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        validate_legacy_staging(root.path(), root.path()).unwrap();
        fs::remove_dir_all(root.path().join("origin")).unwrap();
        let error = validate_legacy_staging(root.path(), root.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("leaf") && error.contains("origin"));
    }

    #[test]
    fn inherited_snapshot_requires_actual_producer_evidence() {
        let root = tempdir().unwrap();
        fork_fixture(root.path(), "origin", None, "origin");
        fork_fixture(root.path(), "leaf", Some("deleted"), "origin");
        let snapshot = fs::read_dir(root.path().join("origin/snapshots"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&snapshot).unwrap()).unwrap();
        value["expected_current_hash"] = serde_json::Value::String(sha256(b"other"));
        fs::write(snapshot, serde_json::to_vec(&value).unwrap()).unwrap();
        let error = validate_legacy_staging(root.path(), root.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("leaf") && error.contains("origin"));
    }

    #[test]
    fn directory_restore_cannot_hide_flat_metadata() {
        let root = tempdir().unwrap();
        transcript(root.path(), "example");
        let dir = root.path().join("example");
        fs::create_dir(&dir).unwrap();
        fs::copy(
            root.path().join("example.meta.json"),
            dir.join("conversation.json"),
        )
        .unwrap();
        let metadata = serde_json::to_vec(&SessionMeta::new("example".into())).unwrap();
        fs::write(root.path().join("example.session.json"), &metadata).unwrap();
        let error = validate_legacy_staging(root.path(), root.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("example") && error.contains("flat-only metadata"));
        fs::write(dir.join("meta.json"), &metadata).unwrap();
        validate_legacy_staging(root.path(), root.path()).unwrap();
        fs::write(dir.join("meta.json"), b"{}").unwrap();
        assert!(validate_legacy_staging(root.path(), root.path()).is_err());
        fs::write(dir.join("meta.json"), &metadata).unwrap();
        fs::write(
            dir.join("conversation.json"),
            br#"{"id":"different","title":"example","messages":[],"createdAt":1}"#,
        )
        .unwrap();
        let error = validate_legacy_staging(root.path(), root.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("example") && error.contains("conflicting transcript layouts"));
    }

    #[test]
    fn empty_staged_store_is_valid() {
        let root = tempdir().unwrap();
        assert!(validate_legacy_staging(root.path(), root.path()).is_ok());
    }

    #[test]
    fn leading_hyphen_flat_with_attachments_only_directory_is_valid() {
        let root = tempdir().unwrap();
        transcript(root.path(), "-example");
        fs::create_dir(root.path().join("-example")).unwrap();
        fs::create_dir(root.path().join("-example/images")).unwrap();
        fs::write(
            root.path().join("-example.session.json"),
            serde_json::to_vec(&SessionMeta::new("example".into())).unwrap(),
        )
        .unwrap();
        assert!(validate_legacy_staging(root.path(), root.path()).is_ok());
    }

    #[test]
    fn tombstone_only_with_sequence_highwater_is_valid() {
        let root = tempdir().unwrap();
        let dir = root.path().join(session_authority::AUTHORITY_DIR);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("old.lock"), []).unwrap();
        fs::write(dir.join("old.seq"), 7u64.to_ne_bytes()).unwrap();
        let record = session_authority::Record {
            epoch: "epoch".into(),
            version: 2,
            tombstone: true,
            accepted_seq: Some(6),
            run_start: 1,
            ..Default::default()
        };
        fs::write(
            dir.join("old.auth.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        assert!(validate_legacy_staging(root.path(), root.path()).is_ok());
    }

    #[test]
    fn settled_snapshot_for_original_workspace_is_valid() {
        let root = tempdir().unwrap();
        transcript(root.path(), "example");
        let dir = root.path().join("example");
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("checkpoints.json"),
            br#"{"entries":[{"id":1,"message_index":0,"created_at":1}]}"#,
        )
        .unwrap();
        let snapshots = dir.join("snapshots");
        fs::create_dir(&snapshots).unwrap();
        let target = root.path().join("file.txt");
        let hash = content_hash(target.as_os_str().as_encoded_bytes());
        let envelope = serde_json::json!({
            "schema_version": 3, "conversation_id": "example", "checkpoint_id": 1,
            "path": target.to_str().unwrap(), "path_hash": hash,
            "original_hash": sha256(b"content"), "original_content_b64": "Y29udGVudA==",
            "file_existed": true, "expected_current_hash": sha256(b"edited content")
        });
        fs::write(
            snapshots.join(format!("1_{hash}")),
            serde_json::to_vec(&envelope).unwrap(),
        )
        .unwrap();
        validate_legacy_staging(root.path(), root.path()).unwrap();
    }
}
