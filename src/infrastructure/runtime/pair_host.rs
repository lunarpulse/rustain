//! The host side of a pairing (Story 26.2, ADR-26-2-01): what turns "this
//! workspace, this link" into a running [`Session`], for the terminal, the local
//! TUI and the daemon alike.
//!
//! * [`issuer_env`] / [`presenter_env`] compose the key, the trust scope, the
//!   registrar requester, the relay and the transport owner. They decide **which
//!   origins this process may talk to**: a joined local run reaches its own
//!   registrar and nothing else; otherwise the normal roots apply and a private
//!   (loopback, LAN) relay is reachable only when the operator named it in
//!   `.rustain/relay.json`.
//! * [`PairHost`] keeps the one live pairing of a host and is the only place a
//!   pasted link is read. The link is parsed, handed to the session once, and kept
//!   by nothing: the host holds the session's views and commands, never the text.
//! * [`IpcOwner`] and [`InProcessOwner`] are the two ways a session reaches the
//!   transport owner: over the daemon's local IPC (terminal, local TUI) or directly
//!   (the daemon itself).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ed25519_dalek::SigningKey;
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::adapters::cli::relay::pair_local::process_scope;
use crate::adapters::daemon::protocol::{PeerOwnerOutcome, PeerOwnerRequest};
use crate::adapters::daemon::server::PeerOwnerPort;
use crate::adapters::pair_rendezvous::Rendezvous;
use crate::adapters::pair_session::{
    Command, ConversationVerdict, HandOff, OwnerPort, OwnerProof, ProofRequest, Readiness, Session,
    SessionEnv, relay_label,
};
use crate::adapters::pair_tls::TlsScope;
use crate::adapters::pair_wire::{LinkError, PairLink, canonical_origin};
use crate::domain::models::{PairEnding, PairView, PeerId, RelayConfigState, RelayMode};
use crate::domain::services::pairing::{AuthorityTuple, CeremonyId, PublicKey};
use crate::infrastructure::runtime::peer_bridge::{OwnerCallError, owner_call};

/// This host's identity key, the same one the peer transport signs with.
fn host_key() -> Result<SigningKey, String> {
    let dir = crate::infrastructure::paths::data_dir().map_err(|error| error.to_string())?;
    let signer = crate::adapters::rap::IdentityKeyStore::new(dir)
        .load_or_generate()
        .map_err(|error| format!("this host's identity key could not be loaded ({error})"))?;
    Ok(SigningKey::from_bytes(&signer.transport_secret_key_bytes()))
}

/// This host's public endpoint ID (64 hex characters): what an operator delegates as
/// `--issuer`. Public, not a secret.
pub fn host_public_id() -> Result<String, String> {
    host_key().map(|key| hex::encode(key.verifying_key().to_bytes()))
}

/// The origins of the relays the operator named in `.rustain/relay.json`.
fn configured_origins(workspace: &Path) -> Vec<String> {
    let state = crate::adapters::relay_config::load_workspace_relay_config(
        &crate::infrastructure::paths::workspace_relay_config_path(workspace),
    );
    match state {
        RelayConfigState::Present(RelayMode::Configured { urls }) => urls
            .iter()
            .filter_map(|url| url::Url::parse(url).ok())
            .map(|url| url.origin().ascii_serialization())
            .collect(),
        _ => Vec::new(),
    }
}

/// The trust scope, the private-address allowance and the relay URL for `origin`.
fn scope_for(workspace: &Path, origin: &str) -> Result<(TlsScope, bool, String), String> {
    if let Some(scope) = process_scope() {
        scope
            .permit_registrar(origin)
            .map_err(|refusal| refusal.statement())?;
        return Ok((scope.tls.clone(), true, scope.relay_url.clone()));
    }
    let private_ok = configured_origins(workspace)
        .iter()
        .any(|named| named == origin);
    Ok((TlsScope::Normal, private_ok, format!("{origin}/")))
}

/// The session environment for the server that mints a link.
pub fn issuer_env(workspace: &Path, owner: Arc<dyn OwnerPort>) -> Result<SessionEnv, String> {
    let origin = match process_scope() {
        Some(scope) => scope.registrar_origin.clone(),
        None => configured_origins(workspace)
            .into_iter()
            .next()
            .and_then(|origin| canonical_origin(&origin))
            .ok_or_else(|| {
                "this server has no relay configured, so there is nothing to pair through. Name \
                 the relay in .rustain/relay.json first. Nothing was made."
                    .to_owned()
            })?,
    };
    env_for(workspace, &origin, owner)
}

/// The session environment for the endpoint that read `link`.
pub fn presenter_env(
    workspace: &Path,
    link: &PairLink,
    owner: Arc<dyn OwnerPort>,
) -> Result<SessionEnv, String> {
    env_for(workspace, &link.origin, owner)
}

fn env_for(
    workspace: &Path,
    origin: &str,
    owner: Arc<dyn OwnerPort>,
) -> Result<SessionEnv, String> {
    let (tls, allow_private, relay_url) = scope_for(workspace, origin)?;
    let rendezvous = Rendezvous::new(origin, tls, allow_private)
        .map_err(|_| "the link names an origin this build will not contact.".to_owned())?;
    Ok(SessionEnv {
        workspace: workspace.to_path_buf(),
        key: host_key()?,
        rendezvous,
        relay_url,
        owner,
    })
}

fn request_of(request: &ProofRequest) -> PeerOwnerRequest {
    PeerOwnerRequest::PairProbe {
        tuple: request.tuple.clone(),
    }
}

/// The owner's answer as evidence: a proof is accepted only when it names the very
/// tuple that was asked about (the journal checks the stored grant again at
/// promotion); every other answer is "not yet", with its words. The evidence is a
/// candidate for the tuple's route revision, never proof that revision is committed.
fn proof_of(
    request: &ProofRequest,
    outcome: Result<PeerOwnerOutcome, OwnerCallError>,
) -> OwnerProof {
    match outcome {
        Ok(PeerOwnerOutcome::Proved {
            tuple,
            relay,
            rtt_ms,
        }) => {
            if *tuple != request.tuple {
                return OwnerProof::NotYet("the owner answered for another pairing".to_owned());
            }
            OwnerProof::Proved {
                tuple: *tuple,
                relay,
                rtt_ms,
            }
        }
        Ok(PeerOwnerOutcome::Rendered { text, .. }) => OwnerProof::NotYet(text),
        Ok(PeerOwnerOutcome::Refused { reason } | PeerOwnerOutcome::Unknown { reason }) => {
            OwnerProof::NotYet(reason)
        }
        Ok(
            PeerOwnerOutcome::Done
            | PeerOwnerOutcome::Handed { .. }
            | PeerOwnerOutcome::Submitted { .. }
            | PeerOwnerOutcome::Events { .. },
        ) => OwnerProof::NotYet("the owner answered no probe".to_owned()),
        Err(OwnerCallError::NoDaemon) => OwnerProof::NoOwner,
        Err(OwnerCallError::Failed(reason)) => OwnerProof::NotYet(reason),
    }
}

/// The owner's answer to a handoff: `Done` only when it acknowledges **exactly** this
/// tuple; a refusal is a refusal, and a lost or unreadable reply is *unknown* (the
/// owner may have acted), never a refusal.
fn handed_off(
    outcome: Result<PeerOwnerOutcome, OwnerCallError>,
    tuple: &AuthorityTuple,
) -> HandOff {
    match outcome {
        Ok(PeerOwnerOutcome::Handed {
            tuple: acknowledged,
        }) if *acknowledged == *tuple => HandOff::Done,
        Ok(PeerOwnerOutcome::Handed { .. }) => {
            HandOff::Refused("the owner acknowledged another pairing".to_owned())
        }
        Ok(PeerOwnerOutcome::Refused { reason }) => HandOff::Refused(reason),
        Ok(_) => HandOff::Unknown("the owner answered something else".to_owned()),
        Err(OwnerCallError::NoDaemon) => {
            HandOff::Refused("no rustain daemon is running".to_owned())
        }
        Err(OwnerCallError::Failed(reason)) => HandOff::Unknown(reason),
    }
}

/// The owner's answer to "will you let this peer's conversation through": `None` when it did
/// not say (an older daemon does not know the question, or none runs).
fn verdict_of(outcome: Result<PeerOwnerOutcome, OwnerCallError>) -> Option<ConversationVerdict> {
    match outcome {
        Ok(PeerOwnerOutcome::Done) => Some(ConversationVerdict::On),
        Ok(PeerOwnerOutcome::Rendered {
            text,
            failed: false,
        }) => Some(ConversationVerdict::Limited(text)),
        Ok(PeerOwnerOutcome::Rendered { text, failed: true }) => {
            Some(ConversationVerdict::NotOn(text))
        }
        _ => None,
    }
}

fn consent_request(ceremony: &CeremonyId, peer: &PublicKey) -> PeerOwnerRequest {
    PeerOwnerRequest::RecordConsent {
        ceremony: hex::encode(ceremony.0),
        peer: hex::encode(peer.0),
    }
}

/// The owner's answer to a consent record: recorded, or why not.
fn consent_of(outcome: Result<PeerOwnerOutcome, OwnerCallError>) -> Result<(), String> {
    match outcome {
        Ok(PeerOwnerOutcome::Done) => Ok(()),
        Ok(PeerOwnerOutcome::Refused { reason } | PeerOwnerOutcome::Unknown { reason }) => {
            Err(reason)
        }
        Ok(_) => Err("the daemon answered something else".to_owned()),
        Err(OwnerCallError::NoDaemon) => Err("no rustain daemon is running".to_owned()),
        Err(OwnerCallError::Failed(reason)) => Err(reason),
    }
}

fn state_request(peer: &PeerId) -> PeerOwnerRequest {
    PeerOwnerRequest::ConversationState {
        peer: peer.as_str().to_owned(),
    }
}

/// The owner's answer to "do you hold this tuple's route".
fn readiness_of(
    outcome: Result<PeerOwnerOutcome, OwnerCallError>,
    tuple: &AuthorityTuple,
) -> Readiness {
    match outcome {
        Ok(PeerOwnerOutcome::Handed { tuple: held }) if *held == *tuple => Readiness::Ready,
        Ok(PeerOwnerOutcome::Refused { reason }) => Readiness::NotInstalled(reason),
        Ok(PeerOwnerOutcome::Unknown { reason }) => Readiness::Unknown(reason),
        Ok(_) => Readiness::Unknown("the owner answered something else".to_owned()),
        Err(OwnerCallError::NoDaemon) => {
            Readiness::NotInstalled("no rustain daemon is running".to_owned())
        }
        Err(OwnerCallError::Failed(reason)) => Readiness::Unknown(reason),
    }
}

/// The transport owner reached over the daemon's local IPC: the terminal and the
/// local TUI have no transport of their own and never bind one.
pub struct IpcOwner {
    workspace: PathBuf,
    runtime: Handle,
    /// Test builds: the socket and identity the preflight attaches with, for a real
    /// daemon-protocol peer in a temporary directory (production names them from the
    /// workspace and the host).
    #[cfg(test)]
    endpoint: Option<(PathBuf, crate::adapters::rap::AgentSigner)>,
}

impl IpcOwner {
    /// An owner for `workspace`, driven from a plain thread through `runtime`.
    #[must_use]
    pub fn new(workspace: PathBuf, runtime: Handle) -> Self {
        Self {
            workspace,
            runtime,
            #[cfg(test)]
            endpoint: None,
        }
    }

    /// The real owner transport, attached over `socket` as `signer` (test builds).
    #[cfg(test)]
    pub(crate) fn over_socket(
        workspace: PathBuf,
        runtime: Handle,
        socket: PathBuf,
        signer: crate::adapters::rap::AgentSigner,
    ) -> Self {
        Self {
            workspace,
            runtime,
            endpoint: Some((socket, signer)),
        }
    }

    /// The preflight's attach: the workspace's own daemon socket and the host's identity.
    async fn observe(
        &self,
    ) -> Result<
        (
            tokio::net::unix::OwnedReadHalf,
            tokio::net::unix::OwnedWriteHalf,
        ),
        crate::adapters::daemon::attach_client::OneShotAttachError,
    > {
        #[cfg(test)]
        if let Some((socket, signer)) = &self.endpoint {
            return crate::adapters::daemon::attach_client::attach_one_shot_observer_at(
                socket, signer,
            )
            .await;
        }
        crate::adapters::daemon::attach_client::attach_one_shot_observer(&self.workspace).await
    }
}

impl OwnerPort for IpcOwner {
    fn preflight(&self) -> Result<(), String> {
        use crate::adapters::daemon::attach_client::OneShotAttachError;
        // A real attach to the running agent: the exact-version handshake is the
        // compatibility check, made against the actual owner transport. No agent running
        // is not an *incompatible* one: that case keeps its own ending at the proof step
        // (`NoOwner`), as before.
        match self.runtime.block_on(self.observe()) {
            Ok(_) | Err(OneShotAttachError::NoDaemon) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    fn prove(&self, request: &ProofRequest) -> OwnerProof {
        proof_of(
            request,
            self.runtime
                .block_on(owner_call(&self.workspace, request_of(request))),
        )
    }

    fn end_proof(&self, tuple: &AuthorityTuple) {
        let request = PeerOwnerRequest::EndProof {
            tuple: tuple.clone(),
        };
        let _ = self.runtime.block_on(owner_call(&self.workspace, request));
    }

    fn hand_off(&self, tuple: &AuthorityTuple) -> HandOff {
        let request = PeerOwnerRequest::FinishProof {
            tuple: tuple.clone(),
        };
        handed_off(
            self.runtime.block_on(owner_call(&self.workspace, request)),
            tuple,
        )
    }

    fn record_consent(&self, ceremony: &CeremonyId, peer: &PublicKey) -> Result<(), String> {
        consent_of(
            self.runtime
                .block_on(owner_call(&self.workspace, consent_request(ceremony, peer))),
        )
    }

    fn conversation_verdict(&self, peer: &PeerId) -> Option<ConversationVerdict> {
        verdict_of(
            self.runtime
                .block_on(owner_call(&self.workspace, state_request(peer))),
        )
    }

    fn ready(&self, tuple: &AuthorityTuple) -> Readiness {
        let request = PeerOwnerRequest::Ready {
            tuple: tuple.clone(),
        };
        readiness_of(
            self.runtime.block_on(owner_call(&self.workspace, request)),
            tuple,
        )
    }
}

/// The daemon's own transport owner, called directly.
pub struct InProcessOwner {
    owner: Arc<dyn PeerOwnerPort>,
    runtime: Handle,
}

impl InProcessOwner {
    /// Wrap the daemon's owner.
    #[must_use]
    pub fn new(owner: Arc<dyn PeerOwnerPort>, runtime: Handle) -> Self {
        Self { owner, runtime }
    }
}

impl OwnerPort for InProcessOwner {
    fn preflight(&self) -> Result<(), String> {
        // The daemon's own owner, in this process: always this build.
        Ok(())
    }

    fn prove(&self, request: &ProofRequest) -> OwnerProof {
        proof_of(
            request,
            Ok(self
                .runtime
                .block_on(self.owner.handle(request_of(request)))),
        )
    }

    fn end_proof(&self, tuple: &AuthorityTuple) {
        let request = PeerOwnerRequest::EndProof {
            tuple: tuple.clone(),
        };
        let _ = self.runtime.block_on(self.owner.handle(request));
    }

    fn hand_off(&self, tuple: &AuthorityTuple) -> HandOff {
        let request = PeerOwnerRequest::FinishProof {
            tuple: tuple.clone(),
        };
        handed_off(Ok(self.runtime.block_on(self.owner.handle(request))), tuple)
    }

    fn record_consent(&self, ceremony: &CeremonyId, peer: &PublicKey) -> Result<(), String> {
        consent_of(Ok(self
            .runtime
            .block_on(self.owner.handle(consent_request(ceremony, peer)))))
    }

    fn conversation_verdict(&self, peer: &PeerId) -> Option<ConversationVerdict> {
        verdict_of(Ok(self
            .runtime
            .block_on(self.owner.handle(state_request(peer)))))
    }

    fn ready(&self, tuple: &AuthorityTuple) -> Readiness {
        let request = PeerOwnerRequest::Ready {
            tuple: tuple.clone(),
        };
        readiness_of(Ok(self.runtime.block_on(self.owner.handle(request))), tuple)
    }
}

/// The one pairing a host is running. Reading a link replaces nothing: a second
/// link while one is live is refused, so a stolen link cannot displace the
/// operator's own pairing.
pub struct PairHost {
    workspace: PathBuf,
    owner: Arc<dyn OwnerPort>,
    live: parking_lot::Mutex<Option<Session>>,
    /// This host's own identity, once it has been read (an identity that does not
    /// exist yet is never created by asking; see [`PairPort::principal`]).
    principal: parking_lot::Mutex<Option<PeerId>>,
}

impl PairHost {
    /// A host for `workspace` reaching its transport through `owner`.
    #[must_use]
    pub fn new(workspace: PathBuf, owner: Arc<dyn OwnerPort>) -> Self {
        Self {
            workspace,
            owner,
            live: parking_lot::Mutex::new(None),
            principal: parking_lot::Mutex::new(None),
        }
    }

    /// Read a pasted link token and start presenting it. The token is parsed here
    /// and nowhere else; on any refusal the ending says why, and nothing was
    /// claimed unless it says so.
    pub fn open(&self, token: &str) -> Result<(), PairEnding> {
        let mut live = self.live.lock();
        if live
            .as_ref()
            .is_some_and(|session| !session.view().is_final())
        {
            return Err(PairEnding::Failed {
                detail: "A pairing is already in progress on this machine.".to_owned(),
            });
        }
        let link = PairLink::parse(token).map_err(|error| match error {
            LinkError::Version => PairEnding::Version,
            LinkError::NotALink | LinkError::Invalid => PairEnding::Invalid,
        })?;
        let env = presenter_env(&self.workspace, &link, Arc::clone(&self.owner))
            .map_err(|detail| PairEnding::Failed { detail })?;
        *live = Some(Session::present(env, link));
        Ok(())
    }

    /// The current pairing's view, if any.
    #[must_use]
    pub fn view(&self) -> Option<PairView> {
        self.live.lock().as_ref().map(Session::view)
    }

    /// A receiver for changes to the current pairing's view.
    #[must_use]
    pub fn subscribe(&self) -> Option<watch::Receiver<PairView>> {
        self.live.lock().as_ref().map(Session::subscribe)
    }

    /// Pass a person's act to the current pairing.
    pub fn command(&self, command: Command) -> bool {
        self.live
            .lock()
            .as_ref()
            .is_some_and(|session| session.send(command))
    }

    /// The identity of the current pairing, if any.
    #[must_use]
    pub fn generation(&self) -> Option<u64> {
        self.live.lock().as_ref().map(Session::serial)
    }

    /// Forget the pairing `generation` if it has finished and is still the current
    /// one. A retirement timer of an earlier pairing finds a different (or no)
    /// session and removes nothing. Whether anything was forgotten.
    pub fn clear_if_final(&self, generation: u64) -> bool {
        let mut live = self.live.lock();
        if live
            .as_ref()
            .is_some_and(|session| session.serial() == generation && session.view().is_final())
        {
            *live = None;
            return true;
        }
        false
    }

    /// The relay label of a link text, for a surface that must name it before the
    /// session exists. `None` for text that is not a parseable link.
    #[must_use]
    pub fn relay_of(token: &str) -> Option<String> {
        PairLink::parse(token)
            .ok()
            .map(|link| relay_label(&link.origin))
    }
}

impl crate::adapters::daemon::server::pair::PairPort for PairHost {
    fn open(&self, token: &str) -> Result<(), PairEnding> {
        PairHost::open(self, token)
    }

    fn command(&self, yes: bool, decision: u64) -> bool {
        PairHost::command(
            self,
            if yes {
                Command::Yes { decision }
            } else {
                Command::No { decision }
            },
        )
    }

    fn command_talk(&self, decision: u64) -> bool {
        PairHost::command(self, Command::YesTalk { decision })
    }

    fn generation(&self) -> Option<u64> {
        PairHost::generation(self)
    }

    fn view(&self) -> Option<PairView> {
        PairHost::view(self)
    }

    fn subscribe(&self) -> Option<watch::Receiver<PairView>> {
        PairHost::subscribe(self)
    }

    fn clear_if_final(&self, generation: u64) -> bool {
        PairHost::clear_if_final(self, generation)
    }

    fn principal(&self) -> Option<PeerId> {
        let mut known = self.principal.lock();
        if known.is_none() {
            *known = crate::infrastructure::paths::data_dir()
                .ok()
                .and_then(|dir| crate::adapters::rap::IdentityKeyStore::new(dir).load().ok())
                .map(|signer| signer.identity().peer_id.clone());
        }
        known.clone()
    }
}

/// The local TUI's control: a [`PairHost`] in this process, reaching the transport
/// owner (a daemon) over its local IPC.
pub struct LocalControl {
    host: Arc<PairHost>,
    changes: Option<watch::Receiver<PairView>>,
    generation: Option<u64>,
}

impl LocalControl {
    /// A control for the standalone TUI of `workspace`.
    #[must_use]
    pub fn new(workspace: PathBuf, runtime: Handle) -> Self {
        let owner = Arc::new(IpcOwner::new(workspace.clone(), runtime));
        Self {
            host: Arc::new(PairHost::new(workspace, owner)),
            changes: None,
            generation: None,
        }
    }
}

impl crate::adapters::tui::pair_ui::PairControl for LocalControl {
    fn open(&mut self, token: &str) -> Result<(), PairEnding> {
        self.host.open(token)?;
        self.changes = self.host.subscribe();
        self.generation = self.host.generation();
        Ok(())
    }

    fn vote(&mut self, yes: bool, decision: u64) -> bool {
        self.host.command(if yes {
            Command::Yes { decision }
        } else {
            Command::No { decision }
        })
    }

    fn vote_talk(&mut self, decision: u64) -> bool {
        self.host.command(Command::YesTalk { decision })
    }

    fn poll(&mut self) -> Option<Option<PairView>> {
        let changes = self.changes.as_mut()?;
        // A finished session has dropped its sender: the last value is still owed
        // to the surface once (`has_changed` reports the closed channel as an error).
        let closed = match changes.has_changed() {
            Ok(true) => false,
            Ok(false) => return None,
            Err(_) => true,
        };
        let view = changes.borrow_and_update().clone();
        if closed || view.is_final() {
            self.changes = None;
            if let Some(generation) = self.generation {
                self.host.clear_if_final(generation);
            }
        }
        Some(Some(view))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::services::pairing::Hex;

    fn tuple(ceremony: [u8; 16], peer: &str, generation: u64, rev: &str) -> AuthorityTuple {
        AuthorityTuple {
            ceremony: Hex(ceremony),
            generation,
            alias: "agent-a".to_owned(),
            peer: peer.to_owned(),
            relay: "https://relay.example/".to_owned(),
            route_rev: rev.to_owned(),
        }
    }

    fn request() -> ProofRequest {
        ProofRequest {
            tuple: tuple([3; 16], "peer-a", 4, "rev-1"),
        }
    }

    fn answer(ceremony: [u8; 16], peer: &str, generation: u64) -> PeerOwnerOutcome {
        PeerOwnerOutcome::Proved {
            tuple: Box::new(tuple(ceremony, peer, generation, "rev-1")),
            relay: "https://relay.example/".to_owned(),
            rtt_ms: 7,
        }
    }

    /// R7a / W7, the real mixed-build direction: this build's pairing entries (issuer and
    /// presenter) over the **real owner transport** (`IpcOwner`, the exact-version attach
    /// handshake) against a real daemon socket whose agent is of another build, older or
    /// newer, stop before any side effect: no link is minted, none is claimed, no pairing
    /// state is written, and nothing is sent after the refusal. (The registrar here is
    /// unreachable, so any attempt to mint or claim would end as something else.) The control
    /// is the same entries with no agent running: not an incompatible owner, so they get past
    /// the preflight.
    #[test]
    fn the_real_owner_transport_stops_both_entries_against_another_build_before_any_side_effect() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        use tokio::io::AsyncWriteExt as _;

        use crate::adapters::daemon::protocol::{
            ClientFrame, DaemonFrame, PROTOCOL_VERSION, read_frame, write_frame,
        };
        use crate::adapters::pair_session::{Session, SessionEnv};

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let signer = crate::adapters::rap::IdentityKeyStore::new(dir.path())
            .load_or_generate()
            .expect("identity");
        let key = |seed: u8| SigningKey::from_bytes(&[seed; 32]);
        let env = |owner: Arc<IpcOwner>| SessionEnv {
            workspace: dir.path().to_path_buf(),
            key: key(1),
            rendezvous: Rendezvous::new("https://127.0.0.1:9", TlsScope::Normal, true)
                .expect("origin"),
            relay_url: "https://relay.example/".to_owned(),
            owner,
        };
        let link = PairLink {
            origin: "https://127.0.0.1:9".to_owned(),
            issuer: crate::adapters::pair_client::public_key(&key(2)),
            ceremony: Hex([1; 16]),
            secret: Hex([2; 32]),
        };
        let incompatible = |ending: &PairEnding, daemon: u32| {
            matches!(ending, PairEnding::OwnerIncompatible { detail }
            if detail.contains(&format!(
                "daemon speaks v{daemon}, client speaks v{PROTOCOL_VERSION}"
            )))
        };
        let ended = |session: &Session| {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                if let crate::domain::models::PairStage::Ended(ending) = session.view().stage {
                    return ending;
                }
                assert!(Instant::now() < deadline, "the session never ended");
                std::thread::sleep(Duration::from_millis(20));
            }
        };

        for daemon_version in [PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1] {
            let socket = dir.path().join(format!("agent-v{daemon_version}.sock"));
            let _guard = runtime.enter();
            let listener = tokio::net::UnixListener::bind(&socket).expect("bind");
            let attaches = Arc::new(AtomicUsize::new(0));
            let followed_up = Arc::new(AtomicUsize::new(0));
            let (seen, after) = (Arc::clone(&attaches), Arc::clone(&followed_up));
            runtime.spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        return;
                    };
                    let (seen, after) = (Arc::clone(&seen), Arc::clone(&after));
                    tokio::spawn(async move {
                        write_frame(
                            &mut stream,
                            &DaemonFrame::AttachChallenge { nonce: vec![7; 32] },
                        )
                        .await
                        .expect("challenge");
                        if let Ok(Some(ClientFrame::Attach { .. })) =
                            read_frame::<_, ClientFrame>(&mut stream).await
                        {
                            seen.fetch_add(1, Ordering::SeqCst);
                        }
                        // The exact bytes an agent of another build writes to a client that
                        // declared this build's version.
                        let body = format!(
                            r#"{{"error":{{"versionMismatch":{{"daemon":{daemon_version},"client":{PROTOCOL_VERSION}}}}}}}"#
                        );
                        stream
                            .write_all(&(body.len() as u32).to_be_bytes())
                            .await
                            .expect("length");
                        stream.write_all(body.as_bytes()).await.expect("body");
                        stream.flush().await.expect("flush");
                        if matches!(
                            tokio::time::timeout(
                                Duration::from_millis(300),
                                read_frame::<_, ClientFrame>(&mut stream)
                            )
                            .await,
                            Ok(Ok(Some(_)))
                        ) {
                            after.fetch_add(1, Ordering::SeqCst);
                        }
                    });
                }
            });
            let owner = Arc::new(IpcOwner::over_socket(
                dir.path().to_path_buf(),
                runtime.handle().clone(),
                socket,
                signer.clone(),
            ));
            // The issuer mints no link.
            let issued = match Session::issue(env(Arc::clone(&owner))) {
                Err(ending) => ending,
                Ok(_) => panic!("a link was minted for an agent of another build"),
            };
            assert!(incompatible(&issued, daemon_version), "{issued:?}");
            // The presenter claims none and votes for nothing.
            let presented = Session::present(env(Arc::clone(&owner)), link.clone());
            let presented = ended(&presented);
            assert!(incompatible(&presented, daemon_version), "{presented:?}");
            assert!(
                !crate::adapters::peer_authority::Pairings::for_workspace(dir.path()).exists(),
                "v{daemon_version}: an incompatible owner left pairing state"
            );
            assert_eq!(
                attaches.load(Ordering::SeqCst),
                2,
                "v{daemon_version}: each entry made its one real handshake"
            );
            assert_eq!(
                followed_up.load(Ordering::SeqCst),
                0,
                "v{daemon_version}: a request followed the refusal"
            );
        }

        // Control: no agent at all is not an incompatible one.
        let none = Arc::new(IpcOwner::over_socket(
            dir.path().to_path_buf(),
            runtime.handle().clone(),
            dir.path().join("nobody.sock"),
            signer,
        ));
        let ending = match Session::issue(env(none)) {
            Err(ending) => ending,
            Ok(_) => panic!("an unreachable registrar minted a link"),
        };
        assert!(
            !matches!(ending, PairEnding::OwnerIncompatible { .. }),
            "{ending:?}"
        );
    }

    /// U262-07: only a confirmed absence is "no daemon". A socket that exists and cannot be
    /// connected to (here: no permission) says nothing about whether an agent of another
    /// build runs there, so the preflight refuses; no socket at all, or one nothing listens
    /// on, is the absence it always was.
    #[test]
    fn only_a_confirmed_absence_of_the_agent_passes_the_preflight() {
        use std::os::unix::fs::PermissionsExt as _;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let signer = crate::adapters::rap::IdentityKeyStore::new(dir.path())
            .load_or_generate()
            .expect("identity");
        let owner = |socket: std::path::PathBuf| {
            IpcOwner::over_socket(
                dir.path().to_path_buf(),
                runtime.handle().clone(),
                socket,
                signer.clone(),
            )
        };
        // No socket: absent.
        assert_eq!(owner(dir.path().join("nobody.sock")).preflight(), Ok(()));
        // A socket nothing listens on any more: absent.
        let stale = dir.path().join("stale.sock");
        {
            let _guard = runtime.enter();
            drop(tokio::net::UnixListener::bind(&stale).expect("bind"));
        }
        assert_eq!(owner(stale).preflight(), Ok(()));
        // A socket that exists and refuses this user: not a confirmed absence.
        let locked = dir.path().join("locked.sock");
        let _listener = {
            let _guard = runtime.enter();
            tokio::net::UnixListener::bind(&locked).expect("bind")
        };
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let refused = owner(locked).preflight();
        assert!(
            refused
                .as_ref()
                .is_err_and(|why| why.contains("connecting to the daemon socket")),
            "{refused:?}"
        );
    }

    /// RR-262-34: a proof is the owner's answer **for the grant that was asked about**;
    /// an answer naming another ceremony, peer or generation is not evidence.
    #[test]
    fn an_owner_answer_for_another_grant_is_not_evidence() {
        match proof_of(&request(), Ok(answer([3; 16], "peer-a", 4))) {
            OwnerProof::Proved {
                tuple: proof,
                relay,
                rtt_ms,
            } => {
                assert_eq!(
                    (
                        proof.peer.as_str(),
                        proof.generation,
                        relay.as_str(),
                        rtt_ms
                    ),
                    ("peer-a", 4, "https://relay.example/", 7),
                    "control: the answer for the asked grant is carried as evidence"
                );
            }
            other => panic!("{other:?}"),
        }
        for wrong in [
            answer([9; 16], "peer-a", 4),
            answer([3; 16], "peer-b", 4),
            answer([3; 16], "peer-a", 5),
            PeerOwnerOutcome::Proved {
                tuple: Box::new(tuple([3; 16], "peer-a", 4, "rev-2")),
                relay: "https://relay.example/".to_owned(),
                rtt_ms: 7,
            },
        ] {
            assert!(
                matches!(
                    proof_of(&request(), Ok(wrong.clone())),
                    OwnerProof::NotYet(_)
                ),
                "{wrong:?}"
            );
        }
        assert!(
            matches!(
                proof_of(
                    &request(),
                    Ok(PeerOwnerOutcome::Rendered {
                        text: "x is reachable: it answered a probe in 5 ms.".to_owned(),
                        failed: false,
                    })
                ),
                OwnerProof::NotYet(_)
            ),
            "a rendered line is words, never evidence"
        );
    }
}
