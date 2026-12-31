//! The operator's conversation consent, kept where no tool can write it (Story 26.7, AC6).
//!
//! The `t` answer at a pairing's words says that this workspace's agent and that one peer may
//! talk. It is authority, so it lives under the paired conversation's private directory of the
//! user data directory (`<conversation root>/consent/<workspace>/<ceremony>`), the namespace the
//! sandbox keeps out of every tool's reach (`admit_write_capability`, asked again at each launch)
//! and the daemon creates only after judging that no tool command of its session could write it.
//! The pairing journal, which sits in the workspace, never carries it.
//!
//! One record is keyed by the **workspace identity** (the hash of its canonical path, as the
//! scope record), the **ceremony** and the **exact endpoint key** of the peer. It counts only
//! while the journal holds a promoted grant of that same ceremony and key, so no cleanup has to
//! succeed for a revoke, a decline or a supersede to take effect; forging or editing the journal
//! cannot make a record, and copying a ceremony onto another peer's key does not match the key
//! the record was made for. Sweeping the records of ended ceremonies is housekeeping only.

use std::path::{Path, PathBuf};

use crate::domain::services::pairing::{CeremonyId, PublicKey};

const DIR: &str = "consent";

/// Where the consent records are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsentStore {
    root: PathBuf,
}

fn workspace_hex(workspace: &Path) -> Option<String> {
    let canonical = workspace.canonicalize().ok()?;
    Some(
        blake3::hash(canonical.as_os_str().as_encoded_bytes())
            .to_hex()
            .to_string(),
    )
}

fn body(ceremony: &CeremonyId, key: &PublicKey) -> String {
    format!(
        "{{\"v\":1,\"ceremony\":\"{}\",\"peer\":\"{}\"}}\n",
        hex::encode(ceremony.0),
        hex::encode(key.0)
    )
}

impl ConsentStore {
    /// The store under `conversation_root` (already judged and created by the daemon).
    #[must_use]
    pub fn at(conversation_root: impl Into<PathBuf>) -> Self {
        Self {
            root: conversation_root.into(),
        }
    }

    /// The store under the user data directory's conversation namespace, for reading. It never
    /// creates anything.
    #[must_use]
    pub fn standard() -> Option<Self> {
        crate::infrastructure::paths::conversation_root()
            .ok()
            .map(Self::at)
    }

    fn dir_of(&self, workspace: &Path) -> Option<PathBuf> {
        Some(self.root.join(DIR).join(workspace_hex(workspace)?))
    }

    fn file_of(&self, workspace: &Path, ceremony: &CeremonyId) -> Option<PathBuf> {
        Some(self.dir_of(workspace)?.join(hex::encode(ceremony.0)))
    }

    /// Whether the record of exactly this workspace, ceremony and endpoint key exists. A link
    /// anywhere on the way, or anything but the exact record, is none.
    #[must_use]
    pub fn holds(&self, workspace: &Path, ceremony: &CeremonyId, key: &PublicKey) -> bool {
        let Some(file) = self.file_of(workspace, ceremony) else {
            return false;
        };
        let regular = |path: &Path| {
            std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.file_type().is_symlink())
        };
        let on_the_way = [
            self.root.clone(),
            self.root.join(DIR),
            file.parent().map(Path::to_path_buf).unwrap_or_default(),
            file.clone(),
        ];
        if !on_the_way.iter().all(|path| regular(path)) {
            return false;
        }
        std::fs::read_to_string(&file).is_ok_and(|text| text == body(ceremony, key))
    }

    /// Record the consent of this workspace's ceremony with the peer holding `key`. The
    /// directories are made owner-only and durable, the record is replaced atomically, and a
    /// late durability error after the record is in place is not a failure: what is read back
    /// decides.
    ///
    /// # Errors
    ///
    /// The record is not there afterwards (nothing could be written).
    pub fn record(
        &self,
        workspace: &Path,
        ceremony: &CeremonyId,
        key: &PublicKey,
    ) -> Result<(), String> {
        let (dir, file) = self
            .dir_of(workspace)
            .zip(self.file_of(workspace, ceremony))
            .ok_or_else(|| "the workspace path cannot be resolved".to_owned())?;
        #[cfg(unix)]
        crate::infrastructure::paths::create_private_chain(&dir)
            .map_err(|error| format!("its private directory cannot be made safely ({error})"))?;
        #[cfg(not(unix))]
        std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
        let written = crate::adapters::peer_authority::write_atomically(
            &file,
            "consent",
            &body(ceremony, key),
        );
        if self.holds(workspace, ceremony, key) {
            return Ok(());
        }
        Err(written
            .err()
            .unwrap_or_else(|| "it was not there after it was written".to_owned()))
    }

    /// Remove the records of this workspace whose ceremony is not in `live`. Housekeeping:
    /// a record with no promoted grant counts for nothing already.
    pub fn sweep(&self, workspace: &Path, live: &[CeremonyId]) {
        let Some(dir) = self.dir_of(workspace) else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        let live: Vec<String> = live.iter().map(|id| hex::encode(id.0)).collect();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !live.contains(&name) && entry.file_type().is_ok_and(|kind| kind.is_file()) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::services::pairing::Hex;

    fn key(n: u8) -> PublicKey {
        Hex([n; 32])
    }

    fn ceremony(n: u8) -> CeremonyId {
        Hex([n; 16])
    }

    #[test]
    fn a_record_counts_only_for_its_workspace_ceremony_and_exact_key() {
        let root = tempfile::tempdir().unwrap();
        let (one, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = ConsentStore::at(root.path());
        store.record(one.path(), &ceremony(1), &key(7)).unwrap();
        assert!(store.holds(one.path(), &ceremony(1), &key(7)));
        assert!(
            !store.holds(one.path(), &ceremony(1), &key(8)),
            "another peer's key"
        );
        assert!(
            !store.holds(one.path(), &ceremony(2), &key(7)),
            "another ceremony"
        );
        assert!(
            !store.holds(other.path(), &ceremony(1), &key(7)),
            "another workspace"
        );
    }

    #[test]
    fn a_hand_edited_or_linked_record_counts_for_nothing() {
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let store = ConsentStore::at(root.path());
        store.record(ws.path(), &ceremony(1), &key(7)).unwrap();
        let file = store.file_of(ws.path(), &ceremony(1)).unwrap();
        std::fs::write(&file, "{}").unwrap();
        assert!(!store.holds(ws.path(), &ceremony(1), &key(7)));
        std::fs::remove_file(&file).unwrap();
        let elsewhere = ws.path().join("elsewhere");
        std::fs::write(&elsewhere, body(&ceremony(1), &key(7))).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
        assert!(
            !store.holds(ws.path(), &ceremony(1), &key(7)),
            "a link is not a record"
        );
    }

    #[test]
    fn sweeping_takes_out_the_records_of_ended_ceremonies_only() {
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let store = ConsentStore::at(root.path());
        store.record(ws.path(), &ceremony(1), &key(7)).unwrap();
        store.record(ws.path(), &ceremony(2), &key(8)).unwrap();
        store.sweep(ws.path(), &[ceremony(2)]);
        assert!(!store.holds(ws.path(), &ceremony(1), &key(7)));
        assert!(store.holds(ws.path(), &ceremony(2), &key(8)));
    }
}
