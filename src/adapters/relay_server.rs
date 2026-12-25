//! The embedded `iroh-relay` server behind `rustain relay serve` (Story
//! 18.4c-b, FR159).
//!
//! # The one composition, and why it is here rather than in the CLI
//!
//! [`spawn_relay`] is the **only** place rustain names `iroh_relay::server`
//! types. It is the front door for every keystone that needs a live relay:
//! constructing a `ServerConfig`/`RelayConfig`/`TlsConfig` inline in a test would
//! prove `iroh-relay` works, ⛔ not that rustain composes it.
//!
//! # Three `RelayConfig` types are in scope in this tree
//!
//! `crate::domain::models::relay` has the operator posture value types,
//! `iroh::RelayMap` has a client-side one, and `iroh_relay::server` has the
//! server one. The imports below alias the server types, exactly as iroh's own
//! downstream composition does, so a reader can never be in doubt which is meant.
//!
//! # Two landmines that are not obvious from the API
//!
//! 1. **Install the rustls `CryptoProvider` explicitly.** The process uses
//!    rustls + ring only; [`crate::adapters::pem_tls`] calls the shared installer
//!    before building the server config, including for library callers that
//!    do not run executable startup. MCP's provider-less reqwest requires the
//!    same default, installed by its own client constructor.
//! 2. **`Server::shutdown` consumes `self`.** The shutdown path must therefore
//!    OWN the `Server`: ⛔ not an `Arc<Server>`, ⛔ not a clone. An
//!    implementation that parks the server behind a shared handle and shuts it
//!    down from a signal task does not compile. [`serve`] takes it by value.
//!
//! # ⛔ Certificates are operator-supplied, and only operator-supplied
//!
//! `CertConfig` offers exactly two variants and there is no self-signed one.
//! This cut ships `Manual` only: `CertConfig::LetsEncrypt` performs outbound ACME
//! to a third party **by construction**, and FR159-a says the set of relay hosts
//! this process contacts is exactly the set the operator configured — an ACME
//! directory is not in that set. `DF-18-4c-b-ACME` carries the automatic-renewal
//! path. ⚠ Note what that does and does not buy: `tokio-rustls-acme` is compiled
//! and linked unconditionally with the `server` feature, so the honest claim is
//! that **no code path here constructs it**, ⛔ not that the ACME client is
//! absent from the binary.

use iroh_relay::server::{
    CertConfig, QuicConfig as RelayServerQuicConfig, RelayConfig as RelayServerConfig, Server,
    ServerConfig as RelayServerServerConfig, TlsConfig as RelayServerTlsConfig,
};

use crate::adapters::cli::relay::serve::{Admission, ServePlan};
use crate::adapters::relay_admission::{RefusalReporter, RootRefusal, WorkspaceAdmission};

/// A relay that could not be composed or could not start.
#[derive(Debug)]
pub enum RelayServerError {
    /// The PEM pair the operator named could not become a server config.
    Certificate(crate::adapters::pem_tls::PemTlsError),
    /// `iroh-relay` refused to start, usually because a socket was taken.
    Spawn(String),
    /// The admission workspace is not a root this relay can trust.
    Admission(RootRefusal),
}

impl std::fmt::Display for RelayServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Certificate(error) => write!(f, "{error}"),
            Self::Spawn(reason) => write!(f, "{reason}"),
            Self::Admission(refusal) => write!(f, "{refusal}"),
        }
    }
}

impl std::error::Error for RelayServerError {}

/// How the serve loop ended.
///
/// ⚑ The distinction is the whole point: systemd's `Restart=on-failure` fires on
/// a non-zero exit, so a relay that terminated on its own must not look like a
/// clean stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayExit {
    /// The operator stopped it: `SIGINT` (Ctrl-C), measured to exit `0`.
    ///
    /// ⚠ **`SIGTERM` is NOT handled and this variant is not reached for it** —
    /// `tokio::signal::ctrl_c()` is `SIGINT` only, so `systemctl stop` kills the
    /// process by default disposition instead of running the graceful path. That
    /// is correct for the shipped unit, because systemd does not apply
    /// `Restart=on-failure` to a stop it requested itself — but ⛔ do not write
    /// that this variant covers `SIGTERM`, and ⛔ do not conclude the graceful
    /// shutdown below runs on `systemctl stop`. It does not.
    Cancelled,
    /// The relay's own supervisor finished first — an internal failure, or no
    /// services were enabled. ⚠ `PT-13` never mentions this case, and it matters
    /// *precisely because* rustain-side supervision defers: a relay that dies on
    /// its own must exit non-zero, and ⛔ must not hang waiting for a Ctrl-C
    /// that will never come.
    RelayStopped,
}

impl RelayExit {
    /// The process exit code this ending deserves.
    #[must_use]
    pub fn code(self) -> i32 {
        match self {
            Self::Cancelled => 0,
            Self::RelayStopped => 1,
        }
    }
}

/// Compose the `ServerConfig` this plan describes.
///
/// ⛔ `ServerConfig` is `#[non_exhaustive]`, so a struct literal — including a
/// `..Default::default()` functional update — does not compile downstream
/// (E0639). `::default()` plus field assignment is the only shape available, and
/// `RelayConfig::new` / `TlsConfig::new` have no `Default` at all.
pub fn build_server_config(plan: &ServePlan) -> Result<RelayServerServerConfig, RelayServerError> {
    let mut config = RelayServerServerConfig::default();
    let mut relay = RelayServerConfig::new(plan.http_addr);

    if let Some(tls) = plan.tls.as_ref() {
        let server_config = crate::adapters::pem_tls::load_server_tls_config(&tls.cert, &tls.key)
            .map_err(RelayServerError::Certificate)?;
        relay.tls = Some(RelayServerTlsConfig::new(
            tls.https_addr,
            // ⛔ `CertConfig` is `#[non_exhaustive]` as an enum, so a `match` on
            // it needs a `_` arm — but its VARIANTS are not, so this one is
            // constructible downstream.
            CertConfig::Manual { server_config },
        ));
        // ⚑ Address discovery is served whenever TLS is, ⛔ never left dead: the
        // client's `RelayMap` fills in the default discovery port for every URL
        // it is given, so a relay with this unset degrades public-address
        // discovery — hole-punching with it — for every peer that configures it.
        // The server config is inherited from `RelayConfig::tls` above.
        config.quic = Some(RelayServerQuicConfig::new(tls.quic_addr));
    } else {
        // ⚑ Mechanical, ⛔ not a choice: `QuicConfig` inherits
        // `RelayConfig::tls`, and spawning without one fails
        // `QuicSpawnError::TlsNotConfigured`.
        config.quic = None;
    }

    // ⚑ Who the relay carries is the operator's explicit choice (Story 26.1).
    // `--open` keeps upstream's `AllowAll` and the operator copy says so; the
    // admission workspace installs the roster-backed hook, and an unsafe root
    // refuses here, before a socket is bound. ⛔ `RelayConfig::new` installs
    // `AllowAll`, so a plan can never reach this point with the default
    // silently still in place: `ServePlan` has no third state.
    match &plan.admission {
        Admission::Open => {}
        Admission::Workspace(root) => {
            crate::adapters::relay_admission::validate_root(root)
                .map_err(RelayServerError::Admission)?;
            relay.access = std::sync::Arc::new(WorkspaceAdmission::new(
                root.clone(),
                RefusalReporter::stderr(),
            ));
        }
    }
    config.relay = Some(relay);
    Ok(config)
}

/// Where a run-scoped relay listens and who hears what it refuses. The default is what
/// `relay pair-local` has always used: loopback, an OS-chosen port for each of the three
/// listeners, refusals on the operator's stderr. A run that must bring its relay back
/// on the addresses it published fixes them with [`ScopedRelay::listening_on`].
#[cfg(all(feature = "p2p", target_os = "linux"))]
#[derive(Debug, Clone)]
pub struct ScopedRelay {
    /// The plain HTTP listener (the captive-portal service).
    pub http: std::net::SocketAddr,
    /// The TLS listener the relay URL names.
    pub https: std::net::SocketAddr,
    /// The UDP address-discovery listener.
    pub quic: std::net::SocketAddr,
    /// Where admission refusals are reported.
    pub reporter: std::sync::Arc<RefusalReporter>,
}

#[cfg(all(feature = "p2p", target_os = "linux"))]
impl Default for ScopedRelay {
    fn default() -> Self {
        let loopback = std::net::SocketAddr::from(([127, 0, 0, 1], 0));
        Self {
            http: loopback,
            https: loopback,
            quic: loopback,
            reporter: RefusalReporter::stderr(),
        }
    }
}

#[cfg(all(feature = "p2p", target_os = "linux"))]
impl ScopedRelay {
    /// The addresses `server` actually bound, with `reporter`: what a restart must bind
    /// again. `None` when the server lacks one of the three listeners.
    #[must_use]
    pub fn listening_on(
        server: &Server,
        reporter: std::sync::Arc<RefusalReporter>,
    ) -> Option<Self> {
        Some(Self {
            http: server.http_addr()?,
            https: server.https_addr()?,
            quic: server.quic_addr()?,
            reporter,
        })
    }

    /// Whether `server` listens on exactly these addresses.
    #[must_use]
    pub fn is_bound_by(&self, server: &Server) -> bool {
        server.http_addr() == Some(self.http)
            && server.https_addr() == Some(self.https)
            && server.quic_addr() == Some(self.quic)
    }
}

/// A run-scoped relay for `relay pair-local` (Story 26.2, ADR-26-2-01
/// Amendment 1) on the addresses and with the refusal reporter of `plan`: TLS from the
/// run's in-memory certificate and the one admission root of this run. It is the same
/// admission hook as `relay serve --admission-workspace`, and the root is validated by
/// the same descriptor walk before a socket is bound. "Scoped" means loopback: an
/// address of `plan` that is not a loopback address is refused before anything is
/// bound, so a plan can never put the run's certificate on a wider listener.
#[cfg(all(feature = "p2p", target_os = "linux"))]
pub async fn spawn_scoped_relay_at(
    root: &std::path::Path,
    tls: rustls::ServerConfig,
    plan: &ScopedRelay,
) -> Result<Server, RelayServerError> {
    if ![plan.http, plan.https, plan.quic]
        .iter()
        .all(|addr| addr.ip().is_loopback())
    {
        return Err(RelayServerError::Spawn(
            "a run's relay listens on loopback only".to_owned(),
        ));
    }
    crate::adapters::relay_admission::validate_root(root).map_err(RelayServerError::Admission)?;
    let mut config = RelayServerServerConfig::default();
    let mut relay = RelayServerConfig::new(plan.http);
    relay.tls = Some(RelayServerTlsConfig::new(
        plan.https,
        CertConfig::Manual { server_config: tls },
    ));
    config.quic = Some(RelayServerQuicConfig::new(plan.quic));
    relay.access = std::sync::Arc::new(WorkspaceAdmission::new(
        root.to_path_buf(),
        std::sync::Arc::clone(&plan.reporter),
    ));
    config.relay = Some(relay);
    Server::spawn(config)
        .await
        .map_err(|error| RelayServerError::Spawn(error.to_string()))
}

/// Start the relay this plan describes.
///
/// The production entry, and the front door for keystones. ⛔ The forbidden
/// bypass is an inline `ServerConfig` in a test.
pub async fn spawn_relay(plan: &ServePlan) -> Result<Server, RelayServerError> {
    let config = build_server_config(plan)?;
    Server::spawn(config)
        .await
        .map_err(|error| RelayServerError::Spawn(error.to_string()))
}

/// Run until the operator stops it or the relay stops itself.
///
/// ⚑ `server` is taken **by value** because `Server::shutdown(self)` consumes
/// it. The structure is upstream's own: own the server here, select on the
/// shutdown signal against `join()`, then shut down.
///
/// ⚠ On the `join()` arm the supervisor has already been awaited to completion,
/// so `shutdown()` must **not** be called — awaiting the same handle twice
/// panics. Dropping the `Server` stops it, which is all that is left to do.
pub async fn serve<S>(mut server: Server, shutdown: S) -> RelayExit
where
    S: Future<Output = ()>,
{
    enum First {
        Cancelled,
        Stopped,
    }
    let first = {
        let shutdown = std::pin::pin!(shutdown);
        tokio::select! {
            () = shutdown => First::Cancelled,
            _ = server.join() => First::Stopped,
        }
    };
    match first {
        First::Cancelled => {
            // Awaited to completion, exactly once, before returning: NFR24's
            // < 5 s budget is a failure deadline, ⛔ not the property.
            if let Err(error) = server.shutdown().await {
                tracing::warn!(%error, "the relay did not stop cleanly");
            }
            RelayExit::Cancelled
        }
        First::Stopped => {
            drop(server);
            RelayExit::RelayStopped
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relay_that_stops_itself_exits_non_zero() {
        // ⚑ THE MUTANT THIS PAIR EXISTS FOR: return zero on the `join()` arm and
        // a dead relay looks like a clean stop, so `Restart=on-failure` never
        // fires and the host silently stops carrying traffic.
        assert_eq!(RelayExit::RelayStopped.code(), 1);
        assert_eq!(RelayExit::Cancelled.code(), 0);
    }
}
