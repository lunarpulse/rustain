//! The daemon's transport owner, composed the moment a pairing needs it (Story
//! 26.2, ADR-26-2-01 §5: "activate or reconfigure the existing daemon in place").
//!
//! A workspace that never enabled `listen` in `.rustain/p2p.json` has no peer
//! transport, and a first pairing must not need a restart or a roster edit first.
//! This owner is installed on every daemon that can pair. It answers nothing
//! until a transport exists; the one request that brings one into being is
//! `StageRoute` for an alias that already has a confirmed pairing route on disk
//! (the owner itself refuses anything else), which composes the transport exactly
//! as the configured listener would, once. A daemon that never pairs composes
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
        // Only a route step for a confirmed pairing may bring the transport up.
        if !matches!(request, PeerOwnerRequest::StageRoute { .. }) {
            return PeerOwnerOutcome::Refused {
                reason: crate::adapters::cli::peer::probe::no_owner_text(),
            };
        }
        // Judged before anything is composed: the alias must be a confirmed pairing
        // whose pin is in the roster now. An invalid alias binds nothing.
        let PeerOwnerRequest::StageRoute { alias } = &request else {
            unreachable!("only a route step reaches here");
        };
        if !crate::adapters::pair_journal::PairJournal::for_workspace(&self.workspace)
            .paired_route_ready(alias)
        {
            return PeerOwnerOutcome::Refused {
                reason: format!(
                    "{alias} is not a confirmed pairing on this machine, so no peer transport \
                     was brought up. Nothing was sent."
                ),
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
