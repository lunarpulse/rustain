//! Story 21.2 A4 — the attached stop capability for the ordinary
//! terminal-origin daemon turn, and the ordinary turn driver it hangs off.
//!
//! Every turn the daemon drives gets a server-minted [`TurnGeneration`] held in
//! the [`ActiveTurnSlot`]. A terminal-origin turn also retains its existing
//! [`CancellationToken`] there, and the generation is projected to the
//! trusted-local writer ([`DaemonFrame::ActiveTurn`]), including on attach
//! during an active turn. The writer echoes it in [`ClientFrame::InterruptTurn`].
//!
//! # The one linearization point
//!
//! The slot lives **inside** [`ConnRegistry`], so the registry mutex is the
//! existing admission fence (writer grant, registration and removal all run
//! under it). One synchronous method, [`ConnRegistry::interrupt_terminal_turn`],
//! performs authorization (this connection is the registered, live,
//! trusted-local read-write writer), the generation match and the token firing
//! under that single guard. A writer handoff, a connection removal or a slot
//! replacement therefore lands entirely before or entirely after the whole
//! decision; an atomic writer-id check followed later by `cancel()` does not
//! exist. The generation is only a stale-target fence, never authorization.
//!
//! # Lock order
//!
//! `turn_serial` → `registry`. [`AttachServer::drive_user_turn_inner`] takes
//! `turn_serial` and then the registry briefly to begin/end the slot; the
//! reader-side [`AttachServer::answer_interrupt`] takes the registry alone, so
//! it is never queued behind the operator FIFO or the turn mutex. Nothing takes
//! `turn_serial` while holding the registry. Every method that runs under the
//! registry guard here is synchronous: no `.await`, I/O or blocking send is
//! performed while the fence is held (frame writes are `try_send`).
//!
//! The token firing only requests cancellation. The turn driver races the same
//! token against the turn task, aborts a task whose provider stream never
//! yields, and emits the ordered `Cancelled` terminal chunk, so the normal
//! event projection and persistence fold run exactly as for any cancelled turn.
use super::*;
use crate::adapters::conversation::receiver::TurnScope;
use crate::adapters::conversation::scheduler::RunningTurn;
use crate::adapters::daemon::protocol::{
    InterruptOutcome, InterruptRefusal, SteerOutcome, SteerRefusal, TurnGeneration,
};
use crate::domain::models::conversation_delivery::{PrincipalKey, SessionIncarnation};
use crate::domain::ports::local_trace::TraceRecorder;
use crate::domain::services::conversation_mailbox::Boundary;
use crate::infrastructure::runtime::tui_turn_lifecycle::{
    ConversationRequestHook, SteerRefusal as OfferRefusal, SteerSettled, SteeringMailbox,
};

/// What starts a daemon turn: text a writer or channel typed, or work the
/// paired-conversation scheduler staged (Story 26.3, slice 4).
pub(super) enum TurnInput {
    User(String),
    /// The wake the scheduler staged for this peer under this session incarnation; the
    /// turn re-checks, under the turn lock, that exactly that wake is still staged for it,
    /// in the same incarnation: a `/clear` that ran while it waited replaced the session.
    PeerWake(PrincipalKey, u64, SessionIncarnation),
    /// A message in a shared room named this host's agent (Story 28.2). The turn reads the
    /// room again, under the turn lock, before anything is taken: what it carries is that
    /// naming as the room holds it then.
    RoomNamed {
        room: crate::adapters::shared_room::RoomId,
        naming: crate::adapters::shared_room::EntryHash,
    },
}

/// The origin of the turn that carries a staged wake: never the operator's. A paired
/// peer's wake is judged as a remote peer's; a local session's has its own origin, which
/// holds a local principal and no peer ID, and every restriction of the peer's.
pub(super) fn wake_origin(principal: &PrincipalKey) -> TurnOrigin {
    match principal {
        PrincipalKey::Peer(peer) => TurnOrigin::RemotePeer {
            principal: PolicyPrincipal::rap(peer.clone()),
        },
        PrincipalKey::Local(local) => TurnOrigin::LocalSession {
            principal: local.clone(),
        },
    }
}

/// What kind of turn holds the slot. Only a terminal-origin turn is
/// interruptible from an attachment; its token never leaves the slot except
/// into the turn driver that created it.
enum TurnKind {
    Terminal {
        cancel: CancellationToken,
        interrupted: bool,
    },
    /// Channel-origin turns are tracked so a stale or foreign generation can
    /// be refused as wrong-origin, but their cancellation is never exposed.
    Other,
}

/// How the turn's provider stream has settled so far. Success is only an
/// `EndTurn`; any error, cancellation or token-limit stop is sticky, so a turn
/// can never be reported as completed after one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnSettle {
    Open,
    Completed,
    Unsuccessful,
}

/// How an accepted turn ended, for the body-free completion notice. A turn that
/// never reached a provider terminal (no admission, initialization or fence
/// failure) has no settlement and is never announced.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Settlement {
    Completed,
    Unsuccessful,
}

/// What the ended turn looked like, read under the same registry guard that
/// clears the slot: how it settled and whether a live trusted-local
/// read-write writer (the foreground terminal) existed at that instant.
pub(super) struct SettledTurn {
    pub(super) settlement: Option<Settlement>,
    pub(super) foreground_writer: bool,
}

/// Story 23.9: the one-slot steering mailbox of a terminal turn, bound at the turn's
/// origination to the connection that started it (never to whoever the generation is later
/// projected to).
pub(super) struct SteerBinding {
    pub(super) origin: u64,
    pub(super) mailbox: SteeringMailbox,
}

struct ActiveTurn {
    generation: TurnGeneration,
    kind: TurnKind,
    settle: TurnSettle,
    steer: Option<SteerBinding>,
}

/// The active-turn slot. Mutated only through [`ConnRegistry`] methods, i.e.
/// only under the registry fence.
#[derive(Default)]
pub(super) struct ActiveTurnSlot {
    minted: u64,
    current: Option<ActiveTurn>,
}

impl ActiveTurnSlot {
    fn begin(
        &mut self,
        cancel: Option<&CancellationToken>,
        steer: Option<SteerBinding>,
    ) -> TurnGeneration {
        self.minted += 1;
        let generation = TurnGeneration(self.minted);
        let kind = match cancel {
            Some(cancel) => TurnKind::Terminal {
                cancel: cancel.clone(),
                interrupted: false,
            },
            None => TurnKind::Other,
        };
        self.current = Some(ActiveTurn {
            generation,
            kind,
            settle: TurnSettle::Open,
            // Only a terminal-origin turn is ever steerable.
            steer: steer.filter(|_| cancel.is_some()),
        });
        generation
    }

    /// Fold one provider chunk into the active turn's settle state.
    fn observe(&mut self, chunk: &StreamChunk) {
        let Some(turn) = self.current.as_mut() else {
            return;
        };
        match chunk {
            StreamChunk::Error { .. } => turn.settle = TurnSettle::Unsuccessful,
            StreamChunk::TurnComplete {
                stop_reason,
                explicit_terminal,
            } => match stop_reason.clone().when_explicit(*explicit_terminal) {
                StopReason::EndTurn if turn.settle != TurnSettle::Unsuccessful => {
                    turn.settle = TurnSettle::Completed;
                }
                StopReason::ToolUse => {}
                _ => turn.settle = TurnSettle::Unsuccessful,
            },
            _ => {}
        }
    }

    /// A provider turn that was admitted and ran to its handle's end without
    /// any provider terminal (for example an open-time `SystemNotice(Error)`)
    /// did not complete. Only an `Open` slot of this generation changes.
    fn close_open_unsuccessful(&mut self, generation: TurnGeneration) {
        if let Some(turn) = self.current.as_mut()
            && turn.generation == generation
            && turn.settle == TurnSettle::Open
        {
            turn.settle = TurnSettle::Unsuccessful;
        }
    }

    /// Clear only if the slot still holds `generation`. Returns whether the
    /// cleared turn was terminal-origin and how it settled.
    fn end(&mut self, generation: TurnGeneration) -> Option<(bool, Option<Settlement>)> {
        let current = self.current.as_ref()?;
        if current.generation != generation {
            return None;
        }
        if let Some(steer) = &current.steer {
            // Settlement retires the slot: an unadmitted text is discarded, never inherited.
            steer.mailbox.close();
        }
        let terminal = matches!(current.kind, TurnKind::Terminal { .. });
        let settlement = match current.settle {
            TurnSettle::Open => None,
            TurnSettle::Completed => Some(Settlement::Completed),
            TurnSettle::Unsuccessful => Some(Settlement::Unsuccessful),
        };
        self.current = None;
        Some((terminal, settlement))
    }

    /// Story 23.9: offer `text` to the live terminal turn's one-slot mailbox. The caller has
    /// already authorized the connection; this checks the turn: named generation, started by
    /// `origin`, terminal, not interrupted and not retired.
    fn steer(
        &mut self,
        origin: u64,
        generation: TurnGeneration,
        text: String,
        ordinal: u32,
    ) -> SteerOutcome {
        let refuse = |reason| SteerOutcome::Refused { reason };
        let Some(turn) = self.current.as_ref() else {
            return refuse(SteerRefusal::NoActiveTurn);
        };
        if turn.generation != generation {
            return refuse(SteerRefusal::Stale);
        }
        let Some(steer) = turn.steer.as_ref().filter(|steer| steer.origin == origin) else {
            return refuse(SteerRefusal::WrongOrigin);
        };
        if matches!(
            turn.kind,
            TurnKind::Terminal {
                interrupted: true,
                ..
            }
        ) {
            return refuse(SteerRefusal::Closing);
        }
        match steer.mailbox.offer(text, ordinal) {
            Ok(()) => SteerOutcome::Queued,
            Err(OfferRefusal::Empty) => refuse(SteerRefusal::Empty),
            Err(OfferRefusal::TooLong) => refuse(SteerRefusal::TooLong),
            Err(OfferRefusal::Occupied) => refuse(SteerRefusal::Occupied),
            Err(OfferRefusal::Closed) => refuse(SteerRefusal::Closing),
        }
    }

    /// The connection that started the live turn is gone: its unadmitted text is discarded.
    pub(super) fn origin_gone(&mut self, conn_id: u64) {
        if let Some(steer) = self
            .current
            .as_ref()
            .and_then(|turn| turn.steer.as_ref())
            .filter(|steer| steer.origin == conn_id)
        {
            steer.mailbox.close();
        }
    }

    fn terminal_generation(&self) -> Option<TurnGeneration> {
        self.current
            .as_ref()
            .filter(|turn| matches!(turn.kind, TurnKind::Terminal { .. }))
            .map(|turn| turn.generation)
    }

    fn interrupt(&mut self, generation: TurnGeneration) -> InterruptOutcome {
        let refuse = |reason| InterruptOutcome::Refused { reason };
        let Some(turn) = self.current.as_mut() else {
            return refuse(InterruptRefusal::NoActiveTurn);
        };
        if turn.generation != generation {
            return refuse(InterruptRefusal::Stale);
        }
        match &mut turn.kind {
            TurnKind::Other => refuse(InterruptRefusal::WrongOrigin),
            TurnKind::Terminal { interrupted, .. } if *interrupted => {
                refuse(InterruptRefusal::AlreadyInterrupted)
            }
            TurnKind::Terminal {
                cancel,
                interrupted,
            } => {
                *interrupted = true;
                cancel.cancel();
                if let Some(steer) = &turn.steer {
                    steer.mailbox.close();
                }
                InterruptOutcome::Interrupted
            }
        }
    }
}

impl ConnRegistry {
    /// The connection that may hold the stop capability: registered, granted
    /// read-write, trusted-local and not already closing.
    fn interrupt_writer(&self) -> Option<&Conn> {
        self.approval_writer()
    }

    /// Queue `frame` to the current writer without waiting. A full or closed
    /// queue drops the connection exactly as [`AttachServer::fanout`] does.
    fn project_to_writer(&mut self, frame: DaemonFrame) {
        let Some(writer) = self.interrupt_writer() else {
            return;
        };
        let id = writer.id;
        if writer.tx.try_send(frame).is_err() {
            tracing::info!(
                conn = id,
                "daemon: dropping slow/closed attach connection (turn generation)"
            );
            self.remove(id);
        }
    }

    /// The running turn as one read: its generation and, if its slot holds one, its
    /// cancellation token.
    pub(super) fn active_turn(&self) -> Option<(TurnGeneration, Option<CancellationToken>)> {
        let turn = self.active_turn.current.as_ref()?;
        let token = match turn.kind {
            TurnKind::Terminal { ref cancel, .. } => Some(cancel.clone()),
            TurnKind::Other => None,
        };
        Some((turn.generation, token))
    }

    /// Begin the slot for one turn. `cancel` is `Some` only for a
    /// terminal-origin turn: the slot retains that token for the turn's
    /// lifetime and the generation is projected to the writer.
    pub(super) fn begin_turn(&mut self, cancel: Option<&CancellationToken>) -> TurnGeneration {
        self.begin_turn_bound(cancel, None)
    }

    /// [`Self::begin_turn`] with the steering mailbox of a terminal turn, bound to the
    /// connection that started it (Story 23.9).
    pub(super) fn begin_turn_bound(
        &mut self,
        cancel: Option<&CancellationToken>,
        steer: Option<SteerBinding>,
    ) -> TurnGeneration {
        let generation = self.active_turn.begin(cancel, steer);
        if cancel.is_some() {
            self.project_to_writer(DaemonFrame::ActiveTurn {
                generation: Some(generation),
            });
        }
        generation
    }

    /// Record one operator provider chunk against the active turn.
    pub(super) fn observe_turn_chunk(&mut self, chunk: &StreamChunk) {
        self.active_turn.observe(chunk);
    }

    /// Mark an admitted turn that ended with no provider terminal as
    /// unsuccessful, before [`Self::end_turn`] reads the settlement.
    pub(super) fn close_open_turn_unsuccessful(&mut self, generation: TurnGeneration) {
        self.active_turn.close_open_unsuccessful(generation);
    }

    /// End the slot if it still holds `generation`, telling the writer that no
    /// terminal turn is live any more. `None` when the slot moved on.
    pub(super) fn end_turn(&mut self, generation: TurnGeneration) -> Option<SettledTurn> {
        let foreground_writer = self.interrupt_writer().is_some();
        let (terminal, settlement) = self.active_turn.end(generation)?;
        if terminal {
            self.project_to_writer(DaemonFrame::ActiveTurn { generation: None });
        }
        Some(SettledTurn {
            settlement,
            foreground_writer,
        })
    }

    /// A freshly registered writer learns the live terminal turn at once.
    /// Runs under the same guard that registered it, so it cannot miss a turn
    /// that begins concurrently: that turn's projection finds the writer.
    pub(super) fn project_active_turn_to(&mut self, conn_id: u64) {
        let Some(generation) = self.active_turn.terminal_generation() else {
            return;
        };
        if self.interrupt_writer().map(|conn| conn.id) == Some(conn_id) {
            self.project_to_writer(DaemonFrame::ActiveTurn {
                generation: Some(generation),
            });
        }
    }

    /// The outbound queue of one registered connection.
    pub(super) fn conn_tx(&self, conn_id: u64) -> Option<mpsc::Sender<DaemonFrame>> {
        self.conns
            .iter()
            .find(|conn| conn.id == conn_id)
            .map(|conn| conn.tx.clone())
    }

    /// Story 23.9: authorization and offer in one synchronous step under the registry fence,
    /// exactly as the interrupt: the connection is the registered, live, trusted-local
    /// read-write writer, the writer the daemon last granted, and the one that started the
    /// turn. A writer handoff, removal or turn end lands wholly before or after it.
    pub(super) fn steer_terminal_turn(
        &mut self,
        conn_id: u64,
        current_writer: u64,
        generation: TurnGeneration,
        text: String,
        ordinal: u32,
    ) -> SteerOutcome {
        let refuse = |reason| SteerOutcome::Refused { reason };
        let Some(conn) = self.conns.iter().find(|conn| conn.id == conn_id) else {
            return refuse(SteerRefusal::NotWriter);
        };
        if conn.tier == ConnectionTier::Peer {
            return refuse(SteerRefusal::PeerTier);
        }
        if conn.mode != AttachMode::ReadWrite {
            return refuse(SteerRefusal::ReadOnly);
        }
        if current_writer != conn_id || self.interrupt_writer().map(|conn| conn.id) != Some(conn_id)
        {
            return refuse(SteerRefusal::NotWriter);
        }
        self.active_turn.steer(conn_id, generation, text, ordinal)
    }

    /// Authorization, generation match and token firing in one synchronous
    /// step. `current_writer` is the id of the most recently granted writer,
    /// read by the caller under this same guard.
    pub(super) fn interrupt_terminal_turn(
        &mut self,
        conn_id: u64,
        current_writer: u64,
        generation: TurnGeneration,
    ) -> InterruptOutcome {
        let refuse = |reason| InterruptOutcome::Refused { reason };
        let Some(conn) = self.conns.iter().find(|conn| conn.id == conn_id) else {
            return refuse(InterruptRefusal::NotWriter);
        };
        if conn.tier == ConnectionTier::Peer {
            return refuse(InterruptRefusal::PeerTier);
        }
        if conn.mode != AttachMode::ReadWrite {
            return refuse(InterruptRefusal::ReadOnly);
        }
        if current_writer != conn_id || self.interrupt_writer().map(|conn| conn.id) != Some(conn_id)
        {
            return refuse(InterruptRefusal::NotWriter);
        }
        self.active_turn.interrupt(generation)
    }
}

/// Test-only pause before the fence, so a test can interleave a writer
/// handoff with an interrupt that has already been read off the socket.
#[cfg(test)]
#[derive(Default)]
pub(super) struct InterruptProbe {
    gate: Mutex<Option<Arc<InterruptGate>>>,
}

#[cfg(test)]
pub(super) struct InterruptGate {
    conn_id: u64,
    /// One permit when the gated interrupt has been read and is about to take the fence.
    pub(super) reached: Semaphore,
    /// The gated interrupt proceeds to the fence once a permit is added.
    pub(super) release: Semaphore,
}

#[cfg(test)]
impl InterruptProbe {
    pub(super) async fn arm(&self, conn_id: u64) -> Arc<InterruptGate> {
        let gate = Arc::new(InterruptGate {
            conn_id,
            reached: Semaphore::new(0),
            release: Semaphore::new(0),
        });
        *self.gate.lock().await = Some(gate.clone());
        gate
    }

    async fn before_fence(&self, conn_id: u64) {
        let gate = self.gate.lock().await.clone();
        if let Some(gate) = gate.filter(|gate| gate.conn_id == conn_id) {
            gate.reached.add_permits(1);
            gate.release
                .acquire()
                .await
                .expect("probe semaphore stays open")
                .forget();
        }
    }
}

impl AttachServer {
    /// Reader-side answer to one [`ClientFrame::InterruptTurn`]. Called from the
    /// connection's reader loop, outside the operator FIFO and `turn_serial`.
    /// The reply goes to the connection's own queue, so even a connection the
    /// registry has already dropped hears its honest refusal.
    pub(super) async fn answer_interrupt(
        &self,
        conn_id: u64,
        reply: &mpsc::Sender<DaemonFrame>,
        generation: TurnGeneration,
    ) {
        #[cfg(test)]
        self.interrupt_probe.before_fence(conn_id).await;
        let outcome = {
            let mut registry = self.registry.lock().await;
            let current_writer = self.last_writer_conn_id.load(Ordering::SeqCst);
            registry.interrupt_terminal_turn(conn_id, current_writer, generation)
        };
        if reply
            .try_send(DaemonFrame::InterruptResult {
                generation,
                outcome,
            })
            .is_err()
        {
            tracing::debug!(conn = conn_id, "daemon: interrupt result not delivered");
        }
    }

    /// Reader-side answer to one [`ClientFrame::Steer`] (Story 23.9): outside the operator
    /// FIFO and `turn_serial`, to the connection's own queue. `floor` is this connection's
    /// highest used request number: a number at or below it is refused without touching any
    /// mailbox, whether or not the earlier one was consumed.
    pub(super) async fn answer_steer(
        &self,
        conn_id: u64,
        reply: &mpsc::Sender<DaemonFrame>,
        floor: &mut u32,
        request: u32,
        generation: TurnGeneration,
        text: String,
    ) {
        let outcome = if request <= *floor {
            SteerOutcome::Refused {
                reason: SteerRefusal::DuplicateRequest,
            }
        } else {
            *floor = request;
            let mut registry = self.registry.lock().await;
            let current_writer = self.last_writer_conn_id.load(Ordering::SeqCst);
            registry.steer_terminal_turn(conn_id, current_writer, generation, text, request)
        };
        let _ = reply.try_send(DaemonFrame::SteerOutcome { request, outcome });
    }

    /// Build the runtime (first activity), spawn the approval gate once, drive
    /// the turn. The turn emits to the daemon bus; the forwarder fans out + folds.
    pub(super) async fn drive_user_turn(&self, text: String, recording: Option<TraceRecorder>) {
        self.drive_user_turn_from(text, recording, None).await;
    }

    /// [`Self::drive_user_turn`] for a turn started by connection `origin`, the only one that
    /// may steer it (Story 23.9). `None` (a direct call with no connection) is unsteerable.
    pub(super) async fn drive_user_turn_from(
        &self,
        text: String,
        recording: Option<TraceRecorder>,
        origin: Option<u64>,
    ) {
        if text.trim() == "/clear" {
            let _turn_guard = self.turn_serial.lock().await;
            let _action_guard = self.peer_reply_serial.lock().await;
            // ADR-27-1-02 §4: the session is replaced, not just emptied. Ingress stops and
            // every item, ask and decision of this incarnation is retired before the
            // conversation changes, and a fresh incarnation opens after it whether or not
            // the clearing succeeded.
            self.close_conversation_session();
            if let Some(handler) = self.peer_delivery.read().await.clone() {
                handler.clear_all_taint().await;
            }
            if let Err(error) = clear_conversation_rows(
                &self.pending_drafts,
                &self.peer_row_serial,
                &self.conversation,
                &self.registry,
                self.core.storage.as_ref(),
            )
            .await
            {
                tracing::warn!(%error, "clearing conversation rows failed");
            } else {
                let conversation_id = self.conversation.lock().await.id.clone();
                self.team_proposals
                    .withdraw_conversation(&conversation_id)
                    .await;
                let _row_guard = self.peer_row_serial.lock().await;
                if let Some(runtime) = self.core.built_runtime() {
                    runtime.recipient_context.clear().await;
                }
                self.broadcast_recipient_context().await;
            }
            self.open_conversation_session();
            return;
        }
        let _ = self
            .drive_user_turn_inner(
                text,
                ChannelKind::Terminal,
                None,
                TurnOrigin::Interactive,
                recording,
                origin,
            )
            .await;
    }

    /// Channel-origin work never carries trace authority.
    pub(super) async fn drive_channel_turn(&self, req: ChannelTurnRequest) {
        let _ = self
            .drive_user_turn_inner(
                req.text,
                req.origin,
                Some(req.response_tx),
                TurnOrigin::Channel,
                None,
                None,
            )
            .await;
    }

    /// One ordinary daemon turn, serialized on `turn_serial`. The slot spans
    /// exactly the serialized turn: begun after the mutex is held, ended on
    /// every exit path, and cleared only if it still names this generation.
    pub(super) async fn drive_user_turn_inner(
        &self,
        text: String,
        origin: ChannelKind,
        response_tx: Option<tokio::sync::oneshot::Sender<String>>,
        turn_origin: TurnOrigin,
        recording: Option<TraceRecorder>,
        steer_origin: Option<u64>,
    ) -> Result<(), String> {
        self.drive_turn_inner(
            TurnInput::User(text),
            origin,
            response_tx,
            turn_origin,
            recording,
            steer_origin,
        )
        .await
    }

    /// A turn the conversation scheduler starts: the staged block is its only new input
    /// and its origin is the paired peer or the local session (never the operator). `false`
    /// when there is nothing staged any more (another turn already carried it) or no
    /// conversation is bound.
    pub(super) async fn drive_wake_turn(&self) -> bool {
        let Some(session) = self.conversation_session.get() else {
            return false;
        };
        let Some((principal, wake_id, incarnation)) = session.receiver.staged_wake_claim() else {
            return false;
        };
        let origin = wake_origin(&principal);
        self.drive_turn_inner(
            TurnInput::PeerWake(principal, wake_id, incarnation),
            ChannelKind::Terminal,
            None,
            origin,
            None,
            None,
        )
        .await
        .is_ok()
    }

    /// The running turn's token, when the scheduler may cancel it for an authorized
    /// interrupt: only a turn whose slot holds one (an operator turn or a wake turn).
    pub(super) async fn running_conversation_turn(&self) -> Option<RunningTurn> {
        let (generation, token) = self.registry.lock().await.active_turn()?;
        Some(RunningTurn {
            generation: generation.0,
            token,
        })
    }

    /// Whether the cancelled turn `generation` reported that its hook tree could not
    /// be proved stopped.
    pub(super) fn cleanup_unproved(&self, generation: u64) -> bool {
        self.unproved_cleanup.lock().contains(&generation)
    }

    /// Wait until the turn of `generation` has ended, then say whether its cleanup was clean:
    /// the generation's own end, not the turn lock another waiting turn may take first.
    pub(super) async fn generation_cleanup_proved(&self, generation: u64) -> bool {
        let mut ended = self.generation_ended.subscribe();
        if ended.wait_for(|done| *done >= generation).await.is_err() {
            return false;
        }
        !self.cleanup_unproved(generation)
    }

    pub(super) fn note_generation_ended(&self, generation: u64) {
        self.generation_ended
            .send_modify(|done| *done = (*done).max(generation));
    }

    pub(super) fn note_unproved_cleanup(&self, generation: u64) {
        let mut unproved = self.unproved_cleanup.lock();
        unproved.insert(generation);
        while unproved.len() > 16 {
            unproved.pop_first();
        }
    }

    /// Run the scheduler at the end of a turn, off this task: a turn it starts must
    /// not nest inside the one that just finished.
    fn nudge_conversation(&self, boundary: Boundary) {
        if let Some(session) = self.conversation_session.get() {
            let scheduler = Arc::clone(&session.scheduler);
            tokio::spawn(async move {
                scheduler.run(boundary).await;
            });
        }
    }

    /// Why the daily money cap forbids another turn, when it does. Channel turns and room
    /// turns, whose text no operator typed, stop here; an unreadable ledger stops them too.
    pub(super) async fn daily_budget_refusal(
        &self,
        rt: &crate::adapters::daemon::runtime::DaemonTurnRuntime,
    ) -> Option<String> {
        let config = rt.app_config.load_full();
        if !config.budget.daily_limit_usd.is_some_and(f64::is_finite) {
            return None;
        }
        match rt
            .usage_ledger
            .read_since(
                crate::infrastructure::clock_util::today_start_unix_ms(),
                // A corrupt row must not disappear under a money cap (Story 23.6 AC7): a strict
                // read fails, and the existing unreadable-ledger refusal applies.
                crate::domain::ports::LedgerReadMode::Strict {
                    end_unix_ms: i64::MAX,
                },
            )
            .await
        {
            Ok(entries) => crate::domain::services::budget_gate::daily_budget_stop(&entries, &config)
                .map(|stop| {
                    if stop.unpriced_rows > 0 || stop.unverified_rows > 0 {
                        "Daily budget cannot be checked: some of today's usage is unpriced or unverified. Add the missing [pricing] entries.".to_string()
                    } else {
                        format!(
                            "Daily budget of ${:.2} reached (${:.2} spent today). Raise [budget] daily_limit_usd or wait until tomorrow.",
                            stop.limit_usd, stop.spent_usd
                        )
                    }
                }),
            Err(error) => {
                tracing::warn!(%error, "daemon: usage ledger unreadable");
                Some("Daily budget cannot be checked: usage ledger unreadable.".to_string())
            }
        }
    }

    pub(super) async fn drive_turn_inner(
        &self,
        input: TurnInput,
        origin: ChannelKind,
        response_tx: Option<tokio::sync::oneshot::Sender<String>>,
        turn_origin: TurnOrigin,
        recording: Option<TraceRecorder>,
        steer_origin: Option<u64>,
    ) -> Result<(), String> {
        let turn_guard = self.turn_serial.lock().await;
        // The wake is claimed under the turn lock: another turn may already have
        // carried it while this one waited, and what is staged now must be the wake
        // this turn was started for, never whatever happens to be staged.
        if let TurnInput::PeerWake(peer, id, incarnation) = &input
            && !self
                .conversation_session
                .get()
                .is_some_and(|session| session.receiver.staged_wake_for(peer, *id, *incarnation))
        {
            return Ok(());
        }
        let cancel = CancellationToken::new();
        let terminal =
            origin == ChannelKind::Terminal && matches!(turn_origin, TurnOrigin::Interactive);
        // A wake turn's token lives in the slot too, so the scheduler (and the writer)
        // can stop it; only an operator turn is steerable.
        let cancellable =
            terminal || matches!(input, TurnInput::PeerWake(..) | TurnInput::RoomNamed { .. });
        // Story 23.9: a terminal turn started by a connection gets one steering mailbox,
        // bound to that connection; its outcomes go to that connection's queue and nowhere else.
        let mailbox = match steer_origin.filter(|_| terminal) {
            Some(origin_conn) => {
                let conversation_id = self.conversation.lock().await.id.clone();
                let (settled_tx, mut settled_rx) = mpsc::unbounded_channel();
                let mailbox = SteeringMailbox::remote(conversation_id, settled_tx);
                let generation = {
                    let mut registry = self.registry.lock().await;
                    let origin_tx = registry.conn_tx(origin_conn);
                    let generation = registry.begin_turn_bound(
                        Some(&cancel),
                        Some(SteerBinding {
                            origin: origin_conn,
                            mailbox: mailbox.clone(),
                        }),
                    );
                    if let Some(origin_tx) = origin_tx {
                        tokio::spawn(async move {
                            while let Some(settled) = settled_rx.recv().await {
                                let (request, outcome) = match settled {
                                    SteerSettled::Sent { ordinal } => (ordinal, SteerOutcome::Sent),
                                    SteerSettled::NotSent { ordinal } => {
                                        (ordinal, SteerOutcome::NotSent)
                                    }
                                };
                                let _ = origin_tx
                                    .try_send(DaemonFrame::SteerOutcome { request, outcome });
                            }
                        });
                    }
                    generation
                };
                Some((generation, mailbox))
            }
            None => None,
        };
        let generation = match &mailbox {
            Some((generation, _)) => *generation,
            None => self
                .registry
                .lock()
                .await
                .begin_turn(cancellable.then_some(&cancel)),
        };
        self.share_turn(cancellable.then_some(generation.0)).await;
        // Whatever way this turn ends, its generation is then reported ended.
        let _ended = GenerationEnd {
            server: self,
            generation: generation.0,
        };
        let steering = mailbox.map(|(_, mailbox)| mailbox);
        let channel_turn = matches!(turn_origin, TurnOrigin::Channel);
        let interactive_turn = matches!(turn_origin, TurnOrigin::Interactive);
        let result = self
            .run_serialized_turn(
                input,
                origin,
                response_tx,
                turn_origin,
                cancel,
                recording,
                steering,
                generation,
            )
            .await;
        // The operator fence has already drained every provider chunk, so an
        // admitted run still `Open` here ended without a provider terminal.
        if matches!(result, Ok(true)) {
            self.registry
                .lock()
                .await
                .close_open_turn_unsuccessful(generation);
        }
        let result = result.map(|_| ());
        let settled = self.registry.lock().await.end_turn(generation);
        if settled.is_some() {
            self.share_turn(None).await;
        }
        // This generation is over: a steer bound to it that never rode a request starts
        // a wake of its own instead of waiting for a turn that no longer exists.
        if let Some(session) = self.conversation_session.get() {
            session.receiver.turn_finished(generation.0);
        }
        // Settlement is done: never hold the operator turn mutex across a
        // notice sink (the configured channel post can take seconds).
        drop(turn_guard);
        // The whole turn ended: queue work and a released hold may start now.
        self.nudge_conversation(Boundary::TurnEnd);
        if result.is_ok()
            && let Some(settled) = settled
            && let Some(settlement) = settled.settlement
        {
            let (level, status) = match settlement {
                Settlement::Completed => (crate::domain::models::NoticeLevel::Info, "completed."),
                Settlement::Unsuccessful => (
                    crate::domain::models::NoticeLevel::Advisory,
                    "did not complete.",
                ),
            };
            match origin {
                ChannelKind::Telegram | ChannelKind::Slack if channel_turn => {
                    // The origin already has its direct reply; only local
                    // readers hear that channel-driven work settled.
                    self.notify_local_completion(level, format!("Channel request {status}"))
                        .await;
                }
                ChannelKind::Terminal if interactive_turn && !settled.foreground_writer => {
                    // The originating terminal detached: local readers (for
                    // example a read-only spectator) hear it, then the
                    // configured channel; never an inferred recipient.
                    let summary = format!("Terminal request {status}");
                    self.notify_local_completion(level, summary.clone()).await;
                    self.notify_configured_completion(&summary).await;
                }
                _ => {}
            }
        }
        result
    }

    async fn run_serialized_turn(
        &self,
        input: TurnInput,
        origin: ChannelKind,
        response_tx: Option<tokio::sync::oneshot::Sender<String>>,
        turn_origin: TurnOrigin,
        cancel: CancellationToken,
        recording: Option<TraceRecorder>,
        steering: Option<SteeringMailbox>,
        generation: TurnGeneration,
    ) -> Result<bool, String> {
        *self.active_channel_origin.lock().await = origin;
        *self.pending_channel_response_tx.lock().await =
            response_tx.map(|tx| PendingChannelReply {
                tx,
                fold: crate::domain::services::turn_reply::TurnReplyFold::default(),
            });
        self.operator_turn_active.store(true, Ordering::Release);

        let rt = match self.core.ensure_runtime().await {
            Ok(rt) => rt,
            Err(e) => {
                tracing::error!(error = %e, "daemon: building turn runtime failed");
                self.settle_turn_state().await;
                return Err(e.to_string());
            }
        };
        if matches!(turn_origin, TurnOrigin::Channel)
            && let Some(refusal) = self.daily_budget_refusal(&rt).await
        {
            self.resolve_pending_channel_response(&refusal).await;
            self.settle_turn_state().await;
            return Ok(false);
        }
        self.ensure_approval_gate(rt.approval.clone()).await;

        // This turn's own hook: its steps report under this generation and it can
        // claim only a wake staged for this turn.
        let scope = TurnScope {
            generation: generation.0,
            wake_for: match &input {
                TurnInput::PeerWake(peer, ..) => Some(peer.clone()),
                TurnInput::User(_) | TurnInput::RoomNamed { .. } => None,
            },
            wake_id: match &input {
                TurnInput::PeerWake(_, id, _) => Some(*id),
                TurnInput::User(_) | TurnInput::RoomNamed { .. } => None,
            },
        };
        // A room's turn carries the room's own hook in the one slot a turn has; it never
        // also carries the conversation's.
        let hook = match &input {
            TurnInput::RoomNamed { room, naming } => self.room_hook(room, naming).await,
            TurnInput::User(_) | TurnInput::PeerWake(..) => self
                .conversation_session
                .get()
                .map(|session| session.receiver.scoped(scope) as Arc<dyn ConversationRequestHook>),
        };
        let mut handle = {
            let mut conv = self.conversation.lock().await;
            match input {
                TurnInput::User(text) => {
                    rt.drive_turn_steerable(
                        text,
                        origin,
                        &mut conv,
                        &self.domain_tx,
                        turn_origin,
                        cancel.clone(),
                        recording,
                        steering,
                        hook,
                    )
                    .await
                }
                TurnInput::PeerWake(..) | TurnInput::RoomNamed { .. } => match hook {
                    Some(hook) => rt.drive_wake_turn(
                        &mut conv,
                        &self.domain_tx,
                        turn_origin,
                        cancel.clone(),
                        hook,
                    ),
                    None => {
                        self.settle_turn_state().await;
                        return Ok(false);
                    }
                },
            }
        };

        // `run_turn`'s token reaches tool execution but not a provider stream
        // that never yields, so the driver that owns the join handle races the
        // same token and aborts, exactly as the inbound-peer driver does.
        // `biased`: when both are ready the interrupt wins over a turn that
        // merely raced to its own end.
        let joined = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                handle.abort();
                let joined = (&mut handle).await;
                if joined.as_ref().is_err_and(tokio::task::JoinError::is_cancelled) {
                    // The abort skipped the producer's own join: stop and join its checks here, before
                    // the stop is announced or the next turn admitted.
                    if let Some(host) = rt.hooks.as_ref()
                        && let Err(unsettled) = host.settle_active().await
                    {
                        // The scheduler reads this exact generation's outcome: the turn
                        // lock being released again is not proof the cleanup was clean.
                        self.note_unproved_cleanup(generation.0);
                        let message = format!("{} hook check(s) could not be proved stopped; the stop is not clean.", unsettled.outstanding);
                        #[rustfmt::skip]
                        let _ = self.domain_tx.send(AppEvent::SystemNotice { conversation_id: None, level: crate::domain::models::NoticeLevel::Error, message }); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 23.2b 2br AC6 — the interrupt owner reports that a hook tree could not be proved stopped
                    }
                    // The commands the aborted turn started: every process group is ended
                    // and waited for; one that survives is unproved cleanup as well.
                    let survivors = rt.tools.settle_commands().await;
                    if survivors > 0 {
                        self.note_unproved_cleanup(generation.0);
                        tracing::warn!(survivors, "a cancelled command's process group could not be proved gone");
                        self.core.close_delegation();
                    }
                    // A delegated child the turn left running is cancelled with it: wait until
                    // it has settled, so no request, effect or slot of it outlives the stop.
                    if !self.core.settle_delegated(std::time::Duration::from_secs(10)).await {
                        self.note_unproved_cleanup(generation.0);
                        // Not proved ended: no further worker is launched until the daemon
                        // restarts, and the operator is told so in words.
                        self.core.close_delegation();
                        #[rustfmt::skip]
                        let _ = self.domain_tx.send(AppEvent::SystemNotice { conversation_id: None, level: crate::domain::models::NoticeLevel::Error, message: "A delegated worker could not be proved stopped; the stop is not clean and no further worker will be launched until the daemon restarts.".into() }); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 26.11 F02 — the interrupt owner reports that delegated work could not be proved stopped
                    }
                    self.close_interrupted_turn().await;
                    self.await_operator_fence().await;
                    self.settle_offloads().await;
                    self.settle_turn_state().await;
                    return Ok(false);
                }
                joined
            }
            joined = &mut handle => joined,
        };
        self.await_operator_fence().await;
        self.settle_offloads().await;
        if let Err(e) = joined {
            tracing::warn!(error = ?e, "daemon turn task failed");
            self.settle_turn_state().await;
            return Err(e.to_string());
        }
        self.settle_turn_state().await;
        Ok(true)
    }

    /// Story 23.3r: the producer is joined and the forwarder has folded and saved everything the
    /// turn accepted, so this turn's unadopted tool output is settled against that history
    /// before the turn slot is released (still inside the serialized turn, so no other operator
    /// turn can hold output that this settlement could reclaim). A history whose issuances
    /// cannot be read deletes nothing and is reported to every reader.
    async fn settle_offloads(&self) {
        // Nothing issued this turn (or offload off): no objects to settle, so no re-save either.
        let owed_id = self.conversation.lock().await.id.clone();
        if !self.core.storage.tool_output_owed(&owed_id) {
            return;
        }
        // Reconcile first: the live conversation may show results whose save was refused.
        // Accepted history must carry everything the live one shows before any object is
        // collected; if that save is refused again the pairs are retained.
        let (conversation_id, saved) = {
            let conversation = self.conversation.lock().await;
            (
                conversation.id.clone(),
                self.core.storage.save_conversation(&conversation).await,
            )
        };
        if let Err(error) = saved {
            tracing::error!(%error, "daemon: history save refused; tool output is retained");
            return;
        }
        if let Err(error) = self
            .core
            .storage
            .settle_tool_outputs(&conversation_id)
            .await
        {
            tracing::error!(%error, "daemon: tool-output settlement failed");
            let notice = AppEvent::SystemNotice {
                conversation_id: None,
                level: crate::domain::models::NoticeLevel::Error,
                message: format!(
                    "Tool-output settlement failed ({error}); stored output is retained for recovery."
                ),
            };
            #[rustfmt::skip]
            let _ = self.domain_tx.send(notice); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 23.3r AC4 — the history owner reports a failed tool-output settlement through the forwarder channel, as the hook-unsettled notice does
        }
    }

    async fn await_operator_fence(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let sent = self
            .fence_tx
            .lock()
            .await
            .as_ref()
            .is_some_and(|sender| sender.send(tx).is_ok());
        #[cfg(test)]
        if sent {
            self.fence_enqueued.add_permits(1);
        }
        if !sent || rx.await.is_err() {
            self.fail_pending_channel_response().await;
        }
    }

    /// The abort dropped `run_turn` before it could emit a terminal chunk.
    /// Enqueue the ordered `Cancelled` terminal event behind every chunk the
    /// turn already produced: attachments project it and the forwarder folds it
    /// (an uncommitted partial answer is discarded, committed rows stay saved).
    async fn close_interrupted_turn(&self) {
        let conversation_id = self.conversation.lock().await.id.clone();
        // The aborted turn's record worker may still be syncing (or cutting off) its `end`: the
        // replacement terminal waits for the record to settle.
        crate::infrastructure::runtime::work_record::settle_records(&conversation_id).await;
        let terminal = AppEvent::ProviderChunk {
            conversation_id,
            chunk: StreamChunk::inferred_terminal(StopReason::Cancelled),
        };
        let _ = self.domain_tx.send(terminal); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 21-2 A4 — ordered cancel terminal via the daemon forwarder channel, as inbound_turn's abort path
    }

    /// The per-turn daemon state every exit path resets.
    async fn settle_turn_state(&self) {
        self.fail_pending_channel_response().await;
        self.operator_turn_active.store(false, Ordering::Release);
        *self.active_channel_origin.lock().await = ChannelKind::Terminal;
    }

    pub(in crate::adapters::daemon) async fn fail_pending_channel_response(&self) {
        self.resolve_pending_channel_response(CHANNEL_TURN_FAILED_REPLY)
            .await;
    }

    pub(super) async fn resolve_pending_channel_response(&self, fallback: &str) {
        if let Some(reply) = self.pending_channel_response_tx.lock().await.take() {
            let _ = reply.tx.send(fallback.to_string());
        }
    }
}

mod guest;
#[cfg(test)]
mod tests;

/// Reports a turn's generation ended when the turn's driver ends, on every path.
struct GenerationEnd<'a> {
    server: &'a AttachServer,
    generation: u64,
}

impl Drop for GenerationEnd<'_> {
    fn drop(&mut self) {
        self.server.note_generation_ended(self.generation);
    }
}
