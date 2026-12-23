//! Daemon wiring of same-user session discovery (Story 27.1, ADR-27-1-01).
//!
//! Present only when the daemon was launched with `RUSTAIN_LOCAL_SESSIONS=1`.
//! Without it nothing here runs: no registration, no listener, no tool.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;

use super::server::AttachServer;
use crate::adapters::local_sessions::MAX_MESH_HANDLERS;
use crate::adapters::local_sessions::SessionsBinding;
use crate::adapters::local_sessions::registry::{self, Incarnation, Publication};
use crate::adapters::local_sessions::server::{MeshListener, StatusSource};
use crate::adapters::local_sessions::wire::SessionState;

/// The daemon's discovery identity for this process start, minted before the
/// tool set is composed so the tool can mark its own row. Holds no I/O.
pub(super) struct Plan {
    incarnation: Arc<Incarnation>,
    base: PathBuf,
}

impl Plan {
    /// `None` unless the operator's launch environment opted in. An unusable
    /// registry location is an error, never a silent fallback.
    pub(super) fn from_launch_environment() -> Result<Option<Self>> {
        if !crate::adapters::local_sessions::opt_in_enabled() {
            return Ok(None);
        }
        let base = registry::base_path()
            .context("RUSTAIN_LOCAL_SESSIONS=1 needs a usable session registry location")?;
        Ok(Some(Self {
            incarnation: Arc::new(Incarnation::new()),
            base,
        }))
    }

    /// What the tool set needs to register `list_sessions`.
    pub(super) fn binding(&self) -> SessionsBinding {
        SessionsBinding {
            base: self.base.clone(),
            selector: self.incarnation.selector(),
        }
    }

    /// Bind the private listener, serve it, then publish the registration last.
    /// A refusal (unsafe registry, bind failure) stops the daemon from starting.
    pub(super) fn start(self, server: Arc<AttachServer>) -> Result<LocalSessions> {
        let (publication, listener) = Publication::create(&self.base, &self.incarnation)
            .context("RUSTAIN_LOCAL_SESSIONS=1: refusing to publish this session")?;
        let source = Arc::new(TurnOwnerStatus {
            server,
            one_probe_at_a_time: tokio::sync::Mutex::new(()),
        });
        let mut mesh = MeshListener::spawn(
            listener,
            self.incarnation.clone(),
            source,
            Arc::new(tokio::sync::Semaphore::new(MAX_MESH_HANDLERS)),
        );
        if let Err(error) = publication.publish(&self.incarnation, std::process::id()) {
            mesh.stop();
            return Err(anyhow::Error::from(error)
                .context("RUSTAIN_LOCAL_SESSIONS=1: could not publish this session"));
        }
        tracing::info!("local session discovery is on for this daemon");
        Ok(LocalSessions { mesh, publication })
    }
}

/// A published daemon presence and the listener serving it.
pub(super) struct LocalSessions {
    mesh: MeshListener,
    publication: Publication,
}

impl LocalSessions {
    /// Graceful exit: withdraw presence first so no new lister selects this
    /// daemon, then stop serving.
    pub(super) async fn shutdown(mut self) {
        self.publication.withdraw();
        self.mesh.shutdown().await;
    }
}

/// `busy` exactly while a turn owns the daemon's turn mutex.
struct TurnOwnerStatus {
    server: Arc<AttachServer>,
    /// The probe briefly takes the turn mutex, so concurrent probes would read
    /// one another as busy.
    one_probe_at_a_time: tokio::sync::Mutex<()>,
}

#[async_trait]
impl StatusSource for TurnOwnerStatus {
    async fn state(&self) -> SessionState {
        let _probe = self.one_probe_at_a_time.lock().await;
        if self.server.turn_owner_busy() {
            SessionState::Busy
        } else {
            SessionState::Idle
        }
    }
}
