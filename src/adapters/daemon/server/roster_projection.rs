//! The daemon's roster (Story 26.5, U3): the join of what it knows, sent to the attachments
//! that may read it.
//!
//! Five sources feed one [`RosterProjection`], each replaced whole at its own watermark:
//! the qualified pairings, this daemon's own children, what paired hosts reported (a word, never
//! an authority), the asks and held messages of the paired conversation, and the dialogs a guest
//! link really offered the writer's reader. Nothing here is polled by a client and nothing
//! depends on which thread is open: a change of any source, or a one-second tick for the
//! sources that have no event, rebuilds the view and a changed view is sent.
//!
//! Audience: trusted-local attachments only. The writer is sent rows and exact targets, a
//! read-only mirror the tally alone, a Peer nothing. A target of a peer that is no longer paired,
//! or an offer whose connection lost the writer lease, is simply not in the next view.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

use super::{AttachServer, ConnRegistry};
use crate::adapters::daemon::protocol::{AttachMode, ConnectionTier, DaemonFrame, ReaderEvent};
use crate::adapters::daemon::roster_status::{Standing, StatusHost};
use crate::adapters::rap::{StatusReason, StatusState};
use crate::adapters::share::clock::ShareClock;
use crate::adapters::share::{OfferChoice, OfferKind, PrivateText};
use crate::domain::models::roster::{
    AskFact, ChildFact, ChildState, HeldFact, OfferFact, PairFact, RemoteWord, RoomRosterFacts,
    RosterChange, RosterProjection, RosterView, ScopedRosterEvent, SourceFacts, StatusFact,
    TargetKey, TargetRef,
};
use crate::domain::models::subagent_view::{AttemptKey, InspectionScope};
use crate::domain::models::subagent_view::{ChildUsage, dollars};
use crate::domain::models::{NodeState, WaitReason};

/// The longest label a row carries.
const LABEL_CLIP: usize = 120;
/// How long the session's measured spend is believed before the ledger is read again.
#[cfg(not(test))]
const SPEND_TTL: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(test)]
const SPEND_TTL: std::time::Duration = std::time::Duration::from_secs(3600);
/// How long the pairing list is believed before it is read from disk again.
#[cfg(not(test))]
const PAIRS_TTL: std::time::Duration = std::time::Duration::from_millis(900);
#[cfg(test)]
const PAIRS_TTL: std::time::Duration = std::time::Duration::from_secs(3600);

/// How long the room's items are believed before the room is read again: a room act or an
/// open reads it at once, and the roster's own clock reads it at most this often.
#[cfg(not(test))]
const ROOMS_TTL: std::time::Duration = std::time::Duration::from_millis(900);
#[cfg(test)]
const ROOMS_TTL: std::time::Duration = std::time::Duration::ZERO;

/// What the composition hands the roster beyond the daemon's own state.
pub(in crate::adapters::daemon) struct RosterWorld {
    pub workspace: PathBuf,
    /// What paired hosts reported, when status is composed.
    pub status: Option<Arc<StatusHost>>,
    pub clock: Arc<dyn ShareClock>,
}

/// One dialog a guest link offered, held until it is decided or closed.
pub(super) struct LiveOffer {
    /// The writer connection whose reader the offer came to.
    pub conn: u64,
    pub peer: String,
    pub request_id: String,
    pub offer_id: String,
    pub kind: OfferKind,
    pub text: PrivateText,
    pub choices: Vec<OfferChoice>,
    pub generation: u64,
}

#[derive(Default)]
struct Hub {
    projection: RosterProjection,
    seq: u64,
    announced: bool,
    /// When each target was first seen (the onset of its wait, never its last refresh).
    onsets: HashMap<TargetKey, i64>,
    offers: Vec<LiveOffer>,
    next_offer_generation: u64,
    /// The watermark of the newest gather applied; an older one changes nothing.
    applied: u64,
    pairs: Option<(std::time::Instant, Vec<PairFact>)>,
    /// The session's measured spend as last read, and when.
    spend: Option<(std::time::Instant, Option<u64>)>,
    /// What the session's room asks of this operator as last read, and when.
    rooms: Option<(std::time::Instant, RoomRosterFacts)>,
}

/// Everything the roster keeps of one daemon run.
pub(in crate::adapters::daemon) struct RosterHub {
    inner: Mutex<Hub>,
    world: std::sync::OnceLock<RosterWorld>,
    marks: AtomicU64,
    epoch: u64,
    /// Test only: what the room asks of the operator, in place of the room host's record.
    #[cfg(test)]
    pub(super) rooms_in_test: Mutex<Option<RoomRosterFacts>>,
    /// Test only: pauses an act between its first and its final check.
    #[cfg(test)]
    pub(super) gate: Mutex<Option<Arc<tokio::sync::Barrier>>>,
}

impl Default for RosterHub {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Hub::default()),
            world: std::sync::OnceLock::new(),
            marks: AtomicU64::new(0),
            epoch: u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(1),
            #[cfg(test)]
            rooms_in_test: Mutex::new(None),
            #[cfg(test)]
            gate: Mutex::new(None),
        }
    }
}

fn clip(text: &str) -> String {
    crate::domain::services::peer_text::sanitize_display_line(text)
        .chars()
        .take(LABEL_CLIP)
        .collect()
}

/// The words a row says of a dialog a guest link really offered: its kind and that a control
/// link carries it. Never the call or the question: those are read only by opening the card.
fn offer_summary(offer: &LiveOffer) -> String {
    match offer.kind {
        OfferKind::Tool => "permission (control link)".to_owned(),
        OfferKind::Question => "question (control link)".to_owned(),
    }
}

/// A child's spend in the words a row shows (see [`ChildUsage::words`]).
pub(super) fn spend_text(usage: &ChildUsage) -> Option<String> {
    usage.words()
}

/// What a session's ledger rows cost, in micro-dollars: priced rows only. `None` when any row
/// has no price (the total would be a lower bound, and a lower bound is not a measurement) or
/// the sum is not a finite amount. No rows is a known zero.
pub(super) fn session_spend_micros(
    entries: &[crate::domain::models::UsageLedgerEntry],
    pricing: &std::collections::HashMap<String, crate::domain::models::pricing::PricingConfig>,
) -> Option<u64> {
    let mut total = 0.0_f64;
    for entry in entries {
        total += crate::domain::services::cost_calculator::cost_for_entry(entry, pricing)?;
    }
    (total.is_finite() && total >= 0.0).then(|| (total * 1_000_000.0).round() as u64)
}

fn reported_spend(spend: Option<u64>, allowance: Option<u64>) -> Option<String> {
    let spend = spend?;
    Some(format!(
        "{}{} (peer-reported)",
        dollars(spend),
        allowance
            .map(|limit| format!(" of {}", dollars(limit)))
            .unwrap_or_default()
    ))
}

fn wall_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn child_state(status: NodeState, reason: Option<WaitReason>) -> ChildState {
    match status {
        NodeState::Created | NodeState::Running => ChildState::Working,
        NodeState::Waiting => match reason {
            Some(WaitReason::AwaitingHumanInput | WaitReason::AwaitingPeerResponse) => {
                ChildState::Asking
            }
            _ => ChildState::WaitingOther,
        },
        NodeState::Suspended => ChildState::WaitingOther,
        NodeState::Completed | NodeState::Cancelled => ChildState::Finished,
        NodeState::Failed => ChildState::Failed { settled: false },
    }
}

impl RosterHub {
    /// Test only: the pairings the roster believes, in place of the disk's.
    #[cfg(test)]
    pub(super) fn set_pairs_for_test(&self, pairs: Vec<PairFact>) {
        self.inner.lock().pairs = Some((std::time::Instant::now(), pairs));
    }

    /// The room's items are read again at the next gather.
    pub(super) fn forget_rooms(&self) {
        self.inner.lock().rooms = None;
    }

    /// Whom failed attempts are inspected by: this operator, in this run.
    pub(super) fn scope(&self) -> InspectionScope {
        InspectionScope {
            session: self.epoch.to_string(),
            operator: "writer".to_owned(),
        }
    }

    pub(super) fn world(&self) -> Option<&RosterWorld> {
        self.world.get()
    }

    /// A live offer by its exact reference, for the connection it came to.
    pub(super) fn offer(&self, request_id: &str, offer_id: &str, conn: u64) -> Option<LiveOffer> {
        let hub = self.inner.lock();
        hub.offers
            .iter()
            .find(|o| o.conn == conn && o.request_id == request_id && o.offer_id == offer_id)
            .map(|o| LiveOffer {
                conn: o.conn,
                peer: o.peer.clone(),
                request_id: o.request_id.clone(),
                offer_id: o.offer_id.clone(),
                kind: o.kind,
                text: o.text.clone(),
                choices: o.choices.clone(),
                generation: o.generation,
            })
    }

    /// Whether `target` is, right now, something the roster shows: a target at `generation`, or
    /// (no generation) a row's own `open`.
    pub(super) fn knows(&self, target: &TargetRef, generation: Option<u64>) -> bool {
        let hub = self.inner.lock();
        let view = hub.projection.view(self.epoch, hub.seq);
        match generation {
            Some(generation) => view
                .targets
                .iter()
                .flatten()
                .any(|known| known.target == *target && known.generation == generation),
            None => {
                view.rows
                    .iter()
                    .flatten()
                    .any(|row| row.open.as_ref() == Some(target))
                    || view
                        .targets
                        .iter()
                        .flatten()
                        .any(|known| known.target == *target)
            }
        }
    }

    /// One dialog the reader of writer connection `conn` was offered, or closed.
    pub(super) fn note_reader_event(
        &self,
        conn: u64,
        peer: Option<String>,
        event: &ReaderEvent,
    ) -> bool {
        let mut hub = self.inner.lock();
        match event {
            ReaderEvent::Offer(offer) => {
                let (request_id, offer_id) = (
                    offer.decision.request_id.clone(),
                    offer.decision.offer_id.clone(),
                );
                hub.offers
                    .retain(|o| !(o.request_id == request_id && o.offer_id == offer_id));
                hub.next_offer_generation += 1;
                let generation = hub.next_offer_generation;
                hub.offers.push(LiveOffer {
                    conn,
                    peer: peer.unwrap_or_default(),
                    request_id,
                    offer_id,
                    kind: offer.kind,
                    text: offer.text.clone(),
                    choices: offer.choices.clone(),
                    generation,
                });
                true
            }
            ReaderEvent::OfferClosed { decision } | ReaderEvent::Decided { decision, .. } => {
                let before = hub.offers.len();
                hub.offers.retain(|o| {
                    !(o.conn == conn
                        && o.request_id == decision.request_id
                        && o.offer_id == decision.offer_id)
                });
                hub.offers.len() != before
            }
            // A reader that ended, failed or was closed offers nothing any more.
            ReaderEvent::State(
                crate::adapters::daemon::protocol::ReaderState::Ended { .. }
                | crate::adapters::daemon::protocol::ReaderState::Failed { .. },
            ) => {
                let before = hub.offers.len();
                hub.offers.retain(|o| o.conn != conn);
                hub.offers.len() != before
            }
            _ => false,
        }
    }

    /// The writer of `conn` closed its reader: its grant is ended at the issuer, so none of the
    /// offers it held can be answered any more. Returns whether any was listed.
    pub(super) fn forget_offers(&self, conn: u64) -> bool {
        let mut hub = self.inner.lock();
        let before = hub.offers.len();
        hub.offers.retain(|o| o.conn != conn);
        hub.offers.len() != before
    }

    /// Replace every source with what was just gathered and return the view to send when
    /// anything shown changed (and, once, the first view, empty or not).
    #[allow(clippy::too_many_arguments)]
    fn apply_all(
        &self,
        watermark: u64,
        pairs: Vec<PairFact>,
        children: Vec<ChildFact>,
        status: Vec<StatusFact>,
        asks: Vec<AskFact>,
        held: Vec<HeldFact>,
        rooms: RoomRosterFacts,
        live: impl Fn(u64) -> bool,
        now: i64,
    ) -> Option<RosterView> {
        let mut hub = self.inner.lock();
        // A gather overtaken by a newer one is dropped whole: it must not move a wait's onset
        // or retain/forget targets the newer gather already settled.
        if watermark < hub.applied {
            return None;
        }
        hub.applied = watermark;
        hub.offers.retain(|offer| live(offer.conn));
        let offers: Vec<OfferFact> = hub
            .offers
            .iter()
            .map(|offer| OfferFact {
                peer: offer.peer.clone(),
                request_id: offer.request_id.clone(),
                offer_id: offer.offer_id.clone(),
                summary: offer_summary(offer),
                since: None,
                generation: offer.generation,
            })
            .collect();
        // Onsets: a target keeps the time it was first seen, across any reset of its source.
        let mut seen: Vec<TargetKey> = Vec::new();
        let mut onset = |key: TargetKey, onsets: &mut HashMap<TargetKey, i64>| -> Option<i64> {
            let since = *onsets.entry(key.clone()).or_insert(now);
            seen.push(key);
            Some(since)
        };
        let asks: Vec<AskFact> = asks
            .into_iter()
            .map(|mut fact| {
                let key = TargetRef::Thread {
                    peer: fact.peer.clone(),
                    ask: fact.ask.clone(),
                }
                .key();
                fact.since = onset(key, &mut hub.onsets);
                fact
            })
            .collect();
        let held: Vec<HeldFact> = held
            .into_iter()
            .map(|mut fact| {
                let key = TargetRef::Held {
                    peer: fact.peer.clone(),
                    message: fact.message.clone(),
                }
                .key();
                fact.since = onset(key, &mut hub.onsets);
                fact
            })
            .collect();
        let offers: Vec<OfferFact> = offers
            .into_iter()
            .map(|mut fact| {
                let key = TargetRef::Decision {
                    request_id: fact.request_id.clone(),
                    offer_id: fact.offer_id.clone(),
                }
                .key();
                fact.since = onset(key, &mut hub.onsets);
                fact
            })
            .collect();
        let mut rooms = rooms;
        for item in &mut rooms.items {
            let key = TargetRef::Room {
                room: item.room.clone(),
                entry: item.entry.clone(),
                kind: item.kind,
            }
            .key();
            item.since = onset(key, &mut hub.onsets);
        }
        let children: Vec<ChildFact> = children
            .into_iter()
            .map(|mut fact| {
                if matches!(
                    fact.state,
                    ChildState::Asking | ChildState::Failed { settled: false }
                ) {
                    let key = TargetRef::Child {
                        agent_id: fact.agent_id.clone(),
                        attempt: if matches!(fact.state, ChildState::Failed { .. }) {
                            fact.attempt.clone()
                        } else {
                            None
                        },
                    }
                    .key();
                    let first = onset(key, &mut hub.onsets);
                    fact.waiting_since = fact.waiting_since.or(first);
                }
                fact
            })
            .collect();
        hub.onsets.retain(|key, _| seen.contains(key));
        let mut changed = false;
        let events = [
            SourceFacts::Pairs(pairs),
            SourceFacts::Children(children),
            SourceFacts::Status(status),
            SourceFacts::Asks(asks),
            SourceFacts::Held(held),
            SourceFacts::Offers(offers),
            SourceFacts::Rooms(rooms),
        ];
        for facts in events {
            changed |= hub.projection.apply(ScopedRosterEvent { watermark, facts })
                == RosterChange::Changed;
        }
        if !changed && hub.announced {
            return None;
        }
        hub.announced = true;
        if changed {
            hub.seq += 1;
        }
        Some(hub.projection.view(self.epoch, hub.seq))
    }
}

impl ConnRegistry {
    /// Retain `view` and send it to every trusted-local attachment, by mode. Returns the
    /// connections whose queue was full or closed.
    pub(super) fn publish_roster(&mut self, view: RosterView) -> Vec<u64> {
        let dead = self
            .conns
            .iter()
            .filter(|conn| conn.tier == ConnectionTier::TrustedLocal)
            .filter(|conn| conn.tx.try_send(roster_frame(&view, conn.mode)).is_err())
            .map(|conn| conn.id)
            .collect();
        self.roster = Some(view);
        dead
    }

    /// The late-attach snapshot, empty included: the retained roster as `conn_id` may read it
    /// (rows for the writer, the tally for a mirror), `None` for a peer or an unknown connection.
    pub(super) fn roster_snapshot_for(&self, conn_id: u64) -> Option<DaemonFrame> {
        let view = self.roster.as_ref()?;
        self.conns
            .iter()
            .find(|conn| conn.id == conn_id && conn.tier == ConnectionTier::TrustedLocal)
            .map(|conn| roster_frame(view, conn.mode))
    }
}

/// The frame one attachment of `mode` is sent: rows for the writer, the tally for a mirror.
fn roster_frame(view: &RosterView, mode: AttachMode) -> DaemonFrame {
    DaemonFrame::Roster {
        view: if mode == AttachMode::ReadWrite {
            view.clone()
        } else {
            view.for_mirror()
        },
    }
}

impl AttachServer {
    /// Write the roster to a connection that was just acknowledged, straight to its socket and
    /// not through its queue (which may be small, and is the live changes' alone). `false` when
    /// the write failed.
    pub(super) async fn write_roster_snapshot<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        out: &mut W,
        conn_id: u64,
    ) -> bool {
        let frame = self.registry.lock().await.roster_snapshot_for(conn_id);
        match frame {
            Some(frame) => crate::adapters::daemon::protocol::write_frame(out, &frame)
                .await
                .is_ok(),
            None => true,
        }
    }

    /// Bind what the roster reads beyond the daemon's own state (once).
    pub(in crate::adapters::daemon) fn bind_roster(
        &self,
        workspace: PathBuf,
        status: Option<Arc<StatusHost>>,
        clock: Arc<dyn ShareClock>,
    ) -> bool {
        self.roster
            .world
            .set(RosterWorld {
                workspace,
                status,
                clock,
            })
            .is_ok()
    }

    /// What this daemon's own session is doing, in the one word a paired host may be told:
    /// blocked while a tool approval waits, working while a turn runs, otherwise finished. No
    /// price: a price travels only when the owner's cost switch says so, and none is measured here.
    pub(in crate::adapters::daemon) async fn roster_session_summary(
        &self,
    ) -> crate::adapters::rap::StatusSummary {
        let spend = self.roster_session_spend().await;
        let blocked = !self.approval_gate.pending_tool_ids().await.is_empty();
        let working = self.registry.lock().await.active_turn().is_some();
        let (state, reason) = if blocked {
            (StatusState::Blocked, Some(StatusReason::Permission))
        } else if working {
            (StatusState::Working, None)
        } else {
            (StatusState::Finished, None)
        };
        crate::adapters::rap::StatusSummary {
            state,
            reason,
            spend,
            // The session has no allowance of its own: none is invented.
            allowance: None,
        }
    }

    /// What this session has cost, measured from its own usage ledger and the configured
    /// prices, when (and only when) the owner's configuration lets some peer see prices. The
    /// switch is also applied when the report is made, per peer; this just avoids reading the
    /// ledger for nobody. `None`: no peer may see a price, the ledger is not at hand or not
    /// readable, or a row is unpriced.
    async fn roster_session_spend(&self) -> Option<u64> {
        let host = self.roster.world()?.status.as_ref()?;
        if !host.reports_prices() {
            return None;
        }
        if let Some((at, spend)) = self.roster.inner.lock().spend
            && at.elapsed() < SPEND_TTL
        {
            return spend;
        }
        let runtime = self.core.built_runtime()?;
        let id = {
            let conversation = self.conversation.lock().await;
            conversation
                .session_id
                .clone()
                .unwrap_or_else(|| conversation.id.clone())
        };
        let spend = match runtime.usage_ledger.read_session(&id).await {
            Ok(entries) => session_spend_micros(&entries, &runtime.app_config.load_full().pricing),
            Err(_) => None,
        };
        self.roster.inner.lock().spend = Some((std::time::Instant::now(), spend));
        spend
    }

    /// The pairings qualified now, read from disk at most once per [`PAIRS_TTL`].
    async fn roster_pairs(&self, workspace: &std::path::Path) -> Vec<PairFact> {
        {
            let hub = self.roster.inner.lock();
            if let Some((at, pairs)) = &hub.pairs
                && at.elapsed() < PAIRS_TTL
            {
                return pairs.clone();
            }
        }
        let workspace = workspace.to_path_buf();
        let read = tokio::task::spawn_blocking(move || read_pairs(&workspace))
            .await
            .unwrap_or_default();
        self.roster.inner.lock().pairs = Some((std::time::Instant::now(), read.clone()));
        read
    }

    /// What the session's room asks of this operator: read from the room's record and the
    /// invites it holds, at most once per [`ROOMS_TTL`] unless `fresh`. Nothing while rooms are
    /// off or the session is in no room.
    pub(super) async fn roster_rooms(&self, fresh: bool) -> RoomRosterFacts {
        #[cfg(test)]
        if let Some(facts) = self.roster.rooms_in_test.lock().clone() {
            return facts;
        }
        let Some(host) = self.shared_rooms.get().cloned() else {
            return RoomRosterFacts::default();
        };
        if !fresh
            && let Some((at, facts)) = &self.roster.inner.lock().rooms
            && at.elapsed() < ROOMS_TTL
        {
            return facts.clone();
        }
        let session = self.conversation.lock().await.id.clone();
        let facts = tokio::task::spawn_blocking(move || {
            let mut facts = host
                .view_for(&session, crate::adapters::shared_room::ViewAudience::Writer)
                .map(|view| crate::adapters::daemon::roster_room::room_roster_facts(&view))
                .unwrap_or_default();
            if let Some((cards, _)) = host.push_snapshot(&session) {
                facts
                    .items
                    .extend(crate::adapters::daemon::roster_room::invite_facts(&cards));
            }
            facts
        })
        .await
        .unwrap_or_default();
        self.roster.inner.lock().rooms = Some((std::time::Instant::now(), facts.clone()));
        facts
    }

    /// The daemon's registry nodes as roster facts. A node of ownership `Peer` is a local
    /// mailbox for someone else's agent: it is not owned and cannot be instructed, so its fact
    /// names the peer and the roster shows it as that peer's row, never as `local` (RR-265c-4).
    pub(in crate::adapters::daemon::server) async fn roster_children(&self) -> Vec<ChildFact> {
        let usage = self.node_tree.roster_usage().await;
        let views = self.node_tree.roster_views().await;
        let attempts = self.node_tree.terminal_attempts().await;
        let scope = self.roster.scope();
        let mut facts: Vec<ChildFact> = Vec::new();
        for view in views
            .iter()
            .filter(|view| view.current_status != NodeState::Failed)
        {
            facts.push(ChildFact {
                agent_id: view.agent_id.clone(),
                label: clip(&view.subagent_type),
                state: child_state(view.current_status, view.wait_reason),
                spend: usage.get(&view.agent_id).and_then(spend_text),
                waiting_since: view.waiting_since,
                attempt: None,
                generation: 1,
                peer: peer_of(view.ownership, &view.agent_id),
            });
        }
        for attempt in attempts {
            let settled = self.node_tree.attempt_settled(&scope, &attempt.key).await;
            facts.push(ChildFact {
                agent_id: attempt.row.agent_id.clone(),
                label: clip(&attempt.row.subagent_type),
                state: ChildState::Failed { settled },
                spend: attempt.usage.as_ref().and_then(spend_text),
                waiting_since: None,
                attempt: Some(attempt_text(&attempt.key)),
                generation: 1,
                peer: peer_of(attempt.row.ownership, &attempt.row.agent_id),
            });
        }
        facts
    }

    fn roster_status_facts(&self, world: &RosterWorld) -> Vec<StatusFact> {
        let Some(host) = &world.status else {
            return Vec::new();
        };
        let now = world.clock.now();
        host.rows(now)
            .into_iter()
            .map(|row| {
                let (word, reason, stale, spend) = match row.standing {
                    Standing::Live(summary) => (
                        match summary.state {
                            StatusState::Working => RemoteWord::Working,
                            StatusState::Blocked => RemoteWord::Blocked,
                            StatusState::Finished => RemoteWord::Finished,
                            StatusState::Failed => RemoteWord::Failed,
                        },
                        summary.reason.map(reason_text),
                        false,
                        reported_spend(summary.spend, summary.allowance),
                    ),
                    Standing::Stale { was, reason } => (
                        match was {
                            StatusState::Working => RemoteWord::Working,
                            StatusState::Blocked => RemoteWord::Blocked,
                            StatusState::Finished => RemoteWord::Finished,
                            StatusState::Failed => RemoteWord::Failed,
                        },
                        reason.map(reason_text),
                        true,
                        None,
                    ),
                };
                StatusFact {
                    peer: row.peer.as_str().to_owned(),
                    incarnation: None,
                    word,
                    reason,
                    stale,
                    spend,
                }
            })
            .collect()
    }

    /// Re-gather every source, join them and send the roster if what is shown changed. The
    /// registry lock is held across the join, so two refreshes are never retained out of order
    /// (and an older gather loses to a newer one by watermark).
    pub(in crate::adapters::daemon) async fn refresh_roster(&self) {
        let watermark = self.roster.marks.fetch_add(1, Ordering::SeqCst) + 1;
        let children = self.roster_children().await;
        let (pairs, status) = match self.roster.world() {
            Some(world) => (
                self.roster_pairs(&world.workspace).await,
                self.roster_status_facts(world),
            ),
            None => (Vec::new(), Vec::new()),
        };
        let (asks, held) = match self.held_surface.get() {
            Some(surface) => surface.roster_facts(),
            None => (Vec::new(), Vec::new()),
        };
        let rooms = self.roster_rooms(false).await;
        let dead = {
            let mut reg = self.registry.lock().await;
            let view = self.roster.apply_all(
                watermark,
                pairs,
                children,
                status,
                asks,
                held,
                rooms,
                |conn| self.writer_lease_live(conn),
                wall_ms(),
            );
            let dead = view.map(|view| reg.publish_roster(view));
            dead
        };
        if let Some(dead) = dead {
            self.drop_dead(dead).await;
        }
    }

    /// A reader's event came to writer connection `conn`: remember an offer or forget a closed
    /// one, then tell the roster.
    pub(super) async fn roster_share_event(&self, conn: u64, event: &ReaderEvent) {
        let peer = match event {
            ReaderEvent::Offer(_) => match self.share.get() {
                Some(control) => control.reader_host(conn).await,
                None => None,
            },
            _ => None,
        };
        if self.roster.note_reader_event(conn, peer, event) {
            self.refresh_roster().await;
        }
    }

    /// The writer closed its reader: the offers of that link are no longer something to answer.
    pub(super) async fn roster_reader_closed(&self, conn: u64) {
        if self.roster.forget_offers(conn) {
            self.refresh_roster().await;
        }
    }

    /// The roster's own clock: the sources with no event (pairings, reports) are read again
    /// every second, and the conversation's changes are taken as they come. Ends when the
    /// server is gone.
    pub(in crate::adapters::daemon) fn spawn_roster_loop(
        server: &Arc<AttachServer>,
        shutdown: tokio_util::sync::CancellationToken,
    ) {
        let weak = Arc::downgrade(server);
        let notify = server
            .held_surface
            .get()
            .map(|surface| surface.change_notifier());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                let changed = async {
                    match &notify {
                        Some(notify) => notify.notified().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    _ = tick.tick() => {}
                    () = changed => {}
                }
                let Some(server) = weak.upgrade() else { return };
                server.refresh_roster().await;
            }
        });
    }
}

fn attempt_text(key: &AttemptKey) -> String {
    key.ordinal().to_string()
}

/// The attempt key a roster target names, or `None` for text that is not one.
pub(super) fn attempt_key(
    agent: &crate::domain::models::AgentId,
    text: &str,
) -> Option<AttemptKey> {
    Some(AttemptKey::new(agent.clone(), text.parse().ok()?))
}

fn reason_text(reason: StatusReason) -> String {
    match reason {
        StatusReason::Permission => "permission",
        StatusReason::Question => "question",
        StatusReason::Peer => "peer",
        StatusReason::Error => "error",
    }
    .to_owned()
}

/// The pairings that qualify now: named by the roster, resolved, and standing as a pairing.
fn read_pairs(workspace: &std::path::Path) -> Vec<PairFact> {
    use crate::adapters::peer_authority::{
        EffectivePeers, Standing as Pairing, effective_peers, standing,
    };
    let EffectivePeers::Populated(found) = effective_peers(workspace) else {
        return Vec::new();
    };
    found
        .into_iter()
        .filter(|row| row.unresolved.is_none())
        .filter_map(|row| {
            let peer = row.peer_id?;
            match standing(workspace, &peer) {
                Pairing::Pairing { alias, .. } => Some(PairFact {
                    peer: peer.as_str().to_owned(),
                    label: clip(&alias),
                }),
                _ => None,
            }
        })
        .collect()
}

/// The peer a registry node stands for: `None` for this daemon's own child. An inbound A2A
/// node carries its submitter (the paired peer's id when it came from a pairing); any other
/// peer node is its own peer, named by its node id.
fn peer_of(
    ownership: crate::domain::models::OwnershipKind,
    node: &crate::domain::models::AgentId,
) -> Option<String> {
    if !matches!(ownership, crate::domain::models::OwnershipKind::Peer) {
        return None;
    }
    #[cfg(feature = "a2a")]
    if let Some((submitter, _)) = crate::adapters::a2a::exec::parse_inbound_node_id(node) {
        return Some(submitter.as_str().to_owned());
    }
    Some(node.as_str().to_owned())
}

#[cfg(test)]
#[path = "roster_projection_tests.rs"]
pub(super) mod tests;

#[cfg(test)]
#[path = "roster_spend_tests.rs"]
mod spend_tests;
