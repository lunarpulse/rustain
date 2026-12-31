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
use std::sync::Arc;

use super::policy::ConversationPolicy;
use super::receiver::SenderConsent;
use crate::adapters::rap::VerifiedPeerConsent;
use crate::domain::models::PeerId;
use crate::domain::services::pairing::{CeremonyId, PublicKey};

const DIR: &str = "consent";

/// What a consent record that is there says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// The operator's `t`.
    Given,
    /// The operator took it back (`team untrust`): the same file, replaced.
    Withdrawn,
}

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

/// What the same file holds once the operator has withdrawn the consent (`team untrust`): the
/// same ceremony and key, marked withdrawn. It is not the consent record, so [`ConsentStore::holds`]
/// does not match it, and one file means the latest decision is the one that stands.
fn withdrawn_body(ceremony: &CeremonyId, key: &PublicKey) -> String {
    format!(
        "{{\"v\":1,\"ceremony\":\"{}\",\"peer\":\"{}\",\"withdrawn\":true}}\n",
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

    /// How the consent record of exactly this workspace, ceremony and endpoint key stands: given,
    /// withdrawn by the operator, or none. A link anywhere on the way, an unreadable file, or
    /// anything but one of the two exact records is none.
    #[must_use]
    pub fn standing(
        &self,
        workspace: &Path,
        ceremony: &CeremonyId,
        key: &PublicKey,
    ) -> Option<Standing> {
        let file = self.file_of(workspace, ceremony)?;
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
            return None;
        }
        let text = std::fs::read_to_string(&file).ok()?;
        if text == body(ceremony, key) {
            Some(Standing::Given)
        } else if text == withdrawn_body(ceremony, key) {
            Some(Standing::Withdrawn)
        } else {
            None
        }
    }

    /// Whether the operator said `t` at this ceremony with this peer's key (given, or since
    /// withdrawn): what the pairing's policy grant stands on.
    #[must_use]
    pub fn holds(&self, workspace: &Path, ceremony: &CeremonyId, key: &PublicKey) -> bool {
        self.standing(workspace, ceremony, key).is_some()
    }

    /// Whether the operator's `t` still stands: given and not withdrawn. What lets the writer's
    /// sender-consent card be skipped.
    #[must_use]
    pub fn stands(&self, workspace: &Path, ceremony: &CeremonyId, key: &PublicKey) -> bool {
        self.standing(workspace, ceremony, key) == Some(Standing::Given)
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

    /// Withdraw the consent of this workspace's ceremony with the peer holding `key`: the record
    /// is replaced in place and atomically, never created, so a ceremony without one stays
    /// without. It ends only what lets the sender-consent card be skipped ([`Self::stands`]);
    /// the record still says the operator said `t`, so the pairing's policy grant is as it
    /// was. What is read back decides, as for [`Self::record`].
    ///
    /// # Errors
    ///
    /// The consent still stands afterwards (the record could not be replaced).
    pub fn withdraw(
        &self,
        workspace: &Path,
        ceremony: &CeremonyId,
        key: &PublicKey,
    ) -> Result<(), String> {
        let file = self
            .file_of(workspace, ceremony)
            .ok_or_else(|| "the workspace path cannot be resolved".to_owned())?;
        if std::fs::symlink_metadata(&file).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(());
        }
        let written = crate::adapters::peer_authority::write_atomically(
            &file,
            "consent",
            &withdrawn_body(ceremony, key),
        );
        if !self.stands(workspace, ceremony, key) {
            return Ok(());
        }
        Err(written
            .err()
            .unwrap_or_else(|| "the record still stands".to_owned()))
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

/// The writer's consent card, except where this host's operator already said at the pairing
/// that the agents may talk (Story 26.12, ADR-26-3-01 amendment A1).
///
/// Only the source of a yes widens: every conversation frame still asks, afresh and with no
/// cache, and a peer without the standing `t` of its current pairing (a `y`, a revoked or
/// withdrawn one, another peer, an unreadable record) gets the writer's card as before.
pub struct TalkConsent {
    card: Arc<dyn SenderConsent>,
    policy: ConversationPolicy,
}

impl TalkConsent {
    /// `card` asks the writer; `policy` carries the operator's `t` ([`ConversationPolicy::talks`]).
    #[must_use]
    pub fn new(card: Arc<dyn SenderConsent>, policy: ConversationPolicy) -> Self {
        Self { card, policy }
    }
}

#[async_trait::async_trait]
impl SenderConsent for TalkConsent {
    async fn conversation_consent(
        &self,
        peer: &PeerId,
        preview: &str,
    ) -> Result<VerifiedPeerConsent, String> {
        if self.policy.talks(peer) {
            return Ok(VerifiedPeerConsent::Accept);
        }
        self.card.conversation_consent(peer, preview).await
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

    #[test]
    fn a_withdrawn_record_counts_for_nothing_and_is_never_made_from_nothing() {
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let store = ConsentStore::at(root.path());
        store.record(ws.path(), &ceremony(1), &key(7)).unwrap();
        store.withdraw(ws.path(), &ceremony(1), &key(7)).unwrap();
        assert!(!store.stands(ws.path(), &ceremony(1), &key(7)));
        assert!(
            store.holds(ws.path(), &ceremony(1), &key(7)),
            "the `t` was still said: the policy grant stands, only the card skip is gone"
        );
        assert_eq!(
            store.standing(ws.path(), &ceremony(1), &key(7)),
            Some(Standing::Withdrawn)
        );
        // Another peer's key never matches the withdrawn record.
        assert_eq!(store.standing(ws.path(), &ceremony(1), &key(8)), None);
        let file = store.file_of(ws.path(), &ceremony(1)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            withdrawn_body(&ceremony(1), &key(7)),
            "the withdrawal is the same file, marked"
        );
        // Another ceremony without a record stays without one.
        store.withdraw(ws.path(), &ceremony(2), &key(7)).unwrap();
        assert!(!store.file_of(ws.path(), &ceremony(2)).unwrap().exists());
    }

    struct CountingCard(std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl SenderConsent for CountingCard {
        async fn conversation_consent(
            &self,
            _peer: &PeerId,
            _preview: &str,
        ) -> Result<VerifiedPeerConsent, String> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(VerifiedPeerConsent::Decline)
        }
    }

    #[tokio::test]
    async fn the_card_is_skipped_only_for_the_peer_the_operator_said_t_to() {
        use super::super::policy::Consent;
        let yes = PeerId::from_public_key(&[1; 32]).unwrap();
        let other = PeerId::from_public_key(&[2; 32]).unwrap();
        let card = Arc::new(CountingCard(std::sync::atomic::AtomicUsize::new(0)));
        let said = yes.clone();
        let standing = said.clone();
        let policy = ConversationPolicy::disabled().with_consent(Consent::from_fns(
            move |peer| *peer == said,
            move |peer| *peer == standing,
            || true,
        ));
        let consent = TalkConsent::new(card.clone(), policy);
        assert!(matches!(
            consent.conversation_consent(&yes, "hi").await,
            Ok(VerifiedPeerConsent::Accept)
        ));
        assert_eq!(card.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(matches!(
            consent.conversation_consent(&other, "hi").await,
            Ok(VerifiedPeerConsent::Decline)
        ));
        assert_eq!(card.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        let bare = TalkConsent::new(card.clone(), ConversationPolicy::disabled());
        assert!(matches!(
            bare.conversation_consent(&yes, "hi").await,
            Ok(VerifiedPeerConsent::Decline)
        ));
    }
}
