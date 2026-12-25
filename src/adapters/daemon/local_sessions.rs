//! Daemon wiring of same-user session discovery (Story 27.1, ADR-27-1-01).
//!
//! Present only when the daemon was launched with `RUSTAIN_LOCAL_SESSIONS=1`.
//! Without it nothing here runs: no registration, no listener, no tool.
//!
//! The daemon opens its workspace's scope when this is on; a scope that cannot be opened
//! stops the start, like an unsafe registry, and so does a sender record that cannot be
//! opened. The mesh listener serves the content operation, and the model is offered
//! `send_session_message`, when the session has a receiver ([`Bound::attempts`] then
//! [`Bound::start`]); a daemon whose profile composes none answers `status` only.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use anyhow::{Context, Result};
use async_trait::async_trait;

use super::conversation_receiver::{
    compose_for_local_sessions, conversation_root, open_store, refuse_tool_writable,
};
use super::receipt_publisher::{ReceiptNote, ReceiptSender, Recipient};
use super::server::AttachServer;
use crate::adapters::conversation::attempts::AttemptTracker;
use crate::adapters::conversation::scope::SessionScope;
use crate::adapters::local_sessions::link::{
    LocalInbox, LocalLink, SessionIdentity, note_answered,
};
use crate::adapters::local_sessions::registry::{self, Incarnation, Publication};
use crate::adapters::local_sessions::send_tool::{SendSlot, SessionSend};
use crate::adapters::local_sessions::server::{MeshInbox, MeshListener, StatusSource};
use crate::adapters::local_sessions::wire::{ReceiptFrame, SessionState};
use crate::adapters::local_sessions::{MAX_MESH_HANDLERS, OwnSelector, SessionsBinding};
use crate::domain::models::conversation_delivery::{LocalPrincipal, SessionIncarnation};
use crate::domain::models::profile::ProfileSelection;

/// The daemon's discovery identity for this process start, minted before the
/// tool set is composed so the tool can mark its own row. Holds no I/O.
pub(super) struct Plan {
    incarnation: Arc<Incarnation>,
    base: PathBuf,
    own: OwnSelector,
    send: SendSlot,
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
        Ok(Some(Self::new(base)))
    }

    /// A fresh identity for a registry at `base`.
    pub(super) fn new(base: PathBuf) -> Self {
        let incarnation = Arc::new(Incarnation::new());
        Self {
            own: OwnSelector::new(incarnation.selector()),
            incarnation,
            base,
            send: SendSlot::default(),
        }
    }

    /// What the tool set needs to register `list_sessions`, and `send_session_message`
    /// once [`Bound::start`] has bound the sender.
    pub(super) fn binding(&self) -> SessionsBinding {
        SessionsBinding {
            base: self.base.clone(),
            selector: self.own.clone(),
            send: self.send.clone(),
        }
    }

    /// Open the workspace's scope and compose the session's receiver, as the scope's
    /// principal and under this plan's incarnation. `root` is the conversation root
    /// (`None`: the user data directory's). A conversation directory that tool commands
    /// could write, or a scope that cannot be opened, stops the start.
    pub(super) fn bind(
        self,
        server: &Arc<AttachServer>,
        selection: &ProfileSelection,
        workspace: &Path,
        root: Option<PathBuf>,
    ) -> Result<Bound> {
        // A tool command that could write the registry could publish a registration of its
        // own, or redirect another session's: refused before anything is created.
        refuse_tool_writable(
            server,
            workspace,
            &self.base,
            "session registry",
            "XDG_RUNTIME_DIR",
        )
        .context("RUSTAIN_LOCAL_SESSIONS=1: the session registry is unsafe")?;
        let root = conversation_root(server, workspace, root)
            .context("RUSTAIN_LOCAL_SESSIONS=1: the conversation directory is unusable")?;
        let scope = SessionScope::open(&root, workspace)
            .context("RUSTAIN_LOCAL_SESSIONS=1: the workspace scope cannot be opened")?;
        let conversation = compose_for_local_sessions(
            server,
            selection,
            workspace,
            &root,
            &scope.principal(),
            self.incarnation.session(),
        )?;
        Ok(Bound {
            plan: self,
            scope: scope.principal(),
            root,
            workspace: workspace.to_path_buf(),
            conversation,
        })
    }
}

/// A plan whose scope is open and whose receiver, when the profile allows one, is
/// composed.
pub(super) struct Bound {
    plan: Plan,
    scope: LocalPrincipal,
    /// The conversation root and workspace the sender record directory is made from, and
    /// only when a receiver exists.
    root: PathBuf,
    workspace: PathBuf,
    /// Whether the session's receiver exists.
    conversation: bool,
}

impl Bound {
    /// The session's shared attempt tracker, opening the workspace's sender record unless
    /// paired conversation already did: `None` when the session has no receiver, so that
    /// nothing is sent or received. A record that cannot be opened stops the start rather
    /// than leaving a daemon that sends without a durable record.
    pub(super) fn attempts(&self, server: &AttachServer) -> Result<Option<Arc<AttemptTracker>>> {
        if !self.conversation {
            return Ok(None);
        }
        let record_dir = SessionScope::open(&self.root, &self.workspace)
            .and_then(|scope| scope.record_dir(&self.root))
            .context("RUSTAIN_LOCAL_SESSIONS=1: the send record directory is unusable")?;
        let wall: Arc<dyn Fn() -> i64 + Send + Sync> =
            Arc::new(|| chrono::Utc::now().timestamp_millis());
        match server.shared_attempt_tracker(wall, || open_store(&record_dir)) {
            Some(Ok(attempts)) => Ok(Some(attempts)),
            Some(Err(error)) => Err(anyhow::Error::from(error)
                .context("RUSTAIN_LOCAL_SESSIONS=1: the sender record cannot be opened")),
            None => Ok(None),
        }
    }

    /// Bind the private listener, serve it, then publish the registration last. A refusal
    /// (unsafe registry, bind failure) stops the daemon from starting.
    ///
    /// With `attempts` (the session's shared tracker) the daemon also composes the local
    /// conversation: the sender, the inbox the listener serves, the receipts back and the
    /// answered route. Without it the listener answers `status` only. Either way a
    /// replacement of the session publishes the new incarnation again. The sender is kept
    /// by the session for as long as it lives and offered to the model as
    /// `send_session_message`.
    pub(super) fn start(
        self,
        server: Arc<AttachServer>,
        attempts: Option<Arc<AttemptTracker>>,
    ) -> Result<(LocalSessions, Option<Arc<LocalLink>>)> {
        let Plan {
            incarnation,
            base,
            own,
            send,
        } = self.plan;
        let (publication, listener) = Publication::create(&base, &incarnation)
            .context("RUSTAIN_LOCAL_SESSIONS=1: refusing to publish this session")?;
        let registry = Arc::new(
            publication
                .registry_root()
                .context("RUSTAIN_LOCAL_SESSIONS=1: the registry cannot be reopened")?,
        );
        let identity = Arc::new(SessionIdentity::new(Arc::clone(&incarnation)));
        server.bind_sessions(super::server::sessions_surface::registry_directory(
            base.clone(),
            Arc::clone(&registry),
            own.clone(),
        ));
        let conversation = match (attempts, server.conversation_receiver()) {
            (Some(attempts), Some((receiver, scheduler))) => {
                let link = LocalLink::new(
                    Arc::clone(&receiver),
                    Arc::clone(&registry),
                    Arc::clone(&identity),
                    self.scope.clone(),
                    Arc::clone(&attempts),
                );
                let inbox = LocalInbox::new(receiver, scheduler, Arc::clone(&attempts));
                bind_routes(&server, &link, &attempts);
                server.bind_local_link(Arc::clone(&link));
                send.bind(Arc::clone(&link) as Arc<dyn SessionSend>);
                Some((link, inbox as Arc<dyn MeshInbox>))
            }
            _ => None,
        };
        let (link, inbox) = match conversation {
            Some((link, inbox)) => (Some(link), Some(inbox)),
            None => (None, None),
        };
        let shared = Arc::new(Shared {
            base,
            scope: self.scope,
            source: Arc::new(TurnOwnerStatus {
                server: Arc::clone(&server),
                one_probe_at_a_time: tokio::sync::Mutex::new(()),
            }),
            permits: Arc::new(tokio::sync::Semaphore::new(MAX_MESH_HANDLERS)),
            registry,
            inbox,
            identity,
            own,
            server: Arc::downgrade(&server),
            live: parking_lot::Mutex::new(None),
            retirements: parking_lot::Mutex::new(Vec::new()),
        });
        let mut mesh = shared.serve(listener, &incarnation);
        if let Err(error) = publication.publish(&incarnation, std::process::id(), &shared.scope) {
            mesh.stop();
            return Err(anyhow::Error::from(error)
                .context("RUSTAIN_LOCAL_SESSIONS=1: could not publish this session"));
        }
        *shared.live.lock() = Some(Live { publication, mesh });
        if self.conversation {
            let replaced = Arc::downgrade(&shared);
            let bound = server.bind_session_replaced(Arc::new(move |session| {
                if let Some(shared) = replaced.upgrade() {
                    shared.republish(session);
                }
            }));
            if !bound {
                // Nobody else may hold the slot: without it a `/clear` would leave the
                // registration under the incarnation that ended.
                shared.stop();
                anyhow::bail!(
                    "RUSTAIN_LOCAL_SESSIONS=1: another listener already serves session replacement"
                );
            }
        }
        tracing::info!("local session discovery is on for this daemon");
        Ok((LocalSessions { shared }, link))
    }
}

/// The routes the local conversation adds to the session: the publisher tells local
/// senders their receipts, and a released reply settles the asker's own record.
fn bind_routes(server: &AttachServer, link: &Arc<LocalLink>, attempts: &Arc<AttemptTracker>) {
    if let Some(publisher) = server.receipt_publisher() {
        let sender: Arc<dyn ReceiptSender> = link.clone();
        publisher.serve_local(&sender);
    }
    let attempts = Arc::clone(attempts);
    server.bind_local_answers(Arc::new(move |session, thread, ask, reply| {
        note_answered(&attempts, session, thread, ask, reply);
    }));
}

#[async_trait]
impl ReceiptSender for LocalLink {
    async fn send(&self, to: &Recipient, note: ReceiptNote) -> bool {
        match to {
            Recipient::Session => {
                self.tell(&ReceiptFrame {
                    thread: note.thread,
                    message: note.message,
                    from_incarnation: note.from_incarnation,
                    to_incarnation: note.to_incarnation,
                    receipt: note.receipt,
                })
                .await
            }
            // The publisher routes by kind, so this is a wiring fault, never a send.
            Recipient::Paired { peer, grant } => {
                tracing::error!(
                    peer = peer.as_str(),
                    grant = grant.as_str(),
                    "the local sender was handed a paired recipient; nothing was sent"
                );
                false
            }
        }
    }
}

/// One published incarnation and the listener serving it.
struct Live {
    publication: Publication,
    mesh: MeshListener,
}

/// What every incarnation of this session shares.
struct Shared {
    base: PathBuf,
    scope: LocalPrincipal,
    source: Arc<TurnOwnerStatus>,
    permits: Arc<tokio::sync::Semaphore>,
    registry: Arc<File>,
    inbox: Option<Arc<dyn MeshInbox>>,
    identity: Arc<SessionIdentity>,
    own: OwnSelector,
    server: Weak<AttachServer>,
    live: parking_lot::Mutex<Option<Live>>,
    /// Ended incarnations whose retired items are still being told, each then withdrawn.
    retirements: parking_lot::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Shared {
    /// Withdraw the presence and stop serving without waiting: a start that failed after it
    /// published leaves nothing listed.
    fn stop(&self) {
        if let Some(mut live) = self.live.lock().take() {
            live.publication.withdraw();
            live.mesh.stop();
        }
    }

    fn serve(
        &self,
        listener: tokio::net::UnixListener,
        incarnation: &Arc<Incarnation>,
    ) -> MeshListener {
        MeshListener::spawn(
            listener,
            Arc::clone(incarnation),
            self.source.clone(),
            self.inbox.clone(),
            Arc::clone(&self.registry),
            Arc::clone(&self.permits),
        )
    }

    /// Publish a new incarnation: its entry first, then (by the caller) the old one's
    /// withdrawal.
    fn publish(&self, next: &Arc<Incarnation>) -> Result<Live> {
        let (publication, listener) =
            Publication::create(&self.base, next).context("creating the registration")?;
        let mut mesh = self.serve(listener, next);
        if let Err(error) = publication.publish(next, std::process::id(), &self.scope) {
            mesh.stop();
            return Err(anyhow::Error::from(error).context("publishing the registration"));
        }
        Ok(Live { publication, mesh })
    }

    /// The session was replaced and `session` is its successor (ADR-27-1-02 §4): publish
    /// the new entry, then withdraw the old one once the senders of the retired items were
    /// told, with the old key. If the new entry cannot be published the session stays
    /// unlisted, says so, and the daemon goes on.
    fn republish(self: &Arc<Self>, session: SessionIncarnation) {
        let next = Arc::new(Incarnation::for_session(session));
        let published = self.publish(&next);
        let (old, ended) = {
            let mut live = self.live.lock();
            match published {
                Ok(fresh) => {
                    let ended = self.identity.replace(Some(Arc::clone(&next)));
                    self.own.set(Some(next.selector()));
                    (live.replace(fresh), ended)
                }
                Err(error) => {
                    tracing::warn!("this session is not listed after its replacement: {error:#}");
                    let ended = self.identity.replace(None);
                    self.own.set(None);
                    (live.take(), ended)
                }
            }
        };
        let shared = Arc::clone(self);
        let task = tokio::spawn(async move {
            if let Some(publisher) = shared
                .server
                .upgrade()
                .and_then(|server| server.started_receipt_publisher())
            {
                publisher.tell_retired().await;
            }
            if let Some(mut old) = old {
                old.publication.withdraw();
                old.mesh.shutdown().await;
            }
            if let Some(ended) = ended {
                shared.identity.forget(ended.session());
            }
        });
        let mut retirements = self.retirements.lock();
        retirements.retain(|task| !task.is_finished());
        retirements.push(task);
    }
}

/// A published daemon presence and the listener serving it.
pub(super) struct LocalSessions {
    shared: Arc<Shared>,
}

impl LocalSessions {
    /// Wait until every replaced incarnation has had its retired senders told and been
    /// withdrawn.
    pub(super) async fn retirements_settled(&self) {
        let tasks = std::mem::take(&mut *self.shared.retirements.lock());
        for task in tasks {
            let _ = task.await;
        }
    }

    /// Graceful exit: withdraw presence first so no new lister selects this
    /// daemon, then stop serving.
    pub(super) async fn shutdown(self) {
        let live = self.shared.live.lock().take();
        if let Some(mut live) = live {
            live.publication.withdraw();
            live.mesh.shutdown().await;
        }
        self.retirements_settled().await;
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
