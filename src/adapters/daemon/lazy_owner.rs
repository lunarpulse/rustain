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
    task: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl LazyPeerOwner {
    pub(super) fn new(
        server: &Arc<AttachServer>,
        workspace: &std::path::Path,
        shutdown: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            cell: tokio::sync::OnceCell::new(),
            server: Arc::downgrade(server),
            workspace: workspace.to_path_buf(),
            shutdown,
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
        let listener = super::compose_p2p_listener(
            &self.workspace,
            handler,
            signer.transport_secret_key_bytes(),
            self.shutdown.child_token(),
        )
        .await
        .map_err(|error| format!("{error:#}"))?;
        tracing::info!(
            address = listener.address,
            "pairing composed this daemon's peer transport"
        );
        *self.task.lock() = Some(listener.task);
        Ok(Arc::new(TransportOwner::new(
            listener.transport,
            self.workspace.clone(),
            signer,
        )))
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
        let allowed = tokio::task::spawn_blocking(move || {
            use crate::adapters::peer_authority as authority;
            match &asked {
                PeerOwnerRequest::StageRoute { alias } => authority::is_paired(&workspace, alias),
                // The exact tuple, never the alias: a successor's pairing, a revoke, or a
                // state that cannot be confirmed brings no transport up for a stale intent.
                PeerOwnerRequest::FinishProof { tuple } => authority::is_current(&workspace, tuple),
                PeerOwnerRequest::PairProbe { tuple } => {
                    authority::proving_grant(&workspace, &tuple.ceremony)
                        .is_ok_and(|grant| grant.is_some_and(|grant| grant.tuple() == *tuple))
                }
                _ => false,
            }
        })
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
