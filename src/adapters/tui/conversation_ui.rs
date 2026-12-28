//! The paired conversation's front door on both writer fronts (Story 26.3, slice 6;
//! EXPERIENCE.md S-THREAD, S-QUEUE · Peer message, Stage receipt line).
//!
//! The thread view ([`crate::adapters::tui::conversation_thread`] and its widget) is host
//! neutral and inert; this module is what makes it act. It owns, per TUI state, the read
//! models of the peers the operator opened, the compose drafts, the held-message list and the
//! queue of requests to the daemon, and it speaks only frames:
//!
//! * a send is `PeerOwner { Converse }` (body on the local socket, every answer body-free) and
//!   its receipts are `PeerOwner { Observe }` polls of the attempt it returned;
//! * what a peer sent, held or not, is `HeldPeerMessages { Thread }`, and the held cards are
//!   `HeldPeerMessages { List | Decide }`.
//!
//! The daemon judges every one of them at dispatch (trusted-local, read-write **and** the
//! connection that is the writer now), so a host that is not the writer holds no weaker copy
//! of the gate: its frames are refused and its drafts stay. The attached writer sends the
//! frames on its own connection; the standalone TUI sends them on a connection of its own
//! ([`crate::infrastructure::runtime::conversation_host`]). Requests are strictly one at a time:
//! the daemon serves a transport-owner request while it watches the connection and refuses
//! anything sent meanwhile.
//!
//! Peer text is never a command and never a heading: it is drawn only inside `│ ` rows with
//! its terminal and bidirectional controls replaced, and a held card says so.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use crate::adapters::daemon::protocol::{
    AgentSendNote, ClientFrame, ConverseIntent, DaemonFrame, HeldPeerAction, HeldPeerItem,
    HeldPeerOutcome, PeerOwnerOutcome, PeerOwnerRequest, RedactedText, SendNote, SendState,
    SessionsAction, SessionsOutcome,
};
use crate::adapters::tui::conversation_thread::{
    Applied, Compose, ComposeRefusal, Lease, SendPlan, SendResult, Speaker, ThreadModel, age_words,
    mode_word, receipt_words, stage_line,
};
use crate::adapters::tui::decision_queue::peer_message::{self, PeerMessagePayload};
use crate::adapters::tui::keymap::Key;
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::presentation::{Surface, reducer};
use crate::adapters::tui::state::TuiState;
use crate::adapters::tui::widgets::conversation_thread::{PeerState, ThreadFrame, visible};
use crate::domain::models::conversation_delivery::{
    DeliveryMode, DeliveryReceipt, LocalAuthor, MessageId, ThreadId,
};

/// How often the open thread is read and the sender's receipts are polled.
const THREAD_POLL: Duration = Duration::from_millis(1_000);
/// How often the held list is read while this client may decide.
const HELD_POLL: Duration = Duration::from_millis(2_000);
/// A request the daemon has not answered in this long is given up (its effect is unknown).
const REQUEST_LIFETIME: Duration = Duration::from_secs(20);
/// Sender attempts followed at once.
const MAX_TRACKED: usize = 8;
/// What the daemon answers when it composed no conversation.
const NO_CONVERSATION: &str = "This daemon holds no peer conversation.";
/// What a peer message is, in the story's own words. It sits above the body: a narrow card
/// clips from the bottom, and this is what the writer must not lose to a long body.
const LABELLED: &str = "Peer messages are labelled and approve nothing.";
/// What a message from another session of this account is. The card's first lines name no
/// pairing, key or host: nothing of that kind stands behind it, and nothing says the sender
/// is verified or a person.
const LOCAL_ORIGIN: &str =
    "Another session of this account sent it. Nobody has checked who or what wrote it.";
/// The sentence for a held card's consequence.
const CONSEQUENCE: &str = "If you let the agent see it, it reads this as a peer message.";
/// The Stage line stays this long after its message reached a final state.
const STAGE_LINE_LINGER: Duration = Duration::from_secs(30);

/// One request to the daemon, queued until the one before it is answered.
#[derive(Clone, Debug)]
enum Request {
    Thread(String),
    HeldList,
    Decide {
        payload: PeerMessagePayload,
        release: bool,
    },
    Converse(SendPlan),
    /// The writer's own reply to a local session's ask: `(session, ask, text)`.
    Reply {
        session: String,
        message: Option<String>,
        body: String,
    },
    Observe(usize),
    /// What became of the messages this session's agent sent to other sessions.
    Sends,
    /// What became of the messages this session's agent sent to paired peers.
    AgentSends,
}

/// What a request in flight will be answered as.
#[derive(Debug)]
struct InFlight {
    request: Request,
    since: Instant,
}

/// A sender attempt whose receipts the view follows.
#[derive(Clone, Debug)]
struct Tracked {
    alias: String,
    attempt: String,
    message: MessageId,
    after: u32,
    terminal: bool,
    last_poll: Option<Instant>,
}

/// The conversation front door of one TUI host.
pub struct ConversationUi {
    /// Whether this client may act on the conversation at all (the writer).
    writer: bool,
    /// The daemon said it holds no conversation (or no daemon is there): stop asking.
    unavailable: Option<String>,
    models: BTreeMap<String, ThreadModel>,
    compose: Compose,
    /// Open asks per peer, as the daemon last reported them.
    asks: BTreeMap<String, usize>,
    host: String,
    epoch: Instant,
    pending: VecDeque<Request>,
    in_flight: Option<InFlight>,
    outbox: VecDeque<ClientFrame>,
    tracked: Vec<Tracked>,
    sends: BTreeMap<u64, SendPlan>,
    deciding: BTreeSet<(String, String)>,
    held: Vec<HeldPeerItem>,
    /// Where each held local message's wait ends, as the last list said: `(peer, message)`
    /// to the label and the instant. A card that vanishes after its instant ran out was
    /// refused as expired, and the writer is told so.
    expiries: BTreeMap<(String, String), (String, Instant)>,
    /// The state each recent send was last announced in, by message ID. A send is announced
    /// once per state.
    sent: BTreeMap<String, SendState>,
    /// Whether the first read of the sends has been taken as the baseline: what ended
    /// before this client looked is for `/sessions`, not a burst of notices.
    sent_seen: bool,
    /// The wake limit already announced, until no send is held by one.
    limit_episode: Option<String>,
    /// The daemon said there is nothing to follow (messaging is off): stop asking.
    sends_off: bool,
    /// A held-list read was answered since the sends were last asked for.
    sends_due: bool,
    /// The model's sends to paired peers: the last read (newest first), when it was read, the
    /// state each was last announced in by `(peer, message)`, whether the first read has
    /// been taken as the baseline, and when the newest one last changed (for the Stage).
    agent: AgentSends,
    /// The daemon said there is nothing to follow for the model's sends: stop asking.
    agents_off: bool,
    last_thread_poll: Option<Instant>,
    last_held_poll: Option<Instant>,
    /// `^X` was pressed in the field: the next `Enter` sends.
    chord: bool,
    /// The newest send's Stage receipt: `(alias, message, when it last changed)`.
    stage: Option<(String, MessageId, Instant)>,
    /// A held-list read is wanted even if the poll is not due (a decision just landed).
    held_wanted: bool,
    /// The standalone TUI: it holds no daemon connection (and so no writer lease) until the
    /// operator first opens a conversation.
    local_front: bool,
    /// Decisions on held results of this session's own background tasks, for the host that
    /// holds their mailbox: the card's message and whether the writer released it.
    owned_decisions: VecDeque<(PeerMessagePayload, bool)>,
    /// The exact ask a jump named: `(alias, message)`. The next read of that thread selects
    /// it (or says it is gone) instead of the newest.
    wanted_ask: Option<(String, MessageId)>,
}

/// What the writer's front keeps of its agent's sends to paired peers.
#[derive(Default)]
struct AgentSends {
    notes: Vec<AgentSendNote>,
    read_at: Option<Instant>,
    /// The last state announced for each send, by its attempt.
    announced: BTreeMap<String, SendState>,
    seeded: bool,
    /// The newest send as `(attempt, state)` and when that last changed.
    newest: Option<((String, SendState), Instant)>,
}

impl Default for ConversationUi {
    fn default() -> Self {
        Self {
            writer: false,
            unavailable: None,
            models: BTreeMap::new(),
            compose: Compose::new(Lease::Observer),
            asks: BTreeMap::new(),
            host: "this host".to_owned(),
            epoch: Instant::now(),
            pending: VecDeque::new(),
            in_flight: None,
            outbox: VecDeque::new(),
            tracked: Vec::new(),
            sends: BTreeMap::new(),
            deciding: BTreeSet::new(),
            held: Vec::new(),
            expiries: BTreeMap::new(),
            sent: BTreeMap::new(),
            sent_seen: false,
            limit_episode: None,
            wanted_ask: None,
            sends_off: false,
            sends_due: false,
            agent: AgentSends::default(),
            agents_off: false,
            last_thread_poll: None,
            last_held_poll: None,
            chord: false,
            stage: None,
            held_wanted: false,
            local_front: false,
            owned_decisions: VecDeque::new(),
        }
    }
}

impl ConversationUi {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn active(&self) -> Option<&str> {
        self.compose.active_peer()
    }
}

/// Whether this client may act on the conversation: the writer. A read-only client holds no
/// drafts it can send and asks the daemon nothing.
pub fn set_writer(state: &mut TuiState, writer: bool) {
    if state.conversation.writer == writer {
        return;
    }
    state.conversation.writer = writer;
    state.conversation.compose.set_lease(if writer {
        Lease::Writer
    } else {
        Lease::Observer
    });
    if !writer {
        // What waits for the daemon is not carried out by a client that lost the lease.
        state.conversation.pending.clear();
        state.conversation.in_flight = None;
        state.conversation.unavailable = None;
        for (_, plan) in std::mem::take(&mut state.conversation.sends) {
            state
                .conversation
                .compose
                .finish_send(plan.token, &SendResult::Refused);
        }
    } else {
        state.conversation.unavailable = None;
        // A writer again: the sends are worth asking for once more.
        state.conversation.sends_off = false;
        state.conversation.agents_off = false;
    }
    state.needs_redraw = true;
}

/// The standalone TUI's front door: it asks the daemon nothing, and takes no writer lease,
/// until the operator opens a conversation.
pub fn install_local(state: &mut TuiState) {
    state.conversation.local_front = true;
}

/// The standalone front that has not taken the writer lease yet: a request to the daemon needs
/// it first.
#[must_use]
pub fn needs_writer(state: &TuiState) -> bool {
    state.conversation.local_front && !state.conversation.writer
}

/// The decisions the writer made on held results of this session's own background tasks since
/// the last call, in order.
pub fn take_owned_decisions(state: &mut TuiState) -> Vec<(PeerMessagePayload, bool)> {
    state.conversation.owned_decisions.drain(..).collect()
}

/// Frames to put on the daemon connection now (at most one: requests are serial).
pub fn take_outbox(state: &mut TuiState) -> Vec<ClientFrame> {
    state.conversation.outbox.drain(..).collect()
}

/// Whether the host has anything to send (so a quiet standalone host opens no connection).
#[must_use]
pub fn wants_connection(state: &TuiState) -> bool {
    state.conversation.writer
        && state.conversation.unavailable.is_none()
        && (!state.conversation.outbox.is_empty()
            || state.conversation.in_flight.is_some()
            || !state.conversation.pending.is_empty()
            || state.conversation.compose.active_peer().is_some())
}

/// `/talk <alias>`: open that peer's conversation (or the last one).
pub fn command(state: &mut TuiState, args: Option<&str>) {
    // The standalone front takes the daemon's writer lease only for a request that is
    // worth one, so every check that needs no daemon comes first.
    let standalone = !state.conversation.writer && state.conversation.local_front;
    if !state.conversation.writer && !standalone {
        notifications::warning(
            state,
            NoticeSource::Peer,
            "A conversation needs the writer: this client is read-only. Nothing was sent.",
        );
        return;
    }
    let named = args.map(str::trim).filter(|alias| !alias.is_empty());
    if let Some(rest) = named.and_then(|named| named.strip_prefix("local ")) {
        reply_local(state, rest, standalone);
        return;
    }
    let alias = match (named, state.conversation.models.keys().next_back()) {
        (Some(alias), _) => alias.to_owned(),
        (None, Some(last)) => state
            .conversation
            .active()
            .map_or_else(|| last.clone(), str::to_owned),
        (None, None) => {
            notifications::info(
                state,
                NoticeSource::Peer,
                "Name the peer: /talk <alias> (the alias `rustain pair` gave it).",
            );
            return;
        }
    };
    if standalone {
        set_writer(state, true);
    }
    open(state, &alias);
}

/// `/talk local <id>[/<question>] <text>`: the writer's own reply to a question a local
/// session put to this one. `<id>` is the one in the session's label; `<question>` is
/// needed only when that session has several open.
fn reply_local(state: &mut TuiState, rest: &str, standalone: bool) {
    let mut parts = rest.trim().splitn(2, char::is_whitespace);
    let (Some(target), Some(text)) = (
        parts.next().filter(|target| !target.is_empty()),
        parts.next().map(str::trim).filter(|text| !text.is_empty()),
    ) else {
        notifications::info(
            state,
            NoticeSource::Peer,
            "Answer a session's question with /talk local <id> <your reply>.",
        );
        return;
    };
    let (session, message) = match target.split_once('/') {
        Some((session, message)) => (session, Some(message.to_owned())),
        None => (target, None),
    };
    let request = Request::Reply {
        session: session.to_owned(),
        message,
        body: text.to_owned(),
    };
    if standalone {
        set_writer(state, true);
    }
    state.conversation.pending.push_back(request);
    state.needs_redraw = true;
}

/// The standalone front holds no daemon connection (and so no writer lease) that it has no
/// use for: the daemon refused the conversation, or the client is not the writer.
#[must_use]
pub fn releases_connection(state: &TuiState) -> bool {
    state.conversation.local_front
        && (!state.conversation.writer || state.conversation.unavailable.is_some())
}

/// Open `alias`'s conversation as the L2 S-THREAD frame. The peer's draft comes back as it
/// was left; the newest ask waiting for a reply is selected, never stolen from a newer choice.
pub fn open(state: &mut TuiState, alias: &str) {
    let ui = &mut state.conversation;
    let host = ui.host.clone();
    ui.models
        .entry(alias.to_owned())
        .or_insert_with(|| ThreadModel::new(&host, alias));
    ui.compose.switch_peer(alias);
    ui.chord = false;
    ui.unavailable = None;
    ui.last_thread_poll = None;
    ui.pending.push_back(Request::Thread(alias.to_owned()));
    reducer::open_peer_thread(state, format!("Conversation · {alias}"));
}

/// Open `alias`'s conversation for one exact ask (`thread/message`, as the roster names it).
/// When the thread is read, that ask is the reply target; if it is gone the operator is told
/// and nothing is selected.
pub fn open_at_ask(state: &mut TuiState, alias: &str, ask: &str) {
    let message = ask.rsplit_once('/').map_or(ask, |(_, message)| message);
    state.conversation.wanted_ask = MessageId::parse(message)
        .ok()
        .map(|message| (alias.to_owned(), message));
    open(state, alias);
}

/// The daemon's roster says a paired peer's message is held for the operator: read the held
/// list now rather than at the next poll, so the card is in Needs you (and `^X q` opens it)
/// when the cue first says so.
pub fn held_ask_arrived(state: &mut TuiState) {
    state.conversation.held_wanted = true;
}

/// Takes the wish for a held-list read ahead of the poll (what the tick does).
#[cfg(test)]
#[must_use]
pub fn take_held_read_wanted(state: &mut TuiState) -> bool {
    std::mem::take(&mut state.conversation.held_wanted)
}

/// Whether the thread frame is the one on top.
#[must_use]
pub fn is_top(state: &TuiState) -> bool {
    state
        .modal_stack
        .top()
        .is_some_and(|frame| frame.surface == Surface::PeerThread)
}

/// What a key did to the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyOutcome {
    Consumed,
    /// Park the draft and leave the frame.
    Leave,
}

/// One key in the thread frame: state only, the host's tick carries any act out.
pub fn on_key(state: &mut TuiState, key: Key) -> KeyOutcome {
    let chord = std::mem::take(&mut state.conversation.chord);
    state.needs_redraw = true;
    if chord {
        if key == Key::Enter {
            send(state);
        }
        return KeyOutcome::Consumed;
    }
    let ui = &mut state.conversation;
    match key {
        Key::Esc | Key::Ctrl('c') => {
            ui.compose.park();
            return KeyOutcome::Leave;
        }
        Key::Ctrl('x') => ui.chord = true,
        Key::Tab => ui.compose.toggle_field(),
        Key::Left => ui.compose.choose(false),
        Key::Right => ui.compose.choose(true),
        Key::Up => cycle_ask(ui, false),
        Key::Down => cycle_ask(ui, true),
        Key::Backspace => {
            ui.compose.backspace();
        }
        Key::Enter => {
            ui.compose.newline();
        }
        Key::Char(c) if !c.is_control() => {
            let mut buf = [0_u8; 4];
            ui.compose.type_text(c.encode_utf8(&mut buf));
        }
        _ => {}
    }
    KeyOutcome::Consumed
}

/// `Up`/`Down` in the thread: move the reply target between the asks still waiting.
fn cycle_ask(ui: &mut ConversationUi, newer: bool) {
    let Some(alias) = ui.compose.active_peer().map(str::to_owned) else {
        return;
    };
    let Some(model) = ui.models.get(&alias) else {
        return;
    };
    let asks: Vec<MessageId> = model
        .open_asks()
        .iter()
        .map(|ask| ask.handle.message.clone())
        .collect();
    if asks.is_empty() {
        return;
    }
    let current = ui
        .compose
        .reply_target()
        .and_then(|handle| asks.iter().position(|message| *message == handle.message));
    let next = match (current, newer) {
        (None, _) => asks.len() - 1,
        (Some(at), true) => (at + 1).min(asks.len() - 1),
        (Some(at), false) => at.saturating_sub(1),
    };
    let target = asks[next].clone();
    ui.compose.select_ask(model, &target);
}

/// `^X Enter`: plan one send and queue it. Nothing leaves the host here.
fn send(state: &mut TuiState) {
    let ui = &mut state.conversation;
    let Some(alias) = ui.compose.active_peer().map(str::to_owned) else {
        return;
    };
    let Some(model) = ui.models.get(&alias) else {
        return;
    };
    match ui.compose.send(model) {
        Ok(plan) => {
            ui.sends.insert(plan.token, plan.clone());
            ui.pending.push_back(Request::Converse(plan));
        }
        Err(refusal) => refuse_send(state, &refusal),
    }
}

fn refuse_send(state: &mut TuiState, refusal: &ComposeRefusal) {
    notifications::warning(state, NoticeSource::Peer, refusal.words());
}

/// `y` or `n` on a held card: release or discard exactly that message at the generation the
/// card was prepared against. A second press while the first is unanswered does nothing.
pub fn decide(state: &mut TuiState, payload: &PeerMessagePayload, release: bool) {
    // A result of this session's own background task is decided in this process, by the
    // host that holds its mailbox: there is no daemon, frame or lease to ask.
    if peer_message::is_owned_peer(&payload.peer) {
        // The card and its open frame go now, in this key's own redraw: the host applies the
        // decision at the top of the loop, after this key was painted, and a screen that
        // waited for that would keep showing a decided card until the next input. If the
        // decision is then refused as stale, the host brings the card back.
        peer_message::remove(
            state,
            &peer_message::key_of(&payload.peer, &payload.message),
        );
        state
            .conversation
            .owned_decisions
            .push_back((payload.clone(), release));
        return;
    }
    let ui = &mut state.conversation;
    if !ui.writer {
        notifications::warning(
            state,
            NoticeSource::Peer,
            "Read-only: writer permission lost.",
        );
        return;
    }
    let marker = (payload.peer.clone(), payload.message.clone());
    if !ui.deciding.insert(marker) {
        return;
    }
    ui.pending.push_back(Request::Decide {
        payload: payload.clone(),
        release,
    });
}

fn frame_for(
    request: &Request,
    tracked: &[Tracked],
    models: &BTreeMap<String, ThreadModel>,
) -> Option<ClientFrame> {
    Some(match request {
        Request::Thread(alias) => ClientFrame::HeldPeerMessages {
            action: HeldPeerAction::Thread {
                alias: alias.clone(),
                cursor: models.get(alias).and_then(|model| model.cursor().cloned()),
            },
        },
        Request::HeldList => ClientFrame::HeldPeerMessages {
            action: HeldPeerAction::List,
        },
        Request::Decide { payload, release } => ClientFrame::HeldPeerMessages {
            action: HeldPeerAction::Decide {
                peer: payload.peer.clone(),
                message: payload.message.clone(),
                incarnation: payload.incarnation,
                generation: payload.generation,
                release: *release,
            },
        },
        Request::Reply {
            session,
            message,
            body,
        } => ClientFrame::HeldPeerMessages {
            action: HeldPeerAction::Reply {
                session: session.clone(),
                message: message.clone(),
                body: RedactedText::new(body.clone()),
            },
        },
        Request::Sends => ClientFrame::SessionsAct {
            action: SessionsAction::Sends,
        },
        Request::AgentSends => ClientFrame::SessionsAct {
            action: SessionsAction::AgentSends,
        },
        Request::Converse(plan) => ClientFrame::PeerOwner {
            request: PeerOwnerRequest::Converse {
                alias: plan.peer.clone(),
                mode: plan.mode,
                intent: plan.reply_to.as_ref().map_or(ConverseIntent::Text, |ask| {
                    ConverseIntent::Reply {
                        thread: ask.thread.as_str().to_owned(),
                        message: ask.message.as_str().to_owned(),
                    }
                }),
                thread: None,
                body: RedactedText::new(plan.body.clone()),
            },
        },
        Request::Observe(index) => {
            let tracked = tracked.get(*index)?;
            ClientFrame::PeerOwner {
                request: PeerOwnerRequest::Observe {
                    attempt: tracked.attempt.clone(),
                    after: tracked.after,
                    wait_ms: 0,
                },
            }
        }
    })
}

/// Both hosts' tick: schedule the reads that are due and move the next request to the outbox.
pub fn tick(state: &mut TuiState) {
    let now = state.notifications.now();
    let ui = &mut state.conversation;
    if let Some(flight) = &ui.in_flight
        && now.saturating_duration_since(flight.since) > REQUEST_LIFETIME
    {
        let lost = ui.in_flight.take().map(|flight| flight.request);
        if matches!(lost, Some(Request::Reply { .. })) {
            notifications::warning(
                state,
                NoticeSource::Peer,
                "The daemon did not answer. If it sent your reply, the session may have it: do not send it again blindly.",
            );
        } else if let Some(Request::Converse(plan)) = lost {
            // Whether the daemon sent it is not known: the text comes back, the receipt line
            // says nothing was confirmed, and the operator is told not to resend blindly.
            ui.compose.finish_send(plan.token, &SendResult::Refused);
            ui.sends.remove(&plan.token);
            notifications::warning(
                state,
                NoticeSource::Peer,
                "The daemon did not answer. If it sent the message, the peer may have it: check the thread before sending again.",
            );
        }
        return tick_pump(state, now);
    }
    if !ui.writer || ui.unavailable.is_some() {
        return;
    }
    // Reads that are due.
    if is_top(state) {
        let ui = &mut state.conversation;
        if ui
            .last_thread_poll
            .is_none_or(|at| now.saturating_duration_since(at) >= THREAD_POLL)
            && let Some(alias) = ui.compose.active_peer().map(str::to_owned)
            && !ui
                .pending
                .iter()
                .any(|request| matches!(request, Request::Thread(_)))
        {
            ui.last_thread_poll = Some(now);
            ui.pending.push_back(Request::Thread(alias));
        }
    }
    let ui = &mut state.conversation;
    if ui.held_wanted
        || (ui
            .last_held_poll
            .is_none_or(|at| now.saturating_duration_since(at) >= HELD_POLL)
            && !ui
                .pending
                .iter()
                .any(|request| matches!(request, Request::HeldList)))
    {
        ui.held_wanted = false;
        ui.last_held_poll = Some(now);
        ui.pending.push_back(Request::HeldList);
    }
    // Once a held-list read has been answered (so the daemon holds a conversation), the same
    // poll also asks what became of this session's own sends: no timer of its own, and
    // nothing asked of a daemon that has said it holds no conversation.
    if ui.sends_due && !ui.local_front {
        ui.sends_due = false;
        if !ui.sends_off
            && !ui
                .pending
                .iter()
                .any(|request| matches!(request, Request::Sends))
        {
            ui.pending.push_back(Request::Sends);
        }
        if !ui.agents_off
            && !ui
                .pending
                .iter()
                .any(|request| matches!(request, Request::AgentSends))
        {
            ui.pending.push_back(Request::AgentSends);
        }
    }
    tick_pump(state, now);
}

fn tick_pump(state: &mut TuiState, now: Instant) {
    let ui = &mut state.conversation;
    if ui.in_flight.is_some() {
        return;
    }
    // Receipts of a send are due before another read.
    let due = ui.tracked.iter().position(|tracked| {
        !tracked.terminal
            && tracked
                .last_poll
                .is_none_or(|at| now.saturating_duration_since(at) >= THREAD_POLL)
    });
    let request = if let Some(index) = due.filter(|_| {
        !ui.pending.iter().any(|request| {
            matches!(
                request,
                Request::Converse(_) | Request::Decide { .. } | Request::Reply { .. }
            )
        })
    }) {
        ui.tracked[index].last_poll = Some(now);
        Request::Observe(index)
    } else if let Some(request) = {
        // The operator's own acts go before the reads that merely refresh the view; among
        // themselves they keep their order.
        let at = ui
            .pending
            .iter()
            .position(|request| {
                matches!(
                    request,
                    Request::Converse(_) | Request::Decide { .. } | Request::Reply { .. }
                )
            })
            .unwrap_or(0);
        ui.pending.remove(at)
    } {
        request
    } else {
        return;
    };
    let Some(frame) = frame_for(&request, &ui.tracked, &ui.models) else {
        return;
    };
    ui.in_flight = Some(InFlight {
        request,
        since: now,
    });
    ui.outbox.push_back(frame);
}

/// The daemon could not be reached (no daemon, the writer lease is another client's, a
/// version mismatch): the client is read-only for the conversation and says why.
pub fn on_down(state: &mut TuiState, reason: &str) {
    let flight = state.conversation.in_flight.take();
    if let Some(InFlight {
        request: Request::Converse(plan),
        ..
    }) = flight
    {
        state
            .conversation
            .compose
            .finish_send(plan.token, &SendResult::Refused);
        state.conversation.sends.remove(&plan.token);
    }
    state.conversation.pending.clear();
    notifications::warning(state, NoticeSource::Peer, reason.to_owned());
    if state.conversation.local_front {
        // A later `/talk` tries again.
        set_writer(state, false);
    } else {
        state.conversation.unavailable = Some(reason.to_owned());
    }
    state.needs_redraw = true;
}

/// A held-message or thread answer from the daemon.
pub fn on_held(state: &mut TuiState, outcome: HeldPeerOutcome) {
    let flight = state.conversation.in_flight.take();
    let now_ms = state.conversation.now_ms();
    match outcome {
        HeldPeerOutcome::Items { items } => on_items(state, items),
        HeldPeerOutcome::Thread {
            alias,
            host,
            watch,
            open_asks,
        } => {
            let ui = &mut state.conversation;
            let model = ui
                .models
                .entry(alias.clone())
                .or_insert_with(|| ThreadModel::new(&host, &alias));
            model.set_host(&host);
            host.clone_into(&mut ui.host);
            let first = model.cursor().is_none();
            // A refused read (a cursor of another session, or one no longer served) is read
            // again from scratch; nothing was applied.
            if let Applied::Refused(_) = model.apply(watch, now_ms) {
                model.forget_cursor();
            }
            model.set_open_asks(open_asks, now_ms);
            ui.asks.insert(alias.clone(), model.open_asks().len());
            // A jump named one ask: that one, or an honest word that it is gone.
            let named = ui
                .wanted_ask
                .take_if(|(wanted, _)| *wanted == alias)
                .map(|(_, message)| message);
            let jumped = named.is_some();
            let mut gone = false;
            if let Some(message) = named {
                gone = !ui.compose.select_ask(model, &message);
            }
            // An ask waiting for a reply is selected the first time the thread is read, never
            // after the operator chose otherwise.
            if first
                && !jumped
                && ui.compose.reply_target().is_none()
                && ui.compose.active_peer() == Some(&alias)
                && let Some(newest) = model
                    .open_asks()
                    .last()
                    .map(|ask| ask.handle.message.clone())
            {
                ui.compose.select_ask(model, &newest);
            }
            if gone {
                notifications::info(
                    state,
                    NoticeSource::Peer,
                    "That ask is no longer waiting. Nothing was selected.",
                );
            }
            state.needs_redraw = true;
        }
        HeldPeerOutcome::Replied => {
            if let Some(InFlight {
                request: Request::Reply { session, .. },
                ..
            }) = flight
            {
                notifications::info(
                    state,
                    NoticeSource::Peer,
                    format!(
                        "Handed your reply to local {} to the daemon.",
                        visible(&session)
                    ),
                );
            }
            state.conversation.held_wanted = true;
        }
        HeldPeerOutcome::Released | HeldPeerOutcome::Discarded => {
            let released = matches!(outcome, HeldPeerOutcome::Released);
            if let Some(InFlight {
                request: Request::Decide { payload, .. },
                ..
            }) = flight
            {
                state
                    .conversation
                    .deciding
                    .remove(&(payload.peer.clone(), payload.message.clone()));
                peer_message::remove(
                    state,
                    &peer_message::key_of(&payload.peer, &payload.message),
                );
                notifications::info(
                    state,
                    NoticeSource::Peer,
                    if released {
                        format!("Released the message from {} to the agent.", payload.alias)
                    } else {
                        format!("Discarded the message from {}.", payload.alias)
                    },
                );
            }
            state.conversation.held_wanted = true;
        }
        HeldPeerOutcome::Refused { reason } => {
            if let Some(InFlight {
                request: Request::Decide { payload, .. },
                ..
            }) = &flight
            {
                state
                    .conversation
                    .deciding
                    .remove(&(payload.peer.clone(), payload.message.clone()));
                state.conversation.held_wanted = true;
            }
            if reason == NO_CONVERSATION {
                state.conversation.unavailable = Some(reason.clone());
                // The background list read is the client's own, not the operator's: a daemon
                // that holds no conversation is the ordinary case and is not announced to a
                // writer who asked for nothing. A request the operator made is answered.
                if matches!(
                    &flight,
                    Some(InFlight {
                        request: Request::HeldList,
                        ..
                    })
                ) {
                    state.needs_redraw = true;
                    return;
                }
            }
            // The daemon's gate said this connection is not the writer now: the draft stays,
            // the field turns read-only.
            if reason.starts_with("Read-only:") {
                set_writer(state, false);
            }
            notifications::warning(state, NoticeSource::Peer, reason);
        }
    }
}

/// The daemon's answer to a sends read. `true` when the answer was this client's own read
/// (whatever it said); any other sessions answer is the operator's `/sessions`, shown as text.
pub fn on_sessions(state: &mut TuiState, outcome: &SessionsOutcome) -> bool {
    if let SessionsOutcome::AgentSends { live, sends } = outcome {
        if matches!(
            state.conversation.in_flight,
            Some(InFlight {
                request: Request::AgentSends,
                ..
            })
        ) {
            state.conversation.in_flight = None;
        }
        if *live {
            follow_agent_sends(state, sends);
        } else {
            state.conversation.agents_off = true;
        }
        return true;
    }
    let SessionsOutcome::Sends { live, sends } = outcome else {
        return false;
    };
    if matches!(
        state.conversation.in_flight,
        Some(InFlight {
            request: Request::Sends,
            ..
        })
    ) {
        state.conversation.in_flight = None;
    }
    if !live {
        state.conversation.sends_off = true;
        return true;
    }
    follow_sends(state, sends);
    true
}

/// One notice per send that reached a state the writer should know of, none for a state
/// already announced, and one warning per episode of a wake limit. Nothing here takes focus
/// or touches a draft.
fn follow_sends(state: &mut TuiState, sends: &[SendNote]) {
    let ui = &mut state.conversation;
    ui.sent
        .retain(|message, _| sends.iter().any(|send| &send.message == message));
    let first = !ui.sent_seen;
    ui.sent_seen = true;
    let mut notices: Vec<(bool, String)> = Vec::new();
    let mut limit_now: Option<String> = None;
    for send in sends {
        if let Some(limit) = &send.limit {
            limit_now.get_or_insert_with(|| limit.clone());
        }
        let before = ui.sent.insert(send.message.clone(), send.state);
        if first || before == Some(send.state) || send.limit.is_some() {
            continue;
        }
        let warn = match send.state {
            SendState::Refused | SendState::Expired | SendState::NotSent | SendState::Unknown => {
                true
            }
            SendState::Held | SendState::Answered => false,
            SendState::Pending | SendState::Queued | SendState::Admitted => continue,
        };
        notices.push((
            warn,
            format!(
                "Your message ({}) to local {}: {}.",
                visible(&send.kind),
                visible(&send.target),
                visible(&send.words)
            ),
        ));
    }
    match &limit_now {
        Some(limit) if ui.limit_episode.as_ref() != Some(limit) => {
            if !first {
                notices.push((
                    true,
                    format!(
                        "Messages this session sent are held by {}. They wait until the other session's writer lets them through.",
                        visible(limit)
                    ),
                ));
            }
            ui.limit_episode = limit_now;
        }
        Some(_) => {}
        None => ui.limit_episode = None,
    }
    for (warn, text) in notices {
        if warn {
            notifications::warning(state, NoticeSource::Session, text);
        } else {
            notifications::info(state, NoticeSource::Session, text);
        }
    }
}

/// One notice per state of each of the agent's sends that the writer should know of, none
/// for a state already announced, none for what was there when this client first looked.
/// The Stage follows the newest. Sends are told apart by their attempt: another peer's message
/// with the same ID is another send, and a peer whose alias changed is the same one.
fn follow_agent_sends(state: &mut TuiState, sends: &[AgentSendNote]) {
    let now = state.notifications.now();
    let ui = &mut state.conversation;
    let first = !ui.agent.seeded;
    ui.agent.seeded = true;
    ui.agent
        .announced
        .retain(|attempt, _| sends.iter().any(|send| &send.attempt == attempt));
    let mut notices: Vec<(bool, String)> = Vec::new();
    for send in sends {
        let before = ui.agent.announced.insert(send.attempt.clone(), send.state);
        if first || before == Some(send.state) {
            continue;
        }
        let warn = match send.state {
            SendState::Refused | SendState::Expired | SendState::NotSent | SendState::Unknown => {
                true
            }
            SendState::Held | SendState::Answered => false,
            SendState::Pending | SendState::Queued | SendState::Admitted => continue,
        };
        notices.push((
            warn,
            format!(
                "Your agent's message ({}) to {} [{}]: {}.",
                visible(&send.kind),
                visible(&send.peer),
                mode_word(send.mode),
                visible(&send.words)
            ),
        ));
    }
    let newest = sends.first().map(|send| (send.attempt.clone(), send.state));
    if newest != ui.agent.newest.as_ref().map(|(seen, _)| seen.clone()) {
        ui.agent.newest = newest.map(|seen| (seen, now));
    }
    ui.agent.notes = sends.to_vec();
    ui.agent.read_at = Some(now);
    for (warn, text) in notices {
        if warn {
            notifications::warning(state, NoticeSource::Peer, text);
        } else {
            notifications::info(state, NoticeSource::Peer, text);
        }
    }
    state.needs_redraw = true;
}

/// The Stage line for the agent's newest send: `agent -> srv [steer] queued 3s`.
fn agent_stage(state: &TuiState) -> Option<(String, Instant)> {
    let ui = &state.conversation;
    let note = ui.agent.notes.first()?;
    let (_, changed) = ui.agent.newest.as_ref()?;
    let final_state = matches!(
        note.state,
        SendState::Answered
            | SendState::Refused
            | SendState::Expired
            | SendState::NotSent
            | SendState::Unknown
    );
    let now = state.notifications.now();
    if final_state && now.saturating_duration_since(*changed) > STAGE_LINE_LINGER {
        return None;
    }
    let since_read = ui
        .agent
        .read_at
        .map_or(0, |at| duration_ms(now.saturating_duration_since(at)));
    let word = match note.state {
        SendState::Pending => "sending",
        SendState::Queued => "queued",
        SendState::Admitted => "admitted",
        SendState::Held => "held",
        SendState::Refused | SendState::Expired => "refused",
        SendState::NotSent => "not sent",
        SendState::Unknown => "unknown",
        SendState::Answered => "answered",
    };
    Some((
        format!(
            "agent -> {} [{}] {word} {}",
            visible(&note.peer),
            mode_word(note.mode),
            age_words(note.age_ms.saturating_add(since_read))
        ),
        *changed,
    ))
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn on_items(state: &mut TuiState, items: Vec<HeldPeerItem>) {
    state.conversation.sends_due = true;
    // Cards for what waits, none for what no longer does.
    let waiting: BTreeSet<(String, String)> = items
        .iter()
        .map(|item| (item.peer.clone(), item.message.clone()))
        .collect();
    for key in peer_message::queued_keys(state) {
        let still = waiting
            .iter()
            .any(|(peer, message)| peer_message::key_of(peer, message) == key);
        if !still {
            peer_message::remove(state, &key);
        }
    }
    // A local message whose wait ran out and that the list no longer holds was refused as
    // expired by the daemon: the card goes, and the writer is told why.
    let now = state.notifications.now();
    let ui = &mut state.conversation;
    let lapsed: Vec<String> = ui
        .expiries
        .iter()
        .filter(|(key, (_, ends))| !waiting.contains(*key) && now >= *ends)
        .map(|(_, (label, _))| label.clone())
        .collect();
    ui.expiries.retain(|key, _| waiting.contains(key));
    for label in lapsed {
        notifications::warning(
            state,
            NoticeSource::Peer,
            format!(
                "The message from {label} waited as long as it could and was refused as expired."
            ),
        );
    }
    for item in &items {
        let body = visible(item.body.clone().into_inner().as_str());
        let mut detail = format!(
            "{} sent a message and it waits for you.\n{}.\n",
            item.label, item.reason
        );
        if let Some(session) = &item.session {
            let waits = if session.waits_ms == 0 {
                "Its wait has run out: it is refused as expired and the sender is told.".to_owned()
            } else {
                format!(
                    "It waits {} more, then it is refused as expired.",
                    age_words(session.waits_ms)
                )
            };
            detail.push_str(&format!(
                "It is {}, in {} mode. {waits}\n{LOCAL_ORIGIN}\n",
                visible(&session.intent),
                mode_word(session.mode)
            ));
            state.conversation.expiries.insert(
                (item.peer.clone(), item.message.clone()),
                (
                    visible(&item.label),
                    now + Duration::from_millis(session.waits_ms),
                ),
            );
        }
        detail.push_str(LABELLED);
        detail.push('\n');
        for row in body.lines().take(40) {
            detail.push_str("│ ");
            detail.push_str(row);
            detail.push('\n');
        }
        detail.push_str(CONSEQUENCE);
        peer_message::show(
            state,
            detail,
            PeerMessagePayload {
                peer: item.peer.clone(),
                // The summary and the notices name a local session as the label does.
                alias: if item.session.is_some() {
                    format!("local {}", visible(&item.alias))
                } else {
                    item.alias.clone()
                },
                message: item.message.clone(),
                incarnation: item.incarnation,
                generation: item.generation,
            },
        );
    }
    state.conversation.held = items;
}

/// A transport-owner answer: the receipt of a send or the events of an attempt.
pub fn on_owner(state: &mut TuiState, outcome: PeerOwnerOutcome) {
    let flight = state.conversation.in_flight.take();
    let now_ms = state.conversation.now_ms();
    let now = state.notifications.now();
    match (flight.map(|flight| flight.request), outcome) {
        (
            Some(Request::Converse(plan)),
            PeerOwnerOutcome::Submitted {
                attempt,
                thread,
                message,
            },
        ) => {
            let ui = &mut state.conversation;
            ui.sends.remove(&plan.token);
            ui.compose.finish_send(plan.token, &SendResult::Handed);
            if let (Ok(thread), Ok(message)) =
                (ThreadId::parse(&thread), MessageId::parse(&message))
            {
                let model = ui
                    .models
                    .entry(plan.peer.clone())
                    .or_insert_with(|| ThreadModel::new("this host", &plan.peer));
                model.note_sent(
                    &thread,
                    &message,
                    LocalAuthor::Writer,
                    plan.mode,
                    &plan.body,
                    plan.reply_to.as_ref().map(|ask| ask.message.clone()),
                    now_ms,
                );
                ui.tracked.retain(|tracked| !tracked.terminal);
                if ui.tracked.len() < MAX_TRACKED {
                    ui.tracked.push(Tracked {
                        alias: plan.peer.clone(),
                        attempt,
                        message: message.clone(),
                        after: 0,
                        terminal: false,
                        last_poll: None,
                    });
                }
                ui.stage = Some((plan.peer, message, now));
            }
        }
        (Some(Request::Converse(plan)), PeerOwnerOutcome::Refused { reason }) => {
            let ui = &mut state.conversation;
            ui.sends.remove(&plan.token);
            ui.compose.finish_send(plan.token, &SendResult::Refused);
            notifications::warning(state, NoticeSource::Peer, reason);
        }
        (Some(Request::Converse(plan)), _) => {
            let ui = &mut state.conversation;
            ui.sends.remove(&plan.token);
            ui.compose.finish_send(plan.token, &SendResult::Refused);
            notifications::warning(
                state,
                NoticeSource::Peer,
                "The daemon answered unexpectedly. Nothing is claimed about the peer.",
            );
        }
        (Some(Request::Observe(index)), PeerOwnerOutcome::Events { observation }) => {
            let ui = &mut state.conversation;
            let Some(tracked) = ui.tracked.get_mut(index) else {
                return;
            };
            tracked.after = u32::try_from(observation.next).unwrap_or(u32::MAX);
            tracked.terminal = observation.terminal;
            let (alias, message) = (tracked.alias.clone(), tracked.message.clone());
            let last = observation
                .events
                .iter()
                .rev()
                .find(|event| !event.late)
                .map(|event| event.receipt.clone());
            let mut answered_after = None;
            if let Some(receipt) = last
                && let Some(model) = ui.models.get_mut(&alias)
            {
                if matches!(receipt, DeliveryReceipt::Answered(_))
                    && let Some(turn) = model.turns().iter().find(|turn| turn.message == message)
                    && !matches!(turn.receipt, Some(DeliveryReceipt::Answered(_)))
                {
                    answered_after = Some(now_ms.saturating_sub(turn.seen_ms));
                }
                model.note_receipt(&message, receipt);
                if ui
                    .stage
                    .as_ref()
                    .is_some_and(|(a, m, _)| *a == alias && *m == message)
                {
                    ui.stage = Some((alias.clone(), message, now));
                }
            }
            if let Some(age) = answered_after {
                notifications::info(
                    state,
                    NoticeSource::Peer,
                    format!(
                        "{alias} answered your request ({})",
                        crate::adapters::tui::conversation_thread::age_words(age)
                    ),
                );
            }
            state.needs_redraw = true;
        }
        (Some(Request::Observe(index)), _) => {
            // The attempt is unknown to this daemon (it restarted): stop following it; the
            // receipt line keeps the last thing that was confirmed.
            if let Some(tracked) = state.conversation.tracked.get_mut(index) {
                tracked.terminal = true;
            }
        }
        _ => {}
    }
}

/// Where a Stage receipt for the newest send stands, one line: `-> srv [steer] queued 3s`.
/// It ends with the delivery and goes quiet shortly after a final state.
#[must_use]
pub fn stage_receipt(state: &TuiState) -> Option<String> {
    // The newer of the operator's own send and the agent's: each from its own record, so a
    // peer that reuses a message ID shows up in neither.
    match (operator_stage(state), agent_stage(state)) {
        (Some((line, at)), Some((agent, agent_at))) => {
            Some(if agent_at > at { agent } else { line })
        }
        (Some((line, _)), None) => Some(line),
        (None, Some((agent, _))) => Some(agent),
        (None, None) => None,
    }
}

/// The Stage line of the operator's own newest send and when it last changed.
fn operator_stage(state: &TuiState) -> Option<(String, Instant)> {
    let ui = &state.conversation;
    let (alias, message, changed) = ui.stage.as_ref()?;
    let model = ui.models.get(alias)?;
    // The line is for the operator's own send: a peer may use the same id for a message of
    // its own, and after a view reset that row comes first.
    let turn = model
        .turns()
        .iter()
        .find(|turn| turn.message == *message && !matches!(turn.speaker, Speaker::Peer(_)))?;
    let final_state = matches!(
        turn.receipt,
        Some(
            DeliveryReceipt::Answered(_)
                | DeliveryReceipt::Refused(_)
                | DeliveryReceipt::NotSent(_)
                | DeliveryReceipt::Unknown(_)
        )
    );
    if final_state
        && state
            .notifications
            .now()
            .saturating_duration_since(*changed)
            > STAGE_LINE_LINGER
    {
        return None;
    }
    let age = ui.now_ms().saturating_sub(turn.seen_ms);
    Some((
        stage_line(alias, turn.mode, turn.receipt.as_ref(), age),
        *changed,
    ))
}

/// The held-message count for a status cue.
#[must_use]
pub fn held_count(state: &TuiState) -> usize {
    state.conversation.held.len()
}

/// The words of a receipt, for tests and the Stage.
#[must_use]
pub fn words(receipt: &DeliveryReceipt) -> String {
    receipt_words(receipt)
}

/// Run `paint` with what the frame is painted from. `None` when no peer is open.
pub fn with_frame<R>(state: &TuiState, paint: impl FnOnce(&ThreadFrame<'_>) -> R) -> Option<R> {
    let ui = &state.conversation;
    let alias = ui.compose.active_peer()?;
    let model = ui.models.get(alias)?;
    let words = match model.last_heard_ms() {
        Some(at) => format!(
            "last heard {} ago",
            crate::adapters::tui::conversation_thread::age_words(ui.now_ms().saturating_sub(at))
        ),
        None => "no word yet".to_owned(),
    };
    let frame = ThreadFrame {
        model,
        compose: &ui.compose,
        peer: PeerState { words, idle: true },
        now_ms: ui.now_ms(),
    };
    Some(paint(&frame))
}

/// The newest unanswered mode word, for tests that need no frame.
#[must_use]
pub fn mode_of(state: &TuiState) -> DeliveryMode {
    state.conversation.compose.mode()
}

/// Paint the frame: the bordered window, then the thread inside it.
pub fn render(
    frame: &mut ratatui::Frame<'_>,
    rect: ratatui::layout::Rect,
    state: &TuiState,
    title: &str,
) {
    use ratatui::layout::Margin;
    use ratatui::style::Style;
    use ratatui::widgets::{Block, Borders, Clear};
    let theme = &state.theme;
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(theme.colors.info_border))
            .style(
                Style::default()
                    .fg(theme.colors.fg_primary)
                    .bg(theme.colors.bg_surface),
            ),
        rect,
    );
    let inner = rect.inner(Margin::new(1, 1));
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    with_frame(state, |view| {
        crate::adapters::tui::widgets::conversation_thread::render(frame, inner, view);
    });
}

#[cfg(test)]
mod tests;
