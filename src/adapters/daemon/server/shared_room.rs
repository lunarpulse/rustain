//! The writer's door to shared rooms (Story 28.1, AD-2808, AD-2812): `CreateRoom`, `RoomAct`,
//! `GetRoom` and `RoomInvite`, and their answers.
//!
//! Like the held-message frames, an act is the current trusted-local read-write writer's
//! alone, judged at dispatch; the lease is asked once more by the host immediately before the
//! room is written. The rooms switch is not read here: the host reads the effective
//! configuration on every call, so a switch turned off after startup refuses the next frame.
//! The store and key files are blocking, so the host runs on a blocking worker.
//!
//! A read is the trusted-local tier's: the writer is given the whole view, a read-only mirror
//! the same record without the waiting invites, and a Peer attachment a refusal that does not
//! say whether a room exists.
//!
//! The invites are the writer's alone, listed and answered under the same gate, and an answer
//! is bound to the exact invite hash the card showed. When an invite arrives, is voided,
//! expires or is confirmed the host says so once ([`RoomHost::invites_changed`]); one task per
//! daemon turns that into a pushed frame: the writer gets the cards, a read-only mirror only
//! how many decisions wait, a Peer attachment nothing. Changes that follow each other before
//! the task looks are one push, a push that repeats the last one is not sent, and a push
//! carries at most `MAX_CARDS` cards.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use tokio::sync::{Mutex, watch};

use super::{AttachMode, AttachServer, ConnRegistry, ConnectionTier};
use crate::adapters::daemon::protocol::{
    ClientFrame, CreateRoomOutcome, DaemonFrame, InviteOutcome, RoomOutcome, SwitchOutcome,
};
use crate::adapters::peer_authority::{EffectivePeers, effective_peers, paired_with};
use crate::adapters::shared_room::{
    Budget, InviteAction, InviteCard, InviteChoice, LeaseProbe, NewRoom, PairedPeer, PairedPeers,
    Prepared, ReceivedState, RoomAction, RoomHost, RoomRefusal, SwitchAction, SwitchRefusal,
    ViewAudience,
};
use crate::domain::models::conversation_delivery::WriterLease;
use crate::domain::models::{Conversation, PeerId};

/// The agents this workspace is paired with: promoted pairings only, by their alias.
struct WorkspacePeers {
    workspace: PathBuf,
}

impl PairedPeers for WorkspacePeers {
    fn list(&self) -> Vec<PairedPeer> {
        let EffectivePeers::Populated(rows) = effective_peers(&self.workspace) else {
            return Vec::new();
        };
        let mut paired: Vec<PairedPeer> = Vec::new();
        for row in rows {
            let Some(peer) = row.peer_id else { continue };
            let Some((alias, _)) = paired_with(&self.workspace, &peer) else {
                continue;
            };
            if !paired.iter().any(|known| known.peer == peer) {
                paired.push(PairedPeer { peer, alias });
            }
        }
        paired
    }
}

/// Run blocking room work on a worker. A worker that died answers [`RoomRefusal::Internal`].
async fn on_worker<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, RoomRefusal> + Send + 'static,
) -> Result<T, RoomRefusal> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or(Err(RoomRefusal::Internal))
}

impl ConnRegistry {
    /// Send the pushed invite frames: `cards` to the writer (a read-write connection that
    /// holds the lease), `waiting` to every other trusted-local connection, nothing to a Peer.
    /// `None` skips that audience. Returns the connections whose queue could not take it.
    fn fanout_invites(
        &self,
        cards: Option<&[InviteCard]>,
        waiting: Option<usize>,
        lease_live: &LeaseProbe,
    ) -> Vec<u64> {
        let mut dead = Vec::new();
        for conn in self
            .conns
            .iter()
            .filter(|conn| conn.tier == ConnectionTier::TrustedLocal)
        {
            let writer = conn.mode == AttachMode::ReadWrite && lease_live(conn.id);
            let frame = if writer {
                cards.map(|cards| DaemonFrame::RoomInvites {
                    cards: cards.to_vec(),
                })
            } else {
                waiting.map(|waiting| DaemonFrame::RoomInviteNotice { waiting })
            };
            if let Some(frame) = frame
                && conn.tx.try_send(frame).is_err()
            {
                dead.push(conn.id);
            }
        }
        dead
    }

    /// Send `text` to the writer alone: it is for this host's operator.
    fn fanout_notice(&self, text: &str, lease_live: &LeaseProbe) -> Vec<u64> {
        let mut dead = Vec::new();
        for conn in self.conns.iter().filter(|conn| {
            conn.tier == ConnectionTier::TrustedLocal
                && conn.mode == AttachMode::ReadWrite
                && lease_live(conn.id)
        }) {
            let frame = DaemonFrame::RoomNotice {
                text: text.to_owned(),
            };
            if conn.tx.try_send(frame).is_err() {
                dead.push(conn.id);
            }
        }
        dead
    }
}

/// Run blocking room work on a worker; a worker that died answers [`RoomRefusal::Internal`].
async fn on_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, RoomRefusal> + Send + 'static,
) -> Result<T, RoomRefusal> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or(Err(RoomRefusal::Internal))
}

/// Wait for the host's invites to change, then push what changed.
async fn invite_pump(
    host: Weak<RoomHost>,
    mut changes: watch::Receiver<u64>,
    registry: Arc<Mutex<ConnRegistry>>,
    conversation: Arc<Mutex<Conversation>>,
    lease_live: LeaseProbe,
) {
    let mut last_cards: Vec<InviteCard> = Vec::new();
    let mut last_waiting = 0usize;
    let mut last_sent = Vec::new();
    let mut last_room = None;
    let mut last_notice: Option<String> = None;
    while changes.changed().await.is_ok() {
        let Some(held) = host.upgrade() else { break };
        let session = conversation.lock().await.id.clone();
        let snapshot = tokio::task::spawn_blocking(move || {
            (
                held.push_snapshot(&session),
                held.sent_snapshot(&session),
                held.view_for(&session, ViewAudience::Observer).ok(),
            )
        })
        .await;
        let Ok((Some((cards, waiting)), sent, room)) = snapshot else {
            continue;
        };
        // A change in the invites this host sent, or in what the room says, changes no card,
        // and an open door (the writer's or an observer's) still has to re-read the room: the
        // same cards and the same count go out again.
        let notice = room.as_ref().and_then(|view| view.notice.clone());
        let told = notice.clone().filter(|_| notice != last_notice);
        last_notice = notice;
        let new_room = room != last_room;
        let new_cards = cards != last_cards || sent != last_sent || new_room;
        let new_waiting = waiting != last_waiting || new_room;
        if !new_cards && !new_waiting && told.is_none() {
            continue;
        }
        let mut registry = registry.lock().await;
        if let Some(text) = told {
            for id in registry.fanout_notice(&text, &lease_live) {
                registry.remove(id);
            }
        }
        let dead = registry.fanout_invites(
            new_cards.then_some(cards.as_slice()),
            new_waiting.then_some(waiting),
            &lease_live,
        );
        for id in dead {
            registry.remove(id);
        }
        last_cards = cards;
        last_waiting = waiting;
        last_sent = sent;
        last_room = room;
    }
}

/// What a `CreateRoom` frame asks for; the session is the daemon's own, never the wire's.
pub(super) struct RoomAsk {
    pub(super) name: String,
    pub(super) topic: String,
    pub(super) budget: Budget,
    pub(super) own_limit: Budget,
}

impl AttachServer {
    /// Give the writer's room frames a room store under `data_dir` (once). Binding creates,
    /// reads and lists nothing; with rooms off a frame is refused before any file is touched.
    pub fn bind_shared_rooms(self: &Arc<Self>, data_dir: PathBuf) -> bool {
        let host = Arc::new(RoomHost::new(
            data_dir,
            Arc::clone(&self.core.config),
            Arc::clone(&self.clock),
            self.lease_probe(),
        ));
        host.bind_peers(Arc::new(WorkspacePeers {
            workspace: self.core.workspace.to_path_buf(),
        }));
        host.bind_workspace(self.core.workspace.clone());
        host.bind_artifacts(Arc::new(
            crate::adapters::artifact::FileSystemArtifactStore::new(&self.core.workspace),
        ));
        if self.shared_rooms.set(Arc::clone(&host)).is_err() {
            return false;
        }
        // The model's ways to speak and to work in a room: bound now, offered only while the
        // switch is on.
        let say = Arc::new(crate::adapters::shared_room::RoomTool::new());
        say.bind_host(Arc::clone(&host));
        self.core.bind_room_tool(say);
        let work = Arc::new(crate::adapters::shared_room::WorkTool::new());
        work.bind_host(Arc::clone(&host));
        self.core.bind_work_tool(work);
        self.start_invite_pump(&host);
        self.start_room_wake(&host);
        true
    }

    /// Start the one task that pushes invite changes to the attached clients. Outside a
    /// runtime there is nothing to push to, so none starts.
    pub(super) fn start_invite_pump(&self, host: &Arc<RoomHost>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(invite_pump(
            Arc::downgrade(host),
            host.watch_invites(),
            Arc::clone(&self.registry),
            Arc::clone(&self.conversation),
            self.lease_probe(),
        ));
    }

    /// The room host bound by [`Self::bind_shared_rooms`], if any.
    pub fn shared_room_host(&self) -> Option<Arc<RoomHost>> {
        self.shared_rooms.get().cloned()
    }

    /// [`Self::writer_lease_live`] for a blocking worker: the same two facts, held by clones
    /// of the counters, so the host can ask again at the moment it writes.
    pub(super) fn lease_probe(&self) -> LeaseProbe {
        let last_writer = Arc::clone(&self.last_writer_conn_id);
        let writers_gone = Arc::clone(&self.writers_gone);
        Arc::new(move |epoch| {
            last_writer.load(Ordering::SeqCst) == epoch
                && writers_gone.load(Ordering::SeqCst) < epoch
        })
    }

    /// One room frame: act, then answer the asking connection alone.
    pub(super) async fn room_frame(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        frame: ClientFrame,
    ) {
        let answer = match frame {
            ClientFrame::CreateRoom {
                name,
                topic,
                budget,
                own_limit,
            } => {
                let ask = RoomAsk {
                    name,
                    topic,
                    budget,
                    own_limit,
                };
                let outcome = self.create_room(conn_id, mode, tier, ask).await;
                DaemonFrame::CreateRoomResult { outcome }
            }
            ClientFrame::RoomAct {
                action: RoomAction::ReadBody { contribution },
            } => {
                self.read_body_frame(conn_id, mode, tier, contribution)
                    .await
            }
            ClientFrame::RoomAct { action } => DaemonFrame::RoomResult {
                outcome: self.room_act(conn_id, mode, tier, action).await,
            },
            ClientFrame::GetRoom => DaemonFrame::RoomResult {
                outcome: self.get_room(conn_id, mode, tier).await,
            },
            ClientFrame::RoomInvite { action } => DaemonFrame::RoomInviteResult {
                outcome: self.room_invite(conn_id, mode, tier, action).await,
            },
            ClientFrame::RoomsSwitch { action } => DaemonFrame::RoomsSwitchResult {
                outcome: self.rooms_switch(conn_id, mode, tier, action).await,
            },
            _ => return,
        };
        self.send_to(conn_id, answer).await;
        // What the room asks of this operator may have changed: say so now, not at the next tick.
        self.roster.forget_rooms();
        self.refresh_roster().await;
    }

    /// The gate of every writer act: the trusted-local tier, read-write, holding the lease.
    fn room_writer(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
    ) -> Result<(WriterLease, Arc<RoomHost>), RoomRefusal> {
        if tier != ConnectionTier::TrustedLocal {
            return Err(RoomRefusal::NotTrustedLocal);
        }
        if mode != AttachMode::ReadWrite || !self.writer_lease_live(conn_id) {
            return Err(RoomRefusal::NotWriter);
        }
        let host = self.shared_rooms.get().cloned();
        host.map(|host| (WriterLease::authenticated(conn_id), host))
            .ok_or(RoomRefusal::Unavailable)
    }

    /// One writer act: create the room for this session. Anyone but the current trusted-local
    /// read-write writer is refused before the host is asked.
    pub(super) async fn create_room(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        ask: RoomAsk,
    ) -> CreateRoomOutcome {
        let refused = |reason| CreateRoomOutcome::Refused { reason };
        let (lease, host) = match self.room_writer(conn_id, mode, tier) {
            Ok(held) => held,
            Err(reason) => return refused(reason),
        };
        let session = self.conversation.lock().await.id.clone();
        let new = NewRoom {
            session,
            name: ask.name,
            topic: ask.topic,
            budget: ask.budget,
            own_limit: ask.own_limit,
        };
        let host_for_push = Arc::clone(&host);
        match tokio::task::spawn_blocking(move || host.create(&lease, new)).await {
            Ok(Ok(view)) => {
                // Another attached client shows the room that now exists.
                host_for_push.invites_changed();
                CreateRoomOutcome::Created {
                    view: Box::new(view),
                }
            }
            Ok(Err(reason)) => refused(reason),
            Err(_) => refused(RoomRefusal::Internal),
        }
    }

    /// One writer act in this session's room.
    pub(super) async fn room_act(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        action: RoomAction,
    ) -> RoomOutcome {
        let refused = |reason| RoomOutcome::Refused { reason };
        let (lease, host) = match self.room_writer(conn_id, mode, tier) {
            Ok(held) => held,
            Err(reason) => return refused(reason),
        };
        let session = self.conversation.lock().await.id.clone();
        // The body of a contribution is fetched in the background and cancelled without
        // touching the record; neither is an act in the room.
        match action {
            RoomAction::Fetch { contribution } => {
                let view =
                    on_blocking(move || host.start_fetch(&lease, &session, &contribution)).await;
                return view.map_or_else(refused, |view| RoomOutcome::View {
                    view: Box::new(view),
                });
            }
            RoomAction::CancelFetch { contribution } => {
                let view =
                    on_blocking(move || host.cancel_fetch(&lease, &session, &contribution)).await;
                return view.map_or_else(refused, |view| RoomOutcome::View {
                    view: Box::new(view),
                });
            }
            _ => {}
        }
        // A local commit that may change who may answer (the fallback permission, a removal, a
        // succession) is ordered against a final answer from another host (Story 28.5).
        let _gate = match self.room_observer() {
            Some(observer) => Some(observer.commit_gate().await),
            None => None,
        };
        let host_for_push = Arc::clone(&host);
        match tokio::task::spawn_blocking(move || host.apply(&lease, &session, action)).await {
            Ok(Ok(view)) => {
                // Another attached client shows what the room says now.
                host_for_push.invites_changed();
                RoomOutcome::View {
                    view: Box::new(view),
                }
            }
            Ok(Err(reason)) => refused(reason),
            Err(_) => refused(RoomRefusal::Internal),
        }
    }

    /// One writer act on the invites. Every kind passes the writer gate first; an invite that
    /// leaves this host, or an answer, asks the switch and the lease once more immediately
    /// before it is carried out.
    pub(super) async fn room_invite(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        action: InviteAction,
    ) -> InviteOutcome {
        let (lease, host) = match self.room_writer(conn_id, mode, tier) {
            Ok(held) => held,
            Err(reason) => return InviteOutcome::Refused { reason },
        };
        let session = self.conversation.lock().await.id.clone();
        match run_invite(&host, lease, session, action).await {
            Ok(outcome) => outcome,
            Err(reason) => InviteOutcome::Refused { reason },
        }
    }

    /// The rooms switch: read by any trusted-local connection, changed by the writer alone.
    /// A change is judged at dispatch and again, inside the host, immediately before the
    /// file is written.
    pub(super) async fn rooms_switch(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        action: SwitchAction,
    ) -> SwitchOutcome {
        let refused = |reason| SwitchOutcome::Refused {
            reason: SwitchRefusal::Gate { reason },
        };
        match action {
            SwitchAction::Get => {
                if tier != ConnectionTier::TrustedLocal {
                    return refused(RoomRefusal::NotTrustedLocal);
                }
                let Some(host) = self.shared_rooms.get().cloned() else {
                    return refused(RoomRefusal::Unavailable);
                };
                let writer = mode == AttachMode::ReadWrite && self.writer_lease_live(conn_id);
                match tokio::task::spawn_blocking(move || host.rooms_switch(writer)).await {
                    Ok(switch) => SwitchOutcome::Switch { switch },
                    Err(_) => refused(RoomRefusal::Internal),
                }
            }
            SwitchAction::Set { enable } => {
                let (lease, host) = match self.room_writer(conn_id, mode, tier) {
                    Ok(held) => held,
                    Err(reason) => return refused(reason),
                };
                let session = self.conversation.lock().await.id.clone();
                match tokio::task::spawn_blocking(move || host.set_switch(&lease, &session, enable))
                    .await
                {
                    Ok(Ok(switch)) => SwitchOutcome::Switch { switch },
                    Ok(Err(reason)) => SwitchOutcome::Refused { reason },
                    Err(_) => refused(RoomRefusal::Internal),
                }
            }
        }
    }

    /// Read the verified body of one contribution for the writer's reader.
    async fn read_body_frame(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        contribution: crate::adapters::shared_room::EntryHash,
    ) -> DaemonFrame {
        let refused = |reason| DaemonFrame::RoomResult {
            outcome: RoomOutcome::Refused { reason },
        };
        let (lease, host) = match self.room_writer(conn_id, mode, tier) {
            Ok(held) => held,
            Err(reason) => return refused(reason),
        };
        let session = self.conversation.lock().await.id.clone();
        match on_blocking(move || host.read_contribution(&lease, &session, &contribution)).await {
            Ok(read) => DaemonFrame::RoomBody {
                contribution,
                text: read.text,
                truncated: read.truncated,
            },
            Err(reason) => refused(reason),
        }
    }

    /// Read this session's room. A peer attachment is refused before the host is asked.
    pub(super) async fn get_room(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
    ) -> RoomOutcome {
        let refused = |reason| RoomOutcome::Refused { reason };
        if tier != ConnectionTier::TrustedLocal {
            return refused(RoomRefusal::NotTrustedLocal);
        }
        let Some(host) = self.shared_rooms.get().cloned() else {
            return refused(RoomRefusal::Unavailable);
        };
        let audience = if mode == AttachMode::ReadWrite && self.writer_lease_live(conn_id) {
            ViewAudience::Writer
        } else {
            ViewAudience::Observer
        };
        let session = self.conversation.lock().await.id.clone();
        match tokio::task::spawn_blocking(move || host.view_for(&session, audience)).await {
            Ok(Ok(view)) => RoomOutcome::View {
                view: Box::new(view),
            },
            Ok(Err(reason)) => refused(reason),
            Err(_) => refused(RoomRefusal::Internal),
        }
    }
}

async fn run_invite(
    host: &Arc<RoomHost>,
    lease: WriterLease,
    session: String,
    action: InviteAction,
) -> Result<InviteOutcome, RoomRefusal> {
    match action {
        InviteAction::ListInvitable => {
            let host = Arc::clone(host);
            let peers = on_worker(move || host.invitable(&lease, &session)).await?;
            Ok(InviteOutcome::Invitable { peers })
        }
        InviteAction::ListInvites => {
            let host = Arc::clone(host);
            let cards = on_worker(move || host.list_invites(&lease, &session)).await?;
            Ok(InviteOutcome::Cards { cards })
        }
        InviteAction::Invite { peer } => invite(host, lease, session, peer).await,
        InviteAction::ChooseFallback { invite, on } => {
            host.choose_invite_fallback(&lease, &invite, on).await?;
            let host = Arc::clone(host);
            let cards = on_worker(move || host.cards(&session)).await?;
            Ok(InviteOutcome::Answered {
                state: ReceivedState::Open,
                cards,
            })
        }
        InviteAction::Answer {
            invite,
            choice: InviteChoice::Withdraw,
            ..
        } => {
            // Taking back an answer that still waits: the host judges the card, the switch
            // and the lease itself, immediately before it acts.
            let state = host.withdraw_invite(&lease, &invite).await?;
            let host = Arc::clone(host);
            let cards = on_worker(move || host.cards(&session)).await?;
            Ok(InviteOutcome::Answered { state, cards })
        }
        InviteAction::Answer {
            invite,
            choice,
            own_limit,
        } => {
            let prepared = {
                let host = Arc::clone(host);
                let session = session.clone();
                on_worker(move || host.prepare_answer(&lease, &session, &invite, choice, own_limit))
                    .await?
            };
            // The last word before the answer leaves: a switch turned off or a writer replaced
            // while the card was being judged answers nothing.
            host.still_open(&lease)?;
            let state = match prepared {
                Prepared::Accept { door, limit } => door.accept(&invite, &session, limit).await?,
                Prepared::Decline { door, reason } => {
                    door.decline(&invite, reason).await?;
                    ReceivedState::Declined
                }
                Prepared::Later => ReceivedState::Open,
            };
            if choice != InviteChoice::Later {
                host.invites_changed();
            }
            let host = Arc::clone(host);
            let cards = on_worker(move || host.cards(&session)).await?;
            Ok(InviteOutcome::Answered { state, cards })
        }
    }
}

async fn invite(
    host: &Arc<RoomHost>,
    lease: WriterLease,
    session: String,
    peer: PeerId,
) -> Result<InviteOutcome, RoomRefusal> {
    let (room, door) = {
        let host = Arc::clone(host);
        let (session, peer) = (session.clone(), peer.clone());
        on_worker(move || host.prepare_offer(&lease, &session, &peer)).await?
    };
    host.still_open(&lease)?;
    let invite = door.offer(&room, &peer).await?;
    host.invites_changed();
    let host = Arc::clone(host);
    let view = on_worker(move || host.view_for(&session, ViewAudience::Writer)).await?;
    Ok(InviteOutcome::Invited {
        invite,
        view: Box::new(view),
    })
}
