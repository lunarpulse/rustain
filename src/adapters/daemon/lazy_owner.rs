//! The daemon's transport owner, composed the moment a pairing needs it (Story
//! 26.2, ADR-26-2-01 §5: "activate or reconfigure the existing daemon in place").
//!
//! A workspace that never enabled `listen` in `.rustain/p2p.json` has no peer
//! transport, and a first pairing must not need a restart or a roster edit first.
//! This owner is installed on every daemon that can pair. It answers nothing
//! until a transport exists; the requests that bring one into being are the proof
//! probe of a live probe-only grant (`PairProbe`) and `StageRoute` for an alias that
//! is a promoted pairing (the owner itself refuses anything else), which compose the
//! transport exactly as the configured listener would, once. A daemon that never pairs composes
//! nothing and behaves as before.

use std::sync::{Arc, Weak};

use tokio_util::sync::CancellationToken;

use super::protocol::{PeerOwnerOutcome, PeerOwnerRequest};
use super::server::{AttachServer, PeerOwnerPort};
use crate::domain::models::PeerId;
use crate::infrastructure::runtime::peer_bridge::TransportOwner;

pub(super) struct LazyPeerOwner {
    cell: tokio::sync::OnceCell<Arc<TransportOwner>>,
    server: Weak<AttachServer>,
    workspace: std::path::PathBuf,
    shutdown: CancellationToken,
    selection: crate::domain::models::profile::ProfileSelection,
    task: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl LazyPeerOwner {
    pub(super) fn new(
        server: &Arc<AttachServer>,
        workspace: &std::path::Path,
        shutdown: CancellationToken,
        selection: crate::domain::models::profile::ProfileSelection,
    ) -> Arc<Self> {
        Arc::new(Self {
            cell: tokio::sync::OnceCell::new(),
            server: Arc::downgrade(server),
            workspace: workspace.to_path_buf(),
            shutdown,
            selection,
            task: parking_lot::Mutex::new(None),
        })
    }

    /// The transport the configured listener composed at start-up.
    pub(super) fn install(&self, owner: TransportOwner) {
        let _ = self.cell.set(Arc::new(owner));
    }

    async fn compose(&self) -> Result<Arc<TransportOwner>, String> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "the daemon is stopping".to_owned())?;
        let handler = server
            .verified_peer_handler()
            .await
            .ok_or_else(|| "this daemon has no peer delivery front door".to_owned())?;
        let signer = crate::adapters::rap::IdentityKeyStore::new(
            crate::infrastructure::paths::data_dir().map_err(|error| error.to_string())?,
        )
        .load_or_generate()
        .map_err(|error| error.to_string())?;
        let conversation = super::conversation_compose::ConversationDeps {
            server: Arc::clone(&server),
            selection: self.selection.clone(),
            attempts_dir: None,
        };
        let rooms = server
            .shared_room_host()
            .map(|host| super::room_compose::RoomsDeps { host });
        let listener = super::compose_p2p_listener(
            &self.workspace,
            handler,
            signer.transport_secret_key_bytes(),
            self.shutdown.child_token(),
            Some(&conversation),
            rooms.as_ref(),
        )
        .await
        .map_err(|error| format!("{error:#}"))?;
        tracing::info!(
            address = listener.address,
            "pairing composed this daemon's peer transport"
        );
        *self.task.lock() = Some(listener.task);
        let owner = TransportOwner::new(listener.transport, self.workspace.clone(), signer);
        Ok(Arc::new(match listener.conversation {
            Some(link) => owner.with_conversation(link),
            None => owner,
        }))
    }
}

/// Record the consent for the pending grant of `ceremony` with the peer holding key `peer`:
/// refused unless the journal holds exactly that pending grant, and unless no tool command of
/// this daemon's session could write the conversation directory (judged before it is created).
fn record_consent(
    server: &super::server::AttachServer,
    workspace: &std::path::Path,
    ceremony: &str,
    peer: &str,
) -> Result<(), String> {
    use crate::domain::services::pairing::{GrantState, Hex};
    let parse = |text: &str| hex::decode(text).map_err(|_| "a malformed identifier".to_owned());
    let ceremony = Hex(parse(ceremony)?
        .try_into()
        .map_err(|_| "a malformed ceremony".to_owned())?);
    let key = Hex(parse(peer)?
        .try_into()
        .map_err(|_| "a malformed peer key".to_owned())?);
    let grant = crate::adapters::peer_authority::Pairings::for_workspace(workspace)
        .grant(&ceremony)
        .map_err(|error| format!("the pairing record cannot be read ({error})"))?
        .filter(|grant| grant.state == GrantState::Pending && grant.key == key)
        .ok_or_else(|| "no pending pairing of that ceremony with that peer".to_owned())?;
    let _ = grant;
    let root = super::conversation_receiver::conversation_root(server, workspace, None)
        .map_err(|error| format!("{error:#}"))?;
    crate::adapters::conversation::consent::ConsentStore::at(root)
        .record(workspace, &ceremony, &key)
}

/// Whether this daemon will let `peer`'s conversation messages through, from the policy it
/// composes from (the profile it started with, and the pairing's own consent) and from whether
/// its transport carries conversation (`carries`: `None` while no transport is up yet, in which
/// case the pairing that brings it up composes conversation then). `Done`: it will.
/// `Rendered { failed: false }`: it will, with a condition. `Rendered { failed: true }`: it will
/// not, and the text says why.
fn conversation_state(
    workspace: &std::path::Path,
    selection: &crate::domain::models::profile::ProfileSelection,
    carries: Option<bool>,
    peer: &str,
) -> PeerOwnerOutcome {
    use crate::adapters::conversation::policy::{Accept, ConversationPolicy};
    let no = |text: &str| PeerOwnerOutcome::Rendered {
        text: text.to_owned(),
        failed: true,
    };
    let Ok(peer) = PeerId::parse(peer) else {
        return no("the peer is not a peer id");
    };
    let loaded = ConversationPolicy::load_selection(selection, workspace);
    if !loaded.valid {
        return no("your profile's conversation policy is invalid, so conversation stays off");
    }
    let policy = loaded.policy;
    if policy.profile_enabled() == Some(false) {
        return no("your profile sets enabled = false, which keeps conversation off");
    }
    let listed = policy.listed_rule(&peer);
    if listed.is_some_and(|rule| rule.accept == Accept::Refuse) {
        return no("your profile's rule for this peer refuses its messages");
    }
    if carries == Some(false) {
        return no(crate::infrastructure::runtime::peer_bridge::CONVERSATION_NOT_COMPOSED);
    }
    if policy.rule(&peer).is_none() {
        return no("the pairing's consent is not in effect");
    }
    match listed {
        Some(rule) if rule.accept == Accept::Hold => PeerOwnerOutcome::Rendered {
            text: "your profile's rule for this peer holds its messages for you, and the consent \
                   does not change that"
                .to_owned(),
            failed: false,
        },
        Some(rule) if !rule.agent_sends => PeerOwnerOutcome::Rendered {
            text: "your profile's rule for this peer does not let your agent send to it (its \
                   messages to you are let in)"
                .to_owned(),
            failed: false,
        },
        _ => PeerOwnerOutcome::Done,
    }
}

/// Whether `request` is a step of a pairing that may bring the peer transport up now: a
/// route step for a promoted pairing, the handoff of the **exact** current tuple, or the
/// proof probe of the exact live probe-only grant.
///
/// The exact tuple, never the alias: a successor's pairing, a revoke, or a state that
/// cannot be confirmed brings no transport up for a stale intent.
pub(super) fn may_bring_up(workspace: &std::path::Path, request: &PeerOwnerRequest) -> bool {
    use crate::adapters::peer_authority as authority;
    match request {
        PeerOwnerRequest::StageRoute { alias } => authority::is_paired(workspace, alias),
        PeerOwnerRequest::FinishProof { tuple } => authority::is_current(workspace, tuple),
        PeerOwnerRequest::PairProbe { tuple } => {
            authority::proving_grant(workspace, &tuple.ceremony)
                .is_ok_and(|grant| grant.is_some_and(|grant| grant.tuple() == *tuple))
        }
        _ => false,
    }
}

#[async_trait::async_trait]
impl PeerOwnerPort for LazyPeerOwner {
    /// This host's own identity once it exists; before it does, nothing has paired.
    fn principal(&self) -> Option<PeerId> {
        let dir = crate::infrastructure::paths::data_dir().ok()?;
        crate::adapters::rap::IdentityKeyStore::new(dir)
            .load()
            .ok()
            .map(|signer| signer.identity().peer_id.clone())
    }

    /// This owner is bound to the host's identity: when it cannot be loaded no
    /// request is served (`principal()` being `None` must not mean *any*).
    fn identity_required(&self) -> bool {
        true
    }

    async fn handle(&self, request: PeerOwnerRequest) -> PeerOwnerOutcome {
        // The consent of a pairing is recorded here, by the daemon: only it knows what its
        // session's tool commands could write, so only it makes the protected directory.
        if let PeerOwnerRequest::RecordConsent { ceremony, peer } = &request {
            let Some(server) = self.server.upgrade() else {
                return PeerOwnerOutcome::Refused {
                    reason: "the daemon is stopping".to_owned(),
                };
            };
            let (workspace, ceremony, peer) =
                (self.workspace.clone(), ceremony.clone(), peer.clone());
            return tokio::task::spawn_blocking(move || {
                match record_consent(&server, &workspace, &ceremony, &peer) {
                    Ok(()) => PeerOwnerOutcome::Done,
                    Err(reason) => PeerOwnerOutcome::Refused { reason },
                }
            })
            .await
            .unwrap_or(PeerOwnerOutcome::Unknown {
                reason: "the consent could not be recorded".to_owned(),
            });
        }
        // Asked with this daemon's own policy in hand; brings nothing up and changes nothing.
        if let PeerOwnerRequest::ConversationState { peer } = &request {
            let (workspace, selection) = (self.workspace.clone(), self.selection.clone());
            let carries = self.cell.get().map(|owner| owner.carries_conversation());
            let peer = peer.clone();
            return tokio::task::spawn_blocking(move || {
                conversation_state(&workspace, &selection, carries, &peer)
            })
            .await
            .unwrap_or(PeerOwnerOutcome::Unknown {
                reason: "the conversation state could not be read".to_owned(),
            });
        }
        if let Some(owner) = self.cell.get() {
            return owner.handle(request).await;
        }
        // Only a step of a pairing may bring the transport up, and it is judged before
        // anything is composed: a route step for a **promoted** pairing (matching key
        // and saved paired route joined to its pin), or the proof probe of a live
        // probe-only grant. An invalid alias or an expired grant binds nothing.
        // The questions read files under the roster lock, so they run on a blocking
        // thread, never on a runtime worker.
        let workspace = self.workspace.clone();
        let asked = request.clone();
        let allowed = tokio::task::spawn_blocking(move || may_bring_up(&workspace, &asked))
            .await
            .unwrap_or(false);
        if !allowed {
            return PeerOwnerOutcome::Refused {
                reason: match &request {
                    PeerOwnerRequest::StageRoute { alias } => format!(
                        "{alias} is not a confirmed pairing on this machine, so no peer \
                         transport was brought up. Nothing was sent."
                    ),
                    PeerOwnerRequest::FinishProof { tuple } => format!(
                        "{} is not a confirmed pairing on this machine, so no peer \
                         transport was brought up. Nothing was sent.",
                        tuple.alias
                    ),
                    PeerOwnerRequest::PairProbe { .. } => "No live pending pairing matches that \
                         request, so no peer transport was brought up. Nothing was sent."
                        .to_owned(),
                    _ => crate::adapters::cli::peer::probe::no_owner_text(),
                },
            };
        }
        match self.cell.get_or_try_init(|| self.compose()).await {
            Ok(owner) => owner.handle(request).await,
            Err(reason) => PeerOwnerOutcome::Refused {
                reason: format!(
                    "This daemon could not bring its peer transport up for the pairing \
                     ({reason}). Nothing was sent."
                ),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::peer_authority::PairJournal;
    use crate::domain::services::pairing::Hex;

    fn key(seed: u8) -> Hex<32> {
        Hex(ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
            .verifying_key()
            .to_bytes())
    }

    /// R5-262-02 (lazy bind): the transport is brought up for the **exact** tuple that is
    /// current, never for an alias. A pairing replaced by the same key through another relay
    /// leaves the predecessor's handoff intent refused; the successor's is accepted; and
    /// a roster that cannot be read, or a pairing that is gone, brings nothing up.
    #[test]
    fn a_stale_intent_does_not_bring_the_transport_up_and_the_current_one_does() {
        let dir = tempfile::tempdir().expect("dir");
        let journal = PairJournal::for_workspace(dir.path());
        let ask = |tuple: &crate::domain::services::pairing::AuthorityTuple| {
            may_bring_up(
                dir.path(),
                &PeerOwnerRequest::FinishProof {
                    tuple: tuple.clone(),
                },
            )
        };
        journal
            .begin_pending_routed(
                Hex([1; 16]),
                "srv",
                key(3),
                Some("https://relay-one.example/".to_owned()),
            )
            .expect("pending");
        journal.commit(&Hex([1; 16])).expect("promoted");
        let first = journal
            .grant(&Hex([1; 16]))
            .expect("read")
            .expect("grant")
            .tuple();
        assert!(ask(&first), "control: the current tuple brings it up");
        assert!(may_bring_up(
            dir.path(),
            &PeerOwnerRequest::StageRoute {
                alias: "srv".to_owned()
            }
        ));
        journal
            .begin_pending_routed(
                Hex([2; 16]),
                "srv",
                key(3),
                Some("https://relay-two.example/".to_owned()),
            )
            .expect("pending");
        journal.commit(&Hex([2; 16])).expect("replaced");
        let second = journal
            .grant(&Hex([2; 16]))
            .expect("read")
            .expect("grant")
            .tuple();
        assert!(
            !ask(&first),
            "a replaced pairing's intent (same alias, same key) brought the transport up"
        );
        assert!(ask(&second));
        std::fs::write(
            crate::infrastructure::paths::workspace_p2p_config_path(dir.path()),
            "{ not json",
        )
        .expect("damage");
        assert!(
            !ask(&second),
            "an unreadable roster brought the transport up"
        );
    }
}
