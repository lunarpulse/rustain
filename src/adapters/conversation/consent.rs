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

/// What a look at one record finds. Only `Given` and `Withdrawn` are the operator's own words;
/// `Absent` is known absence; `Unreadable` is an error that says nothing either way (an
/// ask-again state, never "nothing changed"); `Invalid` is something that is there and is not a
/// record (a link, a special file, an edit): no consent, and nothing to withdraw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    /// Written at the vote, before the pairing exists: intent, never consent. It stands only
    /// when the pairing's own process sees the pairing succeed ([`ConsentStore::stand`]).
    Candidate,
    Given,
    Withdrawn,
    Absent,
    Unreadable(String),
    Invalid,
}

/// The largest record read: both bodies are far below it.
const MAX_RECORD: u64 = 512;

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

/// What the record holds from the vote until the pairing is seen to succeed: the same ceremony
/// and key, marked candidate. It is no consent and no policy grant, whatever the workspace
/// journal says about the ceremony.
fn candidate_body(ceremony: &CeremonyId, key: &PublicKey) -> String {
    format!(
        "{{\"v\":1,\"ceremony\":\"{}\",\"peer\":\"{}\",\"candidate\":true}}\n",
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

    /// What is at the record of exactly this workspace, ceremony and endpoint key. Never blocks
    /// and never reads more than [`MAX_RECORD`] bytes: only an ordinary file is opened.
    #[must_use]
    pub fn record_state(&self, workspace: &Path, ceremony: &CeremonyId, key: &PublicKey) -> Record {
        use std::io::Read as _;
        let Some(file) = self.file_of(workspace, ceremony) else {
            return Record::Unreadable("the workspace path cannot be resolved".to_owned());
        };
        let on_the_way = [
            self.root.clone(),
            self.root.join(DIR),
            file.parent().map(Path::to_path_buf).unwrap_or_default(),
            file.clone(),
        ];
        for path in &on_the_way {
            match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_symlink() => return Record::Invalid,
                Ok(meta) if path == &file && !meta.file_type().is_file() => {
                    return Record::Invalid;
                }
                Ok(meta) if path != &file && !meta.file_type().is_dir() => {
                    return Record::Invalid;
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Record::Absent;
                }
                Err(error) => return Record::Unreadable(error.to_string()),
            }
        }
        let mut text = String::new();
        let read = std::fs::File::open(&file)
            .and_then(|opened| opened.take(MAX_RECORD + 1).read_to_string(&mut text));
        match read {
            Ok(_) if text.len() as u64 > MAX_RECORD => Record::Invalid,
            Ok(_) if text == body(ceremony, key) => Record::Given,
            Ok(_) if text == candidate_body(ceremony, key) => Record::Candidate,
            Ok(_) if text == withdrawn_body(ceremony, key) => Record::Withdrawn,
            Ok(_) => Record::Invalid,
            // Not UTF-8: not a record we wrote.
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Record::Invalid,
            Err(error) => Record::Unreadable(error.to_string()),
        }
    }

    /// How the consent record stands: given, withdrawn by the operator, or none (absent, linked,
    /// edited, special, oversized or unreadable).
    #[must_use]
    pub fn standing(
        &self,
        workspace: &Path,
        ceremony: &CeremonyId,
        key: &PublicKey,
    ) -> Option<Standing> {
        match self.record_state(workspace, ceremony, key) {
            Record::Given => Some(Standing::Given),
            Record::Withdrawn => Some(Standing::Withdrawn),
            _ => None,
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

    /// Record the **candidate** of this workspace's ceremony with the peer holding `key`, at the
    /// operator's `t` and before the pairing exists. A candidate is intent: it is no consent
    /// until [`Self::stand`]. The directories are made owner-only and durable, the record is
    /// replaced atomically, and a late durability error after the record is in place is not a
    /// failure: what is read back decides.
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
            &candidate_body(ceremony, key),
        );
        if self.record_state(workspace, ceremony, key) == Record::Candidate {
            return Ok(());
        }
        Err(written
            .err()
            .unwrap_or_else(|| "it was not there after it was written".to_owned()))
    }

    /// A candidate that stands at once (tests that are not about the pairing's success).
    #[cfg(test)]
    pub fn record_standing(
        &self,
        workspace: &Path,
        ceremony: &CeremonyId,
        key: &PublicKey,
    ) -> Result<(), String> {
        self.record(workspace, ceremony, key)?;
        self.stand(workspace, ceremony, key)
    }

    /// Make the candidate of this ceremony the operator's standing `t`, durably. Only the
    /// process that saw the pairing succeed calls it; a record that is not exactly this
    /// candidate is not turned into consent.
    ///
    /// # Errors
    ///
    /// The record is not this candidate, or the replacement is not confirmed durable.
    pub fn stand(
        &self,
        workspace: &Path,
        ceremony: &CeremonyId,
        key: &PublicKey,
    ) -> Result<(), String> {
        self.replace_candidate(
            workspace,
            ceremony,
            key,
            &body(ceremony, key),
            Record::Given,
        )
    }

    /// The candidate of a pairing that succeeded while an earlier consent could not be ended:
    /// the peer is left withdrawn (its messages ask), never consenting.
    ///
    /// # Errors
    ///
    /// As [`Self::stand`].
    pub fn stand_withdrawn(
        &self,
        workspace: &Path,
        ceremony: &CeremonyId,
        key: &PublicKey,
    ) -> Result<(), String> {
        self.replace_candidate(
            workspace,
            ceremony,
            key,
            &withdrawn_body(ceremony, key),
            Record::Withdrawn,
        )
    }

    fn replace_candidate(
        &self,
        workspace: &Path,
        ceremony: &CeremonyId,
        key: &PublicKey,
        new_body: &str,
        becomes: Record,
    ) -> Result<(), String> {
        let file = self
            .file_of(workspace, ceremony)
            .ok_or_else(|| "the workspace path cannot be resolved".to_owned())?;
        match self.record_state(workspace, ceremony, key) {
            Record::Candidate => {}
            other => {
                return Err(format!(
                    "the record is {other:?}, not this pairing's candidate"
                ));
            }
        }
        crate::adapters::peer_authority::write_atomically(&file, "consent", new_body)
            .map_err(|error| format!("not confirmed durable ({error})"))?;
        if self.record_state(workspace, ceremony, key) == becomes {
            Ok(())
        } else {
            Err("the record does not read back as written".to_owned())
        }
    }

    /// A pairing that did not succeed removes its own candidate and nothing else: an earlier
    /// standing record of the same peer is left as it was. Anything but exactly this candidate
    /// is left alone. Always synced.
    ///
    /// # Errors
    ///
    /// The candidate could not be removed or the directory not synced.
    pub fn discard_candidate(
        &self,
        workspace: &Path,
        ceremony: &CeremonyId,
        key: &PublicKey,
    ) -> Result<(), String> {
        let Some(file) = self.file_of(workspace, ceremony) else {
            return Ok(());
        };
        if self.record_state(workspace, ceremony, key) == Record::Candidate {
            std::fs::remove_file(&file)
                .map_err(|error| format!("the candidate cannot be removed ({error})"))?;
            crate::adapters::peer_authority::sync_directory_of(&file)
                .map_err(|error| format!("the removal is not confirmed durable ({error})"))?;
        }
        Ok(())
    }

    /// Withdraw the consent of this workspace's ceremony with the peer holding `key`: the record
    /// is replaced in place, atomically and **durably**, never created. It ends only what lets
    /// the sender-consent card be skipped ([`Self::stands`]); the record still says the operator
    /// said `t`, so the pairing's policy grant is as it was. `Ok(true)`: it stood and is now
    /// withdrawn; `Ok(false)`: nothing stood (known absent, edited, or already withdrawn, which
    /// is written again so that it is durable).
    ///
    /// # Errors
    ///
    /// The state cannot be read, or the replacement is not confirmed durable. Either way the
    /// consent may still stand after a restart: the command must not say it changed.
    pub fn withdraw(
        &self,
        workspace: &Path,
        ceremony: &CeremonyId,
        key: &PublicKey,
    ) -> Result<bool, String> {
        let file = self
            .file_of(workspace, ceremony)
            .ok_or_else(|| "the workspace path cannot be resolved".to_owned())?;
        let was = match self.record_state(workspace, ceremony, key) {
            Record::Absent | Record::Invalid | Record::Candidate => return Ok(false),
            Record::Unreadable(why) => {
                return Err(format!("the consent record cannot be read ({why})"));
            }
            Record::Given => true,
            Record::Withdrawn => false,
        };
        crate::adapters::peer_authority::write_atomically(
            &file,
            "consent",
            &withdrawn_body(ceremony, key),
        )
        .map_err(|error| format!("the withdrawal is not confirmed durable ({error})"))?;
        match self.record_state(workspace, ceremony, key) {
            Record::Withdrawn => Ok(was),
            other => Err(format!("the record reads {other:?} after the withdrawal")),
        }
    }

    /// End, durably, the records of this workspace that belong to the peer holding `key`, except
    /// the ceremony `keep` (the pairing that just succeeded): those of the named `ceremonies`
    /// (taken from the pairing ledger; removed by name, without being read) and any readable
    /// record whose body names the key. A record that cannot be read is nobody's to delete: it is
    /// left, and a different peer's intact record is never touched. The directory is synced on
    /// every call that finds it, so a retry after an unlink whose sync failed still proves
    /// durability.
    ///
    /// # Errors
    ///
    /// A record could not be removed or the directory not synced.
    pub fn end_records(
        &self,
        workspace: &Path,
        ceremonies: &[CeremonyId],
        key: Option<&PublicKey>,
        keep: Option<&CeremonyId>,
    ) -> Result<(), String> {
        let Some(dir) = self.dir_of(workspace) else {
            return Ok(());
        };
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("the consent records cannot be listed ({error})")),
        };
        let named: Vec<String> = ceremonies.iter().map(|id| hex::encode(id.0)).collect();
        let wanted = key.map(|key| format!("\"peer\":\"{}\"", hex::encode(key.0)));
        let keep = keep.map(|id| hex::encode(id.0));
        for entry in entries {
            let entry = entry.map_err(|error| error.to_string())?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if keep.as_deref() == Some(name.as_str()) {
                continue;
            }
            let ours = named.contains(&name)
                || wanted.as_ref().is_some_and(|wanted| {
                    match std::fs::symlink_metadata(entry.path()) {
                        Ok(meta) if meta.file_type().is_file() && meta.len() <= MAX_RECORD => {
                            std::fs::read_to_string(entry.path())
                                .is_ok_and(|text| text.contains(wanted.as_str()))
                        }
                        _ => false,
                    }
                });
            if ours {
                match std::fs::remove_file(entry.path()) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(format!("a consent record cannot be removed ({error})"));
                    }
                }
            }
        }
        crate::adapters::peer_authority::sync_directory_of(&dir.join("record"))
            .map_err(|error| format!("the removal is not confirmed durable ({error})"))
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
        store
            .record_standing(one.path(), &ceremony(1), &key(7))
            .unwrap();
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
        store
            .record_standing(ws.path(), &ceremony(1), &key(7))
            .unwrap();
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
    fn a_withdrawn_record_counts_for_nothing_and_is_never_made_from_nothing() {
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let store = ConsentStore::at(root.path());
        store
            .record_standing(ws.path(), &ceremony(1), &key(7))
            .unwrap();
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

    #[test]
    fn what_is_there_is_told_apart_from_what_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let store = ConsentStore::at(root.path());
        let state = |n| store.record_state(ws.path(), &ceremony(n), &key(7));
        assert_eq!(state(1), Record::Absent);
        store
            .record_standing(ws.path(), &ceremony(1), &key(7))
            .unwrap();
        assert_eq!(state(1), Record::Given);
        let file = store.file_of(ws.path(), &ceremony(1)).unwrap();
        std::fs::write(&file, "{}").unwrap();
        assert_eq!(state(1), Record::Invalid, "an edit is not a record");
        std::fs::write(&file, "x".repeat(4096)).unwrap();
        assert_eq!(state(1), Record::Invalid, "an oversized file is not read");
        std::fs::remove_file(&file).unwrap();
        // A special file at the record path is never opened (it would block).
        let fifo = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(state(1), Record::Invalid);
        std::fs::remove_file(&file).unwrap();
        store
            .record_standing(ws.path(), &ceremony(1), &key(7))
            .unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&file).is_err() {
            assert!(matches!(state(1), Record::Unreadable(_)), "{:?}", state(1));
            assert!(
                store.withdraw(ws.path(), &ceremony(1), &key(7)).is_err(),
                "an unreadable record is an error, never `nothing changed`"
            );
        }
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            state(1),
            Record::Given,
            "readable again, and it stood all along"
        );
    }

    #[test]
    fn a_withdrawal_reports_only_what_it_made_so() {
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let store = ConsentStore::at(root.path());
        assert_eq!(store.withdraw(ws.path(), &ceremony(1), &key(7)), Ok(false));
        store
            .record_standing(ws.path(), &ceremony(1), &key(7))
            .unwrap();
        assert_eq!(store.withdraw(ws.path(), &ceremony(1), &key(7)), Ok(true));
        assert_eq!(
            store.withdraw(ws.path(), &ceremony(1), &key(7)),
            Ok(false),
            "already withdrawn"
        );
        // A record for another key is not this peer's to withdraw.
        assert_eq!(store.withdraw(ws.path(), &ceremony(1), &key(8)), Ok(false));
    }

    #[test]
    fn a_candidate_is_no_consent_until_the_pairing_is_seen_to_succeed() {
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let store = ConsentStore::at(root.path());
        store.record(ws.path(), &ceremony(1), &key(7)).unwrap();
        assert_eq!(
            store.record_state(ws.path(), &ceremony(1), &key(7)),
            Record::Candidate
        );
        assert!(
            !store.holds(ws.path(), &ceremony(1), &key(7)),
            "no policy grant"
        );
        assert!(
            !store.stands(ws.path(), &ceremony(1), &key(7)),
            "no card skip"
        );
        // Only exactly this candidate stands: another key's, another ceremony's, nothing.
        assert!(store.stand(ws.path(), &ceremony(1), &key(8)).is_err());
        assert!(store.stand(ws.path(), &ceremony(2), &key(7)).is_err());
        store.stand(ws.path(), &ceremony(1), &key(7)).unwrap();
        assert!(store.stands(ws.path(), &ceremony(1), &key(7)));
        assert!(
            store.stand(ws.path(), &ceremony(1), &key(7)).is_err(),
            "a standing record is not a candidate"
        );
        // A candidate left withdrawn asks and keeps no skip.
        store.record(ws.path(), &ceremony(2), &key(7)).unwrap();
        store
            .stand_withdrawn(ws.path(), &ceremony(2), &key(7))
            .unwrap();
        assert!(store.holds(ws.path(), &ceremony(2), &key(7)));
        assert!(!store.stands(ws.path(), &ceremony(2), &key(7)));
    }

    #[test]
    fn a_pairing_that_did_not_succeed_removes_its_own_candidate_only() {
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let store = ConsentStore::at(root.path());
        store
            .record_standing(ws.path(), &ceremony(1), &key(7))
            .unwrap();
        store.record(ws.path(), &ceremony(2), &key(7)).unwrap();
        store
            .discard_candidate(ws.path(), &ceremony(2), &key(7))
            .unwrap();
        assert_eq!(
            store.record_state(ws.path(), &ceremony(2), &key(7)),
            Record::Absent
        );
        assert!(
            store.stands(ws.path(), &ceremony(1), &key(7)),
            "the earlier standing record is as it was"
        );
        // It never discards a standing record, even of its own ceremony.
        store
            .discard_candidate(ws.path(), &ceremony(1), &key(7))
            .unwrap();
        assert!(store.stands(ws.path(), &ceremony(1), &key(7)));
    }

    #[test]
    fn ending_records_is_scoped_to_the_peer_and_never_deletes_what_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let store = ConsentStore::at(root.path());
        store
            .record_standing(ws.path(), &ceremony(1), &key(7))
            .unwrap();
        store
            .record_standing(ws.path(), &ceremony(2), &key(7))
            .unwrap();
        store
            .record_standing(ws.path(), &ceremony(3), &key(8))
            .unwrap();
        store
            .record_standing(ws.path(), &ceremony(4), &key(7))
            .unwrap();
        // Peer 8's record is unreadable right now: an answer for peer 7 leaves it alone.
        let other = store.file_of(ws.path(), &ceremony(3)).unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o000)).unwrap();
        store
            .end_records(ws.path(), &[ceremony(1)], Some(&key(7)), Some(&ceremony(4)))
            .unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            store.record_state(ws.path(), &ceremony(1), &key(7)),
            Record::Absent
        );
        assert_eq!(
            store.record_state(ws.path(), &ceremony(2), &key(7)),
            Record::Absent,
            "a readable record naming the key goes though the ledger did not list it"
        );
        assert!(
            store.stands(ws.path(), &ceremony(3), &key(8)),
            "another peer's record survives and resumes when readable"
        );
        assert!(
            store.stands(ws.path(), &ceremony(4), &key(7)),
            "the new pairing is kept"
        );
        // A second call (a retry) still syncs and succeeds.
        store
            .end_records(ws.path(), &[], Some(&key(7)), Some(&ceremony(4)))
            .unwrap();
    }
}
