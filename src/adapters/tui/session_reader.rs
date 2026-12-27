//! The session reader (Story 26.4, slice S2; ADR-26-4-01): a paired host's agent session, read
//! here through a link it gave.
//!
//! [`SessionReader`] is fed by the daemon's `ShareReader` frames and by keys, and sends
//! nothing itself: a key queues the frames to put on the wire, which the host drains with
//! [`SessionReader::take_outbox`]. It never decides what is true. The state words, the rows,
//! the counts and the reset of a row set are exactly what the last frames said; the reader
//! keeps what it has when the connection breaks and says so, and it says `ended` only when the
//! issuer ended the grant, never because the line went quiet.
//!
//! What it shows is the other host's projection of its session: prose, tool names and whether a
//! tool failed. A tool's input and result text never arrive, so none can be drawn. Every row
//! the other host wrote goes through [`inert`] line by line before it is drawn, so it can
//! neither repaint the screen nor pose as chrome. Typing is refused once, in words: the link
//! is view only. Every key text comes from the keymap table.
//!
//! What the link grants arrives as `Granted` before the rows, and the reader shows exactly
//! that: `VIEW ONLY`, or `CONTROL`. A control link adds two things and nothing else: the Say
//! field, whose text goes through the paired conversation like any message (the host's own
//! policy still decides what happens to it, and a held message is shown as held, never as
//! success), and a stop that names the turn the reader saw running and ends only that one.
//! The Say field and the stop confirmation are refused in words on a view link, and the
//! receipts of a Say are shown in the words the daemon gave them.

use std::cell::Cell;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::{Block, Borders, Clear, Widget};

use crate::adapters::daemon::protocol::{
    ClientFrame, DaemonFrame, GuestDecisionRef, ReaderAct, ReaderEvent, ReaderRow, ReaderState,
    SendState, ShareAction,
};
use crate::adapters::share::{Decision, EndReason, Role};
use crate::adapters::tui::keymap::model::Context;
use crate::adapters::tui::keymap::render::rail_compact;
use crate::adapters::tui::keymap::table_share::{ReaderCmd, labelled_key};
use crate::adapters::tui::room_door::{inert, wrap, wrap_hanging};
use crate::adapters::tui::text_geometry as geom;
use crate::domain::models::conversation_delivery::{DeliveryMode, MAX_BODY_BYTES};

/// Most rows the reader keeps; older ones are dropped and the omitted notice is shown.
pub const ROW_CAP: usize = 2_000;
/// Lines a page key moves.
const PAGE: usize = 8;
/// Longest single line of a row the reader draws, in characters.
const LINE_CHARS: usize = 1_000;

/// Said once when the first typed key is refused on a view link.
pub const VIEW_ONLY_TYPING: &str = "This link is view only: typing sends nothing.";
/// Said when a control key is pressed on a link that cannot steer.
pub const VIEW_ONLY_KEY: &str =
    "This link is view only: it cannot say anything to the session or stop it.";
/// Said by a key that acts on a session the reader is not following.
pub const INPUT_OFF: &str = "Input is off.";
/// Said while a Say has been handed over and no receipt has come back.
pub const SAY_HANDED_OVER: &str = "handed over; a receipt follows. This is not delivery.";
/// Said first when the row set does not reach back to the start.
pub const OMITTED: &str =
    "Older rows are not shown: the reader keeps only the newest part of the session.";
/// Said when the other host's session started over under the same link.
pub const RESET: &str = "The watched session started over; what follows is its new history.";

/// What the client knows about the session it reads.
#[derive(Default)]
pub struct SessionReader {
    open: bool,
    state: Option<ReaderState>,
    rows: Vec<ReaderRow>,
    omitted_before: bool,
    counts: Option<[u16; 3]>,
    notice: Option<&'static str>,
    /// Lines scrolled back from the newest; 0 follows the live feed.
    scroll: usize,
    /// The most the last paint could scroll back, so a key clamps against what is shown.
    max_scroll: Cell<usize>,
    typing_refused: bool,
    /// What the link grants, once the issuer has said.
    role: Option<Role>,
    dialogs: bool,
    /// The turn the watched agent is running now.
    turn: Option<u64>,
    /// The Say field's draft while it is open, and the draft kept when it was parked.
    saying: Option<String>,
    parked: String,
    /// Chosen with the Delivery key; `None` is steer.
    delivery: Option<DeliveryMode>,
    /// The turn a first stop press named; the confirmation stops this one and no other.
    stop_armed: Option<u64>,
    /// The number of the newest Say sent, and its words, kept until a receipt or a refusal
    /// says what became of it (a refused Say gives its draft back).
    say_no: u32,
    sent: Option<String>,
    /// What became of the newest Say, in the receipt's words.
    said: Option<(String, SendState)>,
    /// A sentence of the reader's own: what a key could not do and why.
    local_note: Option<String>,
    /// How many of the host's dialogs wait for this holder's answer, as the queue counts them.
    waiting: usize,
    outbox: Vec<ClientFrame>,
}

impl std::fmt::Debug for SessionReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionReader")
            .field("open", &self.open)
            .field("rows", &self.rows.len())
            .finish_non_exhaustive()
    }
}

fn act(action: ShareAction) -> ClientFrame {
    ClientFrame::ShareAct { action }
}

impl SessionReader {
    /// Whether the reader is on top and owns the keys.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The frames queued since the last call, each to be sent once.
    pub fn take_outbox(&mut self) -> Vec<ClientFrame> {
        std::mem::take(&mut self.outbox)
    }

    fn start(&mut self, state: ReaderState) {
        *self = Self::default();
        self.open = true;
        self.state = Some(state);
    }

    /// Close the reader, forget everything it showed and tell the daemon.
    pub fn close(&mut self) {
        *self = Self::default();
        self.outbox.push(act(ShareAction::Close));
    }

    /// Where this client's own reader stands, as a state read says it. A reader the daemon
    /// holds and this client is not showing opens; an open one takes the state.
    pub fn on_status(&mut self, reader: Option<&ReaderState>) -> bool {
        match (reader, self.open) {
            (Some(state), true) => self.state = Some(state.clone()),
            (Some(ReaderState::Ended { .. }), false) | (None, _) => return false,
            (Some(state), false) => self.start(state.clone()),
        }
        true
    }

    /// Apply the daemon's reader frame. Returns whether it changed what is shown. A closed
    /// reader takes nothing but a new connection: what a daemon says late is not shown.
    pub fn apply(&mut self, frame: &DaemonFrame) -> bool {
        let DaemonFrame::ShareReader { event } = frame else {
            return false;
        };
        if !self.open {
            return match event {
                ReaderEvent::State(state @ ReaderState::Connecting { .. }) => {
                    self.start(state.clone());
                    true
                }
                _ => false,
            };
        }
        match event {
            ReaderEvent::State(state) => {
                self.state = Some(state.clone());
                self.on_state_change();
            }
            ReaderEvent::Rows {
                reset,
                omitted_before,
                rows,
            } => self.on_rows(*reset, *omitted_before, rows),
            ReaderEvent::Counts {
                ordinary,
                elevated,
                consent,
            } => {
                self.counts =
                    (ordinary + elevated + consent > 0).then_some([*ordinary, *elevated, *consent]);
            }
            // Offers and what became of a Say belong to the slices that serve them; a
            // View grant is sent neither.
            ReaderEvent::Granted { role, dialogs } => {
                self.role = Some(*role);
                self.dialogs = *dialogs;
            }
            ReaderEvent::Turn { generation } => {
                self.turn = *generation;
                if self
                    .stop_armed
                    .is_some_and(|armed| Some(armed) != *generation)
                {
                    self.stop_armed = None;
                    self.local_note = Some("That turn is over. Nothing was stopped.".to_owned());
                }
            }
            // Only the newest Say is shown: a receipt of an earlier one is not its answer.
            ReaderEvent::Said { say, words, state } => {
                if *say != self.say_no {
                    return false;
                }
                self.said = Some((inert(words, 200), *state));
                if !matches!(state, SendState::Pending) {
                    self.sent = None;
                }
            }
            ReaderEvent::NotDone { act, reason } => self.on_not_done(*act, reason),
            // Offers belong to the slice that serves dialogs; a control link without the
            // option is sent none.
            // `Decided` is the host's to show (a toast on the issuer's word), and the card is
            // closed by `OfferClosed`.
            ReaderEvent::Offer(_)
            | ReaderEvent::OfferClosed { .. }
            | ReaderEvent::Decided { .. } => return false,
        }
        true
    }

    /// A break or an end leaves nothing to stop and nothing to say to.
    fn on_state_change(&mut self) {
        if self.following() {
            return;
        }
        self.turn = None;
        self.stop_armed = None;
        if let Some(draft) = self.saying.take() {
            self.parked = draft;
        }
    }

    /// An act of this reader did not happen: say why, and give a Say's words back.
    fn on_not_done(&mut self, act: ReaderAct, reason: &str) {
        let reason = inert(reason, 200);
        match act {
            ReaderAct::Say(number) if number == self.say_no => {
                self.said = None;
                if let Some(words) = self.sent.take()
                    && self.saying.is_none()
                {
                    if self.following() {
                        self.saying = Some(words);
                    } else {
                        self.parked = words;
                    }
                }
                self.local_note = Some(format!("Your message was not sent: {reason}"));
            }
            ReaderAct::Say(_) => {
                self.local_note = Some(format!("An earlier message was not sent: {reason}"));
            }
            ReaderAct::Stop => {
                self.stop_armed = None;
                self.local_note = Some(reason);
            }
            // The card keeps the reason too; a refused answer is closed by `OfferClosed`.
            ReaderAct::Decide => {
                self.local_note = Some(format!("Your answer was not confirmed: {reason}"));
            }
        }
    }

    /// The daemon refused an act of this reader before it was handed on (the writer's lease,
    /// no reader to tell): what was waiting on an answer is not going to get one.
    pub fn on_refused(&mut self, reason: &str) -> bool {
        if !self.open {
            return false;
        }
        let number = self.say_no;
        if self.sent.is_some() {
            self.on_not_done(ReaderAct::Say(number), reason);
        } else {
            self.local_note = Some(inert(reason, 200));
        }
        true
    }

    /// Whether the issuer is serving this reader: the only time what it sends can reach anything.
    fn following(&self) -> bool {
        matches!(
            self.state,
            Some(ReaderState::Live | ReaderState::Loading { .. })
        )
    }

    fn on_rows(&mut self, reset: bool, omitted_before: bool, rows: &[ReaderRow]) {
        if reset {
            if !self.rows.is_empty() {
                self.notice = Some(RESET);
            }
            self.rows.clear();
            self.scroll = 0;
            self.omitted_before = omitted_before;
        } else {
            self.omitted_before |= omitted_before;
        }
        for row in rows {
            match self.rows.iter_mut().find(|known| known.id == row.id) {
                Some(known) => *known = row.clone(),
                None => self.rows.push(row.clone()),
            }
        }
        if self.rows.len() > ROW_CAP {
            let drop = self.rows.len() - ROW_CAP;
            self.rows.drain(..drop);
            self.omitted_before = true;
        }
    }

    /// A printable key reached the reader. Typing is refused once, in words; returns whether
    /// this was the first.
    pub fn refuse_typing(&mut self) -> bool {
        !std::mem::replace(&mut self.typing_refused, true)
    }

    /// How the next Say is delivered.
    #[must_use]
    pub fn delivery(&self) -> DeliveryMode {
        self.delivery.unwrap_or(DeliveryMode::Steer)
    }

    /// Whether a dialog offered now may be shown: the link is open, holds the dialogs option
    /// and is loading or live. Anything else is withdrawn.
    #[must_use]
    pub fn takes_offers(&self) -> bool {
        self.open
            && self.controls()
            && self.dialogs
            && matches!(
                self.state,
                Some(ReaderState::Loading { .. } | ReaderState::Live)
            )
    }

    /// How many dialogs wait, as the decision queue counts them.
    pub fn set_waiting(&mut self, waiting: usize) {
        self.waiting = waiting;
    }

    /// Queue the answer to one offered dialog. The fence is checked here, at the effect: the
    /// link must hold the option and be live now, or nothing is queued and the reason is
    /// returned in words.
    ///
    /// # Errors
    /// The sentence to show when no answer was queued.
    pub fn queue_decide(
        &mut self,
        decision: GuestDecisionRef,
        outcome: Decision,
    ) -> Result<(), &'static str> {
        if !(self.open && self.controls() && self.dialogs) {
            return Err("This link does not allow answering the host's dialogs. Nothing was sent.");
        }
        if !matches!(self.state, Some(ReaderState::Live)) {
            return Err("The link is not live now. Nothing was sent.");
        }
        self.outbox
            .push(act(ShareAction::Decide { decision, outcome }));
        Ok(())
    }

    /// Whether the reader steers: the issuer granted a control link.
    fn controls(&self) -> bool {
        self.role == Some(Role::Control)
    }

    /// Whether the Say field is open and owns the printable keys.
    #[must_use]
    pub fn is_saying(&self) -> bool {
        self.saying.is_some()
    }

    /// Type `c` into the Say field. A draft stops growing at the largest message there is.
    pub fn say_char(&mut self, c: char) {
        if let Some(draft) = &mut self.saying
            && draft.len() + c.len_utf8() <= MAX_BODY_BYTES
        {
            draft.push(c);
        }
    }

    fn open_say(&mut self) {
        if !self.controls() {
            self.local_note = Some(VIEW_ONLY_KEY.to_owned());
            return;
        }
        self.saying = Some(std::mem::take(&mut self.parked));
    }

    fn send_say(&mut self) {
        let Some(draft) = self.saying.take() else {
            return;
        };
        if draft.trim().is_empty() {
            self.saying = Some(draft);
            self.local_note = Some("There is nothing to send.".to_owned());
            return;
        }
        self.say_no = self.say_no.wrapping_add(1);
        self.outbox.push(act(ShareAction::Send {
            text: crate::adapters::share::PrivateText::new(draft.clone()),
            mode: self.delivery(),
            say: self.say_no,
        }));
        self.sent = Some(draft);
        self.said = Some((SAY_HANDED_OVER.to_owned(), SendState::Pending));
    }

    fn ask_stop(&mut self) {
        if !self.controls() {
            self.local_note = Some(VIEW_ONLY_KEY.to_owned());
        } else if let Some(turn) = self.turn {
            self.stop_armed = Some(turn);
        } else {
            self.local_note = Some("The agent is not running a turn: nothing to stop.".to_owned());
        }
    }

    fn confirm_stop(&mut self) {
        match self.stop_armed.take() {
            None => {
                self.local_note = Some(format!(
                    "Press {} first to ask for a stop.",
                    rail_compact(Context::ShareReader, ReaderCmd::Stop)
                ));
            }
            // The turn the confirmation named is the only one it may stop.
            Some(turn) if self.turn == Some(turn) => {
                self.outbox.push(act(ShareAction::Stop { turn }));
            }
            Some(_) => {
                self.local_note = Some("That turn is over. Nothing was stopped.".to_owned());
            }
        }
    }

    /// Apply one key command.
    pub fn on_key(&mut self, cmd: ReaderCmd) {
        self.local_note = None;
        let armed = self.stop_armed.is_some();
        if !matches!(cmd, ReaderCmd::ConfirmStop) {
            self.stop_armed = None;
        }
        let page_back = |scroll: usize, by: usize, max: usize| (scroll + by).min(max);
        let max = self.max_scroll.get();
        // The keys that act on the watched session answer for themselves when it is not being
        // followed: nothing they could send would reach it.
        if matches!(
            cmd,
            ReaderCmd::Say | ReaderCmd::Stop | ReaderCmd::ConfirmStop | ReaderCmd::SaySend
        ) && !self.following()
        {
            self.local_note = Some(INPUT_OFF.to_owned());
            return;
        }
        match cmd {
            // `Esc` on a stop confirmation keeps the turn; it does not close the reader.
            ReaderCmd::Close if armed => {}
            ReaderCmd::Close => self.close(),
            ReaderCmd::Up => self.scroll = page_back(self.scroll, 1, max),
            ReaderCmd::PageUp => self.scroll = page_back(self.scroll, PAGE, max),
            ReaderCmd::Down => self.scroll = self.scroll.saturating_sub(1),
            ReaderCmd::PageDown => self.scroll = self.scroll.saturating_sub(PAGE),
            ReaderCmd::Top => self.scroll = max,
            ReaderCmd::Bottom => self.scroll = 0,
            ReaderCmd::Retry => match self.state {
                Some(ReaderState::Failed { .. }) => self.outbox.push(act(ShareAction::Retry)),
                Some(ReaderState::Disconnected) => self.outbox.push(act(ShareAction::Resume)),
                _ => {}
            },
            // The host opens the oldest dialog: the queue is the host's, not the reader's.
            ReaderCmd::Decide => {}
            ReaderCmd::Say => self.open_say(),
            ReaderCmd::Stop => self.ask_stop(),
            ReaderCmd::ConfirmStop => self.confirm_stop(),
            ReaderCmd::SaySend => self.send_say(),
            ReaderCmd::SayPark => {
                if let Some(draft) = self.saying.take() {
                    self.parked = draft;
                }
            }
            ReaderCmd::Delivery => {
                self.delivery = Some(match self.delivery() {
                    DeliveryMode::Steer => DeliveryMode::Queue,
                    DeliveryMode::Queue => DeliveryMode::Interrupt,
                    DeliveryMode::Interrupt | DeliveryMode::Hold => DeliveryMode::Steer,
                });
            }
            ReaderCmd::Backspace => {
                if let Some(draft) = &mut self.saying {
                    draft.pop();
                }
            }
        }
    }

    // ── paint ────────────────────────────────────────────────────────────────

    fn retry_key() -> String {
        rail_compact(Context::ShareReader, ReaderCmd::Retry)
    }

    /// The state in the words the reader shows.
    fn state_words(&self) -> String {
        match &self.state {
            None => "Waiting for the first answer.".to_owned(),
            Some(ReaderState::Connecting { waited_ms }) => {
                format!("Connecting to the host... {} s", waited_ms / 1_000)
            }
            Some(ReaderState::Loading { received }) => {
                format!("Loading the session: {} received.", bytes(*received))
            }
            Some(ReaderState::Live) => "Live.".to_owned(),
            Some(ReaderState::Disconnected) => format!(
                "Disconnected. Showing what arrived; reconnecting. Press {} to reconnect now.",
                Self::retry_key()
            ),
            Some(ReaderState::Failed { cause }) => format!(
                "The first load failed: {}. Press {} to try again.",
                inert(cause, 120),
                Self::retry_key()
            ),
            Some(ReaderState::Ended { why }) => ended_words(*why).to_owned(),
        }
    }

    /// What the link allows, as the first row says it.
    fn role_words(&self) -> String {
        match self.role {
            None => {
                "Another host's agent session. Waiting to learn what this link allows.".to_owned()
            }
            Some(Role::View) => {
                "VIEW ONLY: you read another host's agent session. Nothing you type reaches it."
                    .to_owned()
            }
            Some(Role::Control) => {
                let dialogs = if self.dialogs {
                    " You may also answer its ordinary permission dialogs."
                } else {
                    ""
                };
                format!(
                    "CONTROL: you read another host's agent session, say things to it and stop \
                     its current turn. Its host's policy still decides what happens to what \
                     you say.{dialogs}"
                )
            }
        }
    }

    fn head(&self, width: usize) -> Vec<String> {
        let mut rows = wrap(&self.role_words(), width);
        rows.extend(wrap(&self.state_words(), width));
        if self.controls() && self.turn.is_some() {
            rows.extend(wrap("The agent is running a turn.", width));
        }
        if let Some(notice) = self.notice {
            rows.extend(wrap(notice, width));
        }
        if let Some([ordinary, elevated, consent]) = self.counts {
            rows.extend(wrap(
                &format!(
                    "Decisions wait on the host: {ordinary} ordinary, {elevated} elevated, \
                     {consent} consent. They are decided there."
                ),
                width,
            ));
        }
        if self.waiting > 0 {
            rows.extend(wrap(
                &format!(
                    "{} dialog{} of the host's agent wait{} for your answer. Press {} to open the oldest.",
                    self.waiting,
                    if self.waiting == 1 { "" } else { "s" },
                    if self.waiting == 1 { "s" } else { "" },
                    rail_compact(Context::ShareReader, ReaderCmd::Decide)
                ),
                width,
            ));
        }
        if let Some((words, _)) = &self.said {
            rows.extend(wrap(&format!("Your last message: {words}"), width));
        }
        if self.stop_armed.is_some() {
            let keep = labelled_key(Context::ShareReader, ReaderCmd::Close.into());
            rows.extend(wrap(
                &format!(
                    "Stop the turn the agent is running now? Press {} to stop it, [{keep}] to keep it.",
                    rail_compact(Context::ShareReader, ReaderCmd::ConfirmStop),
                ),
                width,
            ));
        }
        if let Some(note) = &self.local_note {
            rows.extend(wrap(note, width));
        }
        if self.typing_refused {
            let refusal = if self.controls() {
                format!(
                    "Press {} to say something to the session.",
                    rail_compact(Context::ShareReader, ReaderCmd::Say)
                )
            } else {
                VIEW_ONLY_TYPING.to_owned()
            };
            rows.extend(wrap(&refusal, width));
        }
        rows
    }

    /// The Say field: what it is for, then the draft, newest rows last.
    fn foot(&self, width: usize) -> Vec<String> {
        let Some(draft) = &self.saying else {
            return Vec::new();
        };
        let mode = match self.delivery() {
            DeliveryMode::Steer => "steer: it reads this at its next step",
            DeliveryMode::Queue => "queue: it reads this after its current turn",
            DeliveryMode::Interrupt => "interrupt: stops its step; its host must allow it",
            DeliveryMode::Hold => "hold",
        };
        let mut rows = wrap(
            &format!(
                "Say ({mode}; {} changes it):",
                rail_compact(Context::ShareSay, ReaderCmd::Delivery)
            ),
            width,
        );
        let typed = wrap_hanging(&format!("{draft}_"), "> ", "  ", width);
        let keep = typed.len().saturating_sub(3);
        rows.extend(typed.into_iter().skip(keep));
        rows
    }

    /// Every row as wrapped lines, oldest first.
    fn lines(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        if self.omitted_before {
            lines.extend(wrap(OMITTED, width));
        }
        for row in &self.rows {
            let who = match row.speaker.as_str() {
                "user" => "Operator".to_owned(),
                "agent" => "Agent".to_owned(),
                "peer" => "Peer".to_owned(),
                other => inert(other, 12),
            };
            let mut first = true;
            for line in row.text.split('\n') {
                let line = inert(line, LINE_CHARS);
                if line.is_empty() && !(first && row.tool.is_none()) {
                    continue;
                }
                let lead = if first {
                    format!("{who}: ")
                } else {
                    "  ".to_owned()
                };
                lines.extend(wrap_hanging(&line, &lead, "  ", width));
                first = false;
            }
            if let Some(tool) = &row.tool {
                let lead = if first {
                    format!("{who}: ")
                } else {
                    "  ".to_owned()
                };
                let status = if tool.is_error { "failed" } else { "ok" };
                lines.extend(wrap_hanging(
                    &format!("tool {} {status}", inert(&tool.name, 60)),
                    &lead,
                    "  ",
                    width,
                ));
            }
        }
        if lines.is_empty() {
            lines.push("Nothing to show yet.".to_owned());
        }
        lines
    }

    fn rail(&self) -> Vec<String> {
        let key = |context: Context, cmd: ReaderCmd, label: &str| {
            format!("{} {label}", rail_compact(context, cmd))
        };
        let close = |label: &str| {
            format!(
                "[{}] {label}",
                labelled_key(Context::ShareReader, ReaderCmd::Close.into())
            )
        };
        if self.saying.is_some() {
            return vec![
                key(Context::ShareSay, ReaderCmd::SaySend, "Send"),
                key(Context::ShareSay, ReaderCmd::Delivery, "Delivery"),
                format!(
                    "[{}] Park",
                    labelled_key(Context::ShareSay, ReaderCmd::SayPark.into())
                ),
            ];
        }
        if self.stop_armed.is_some() {
            return vec![
                key(Context::ShareReader, ReaderCmd::ConfirmStop, "Stop it"),
                close("Keep it"),
            ];
        }
        let mut items = Vec::new();
        if matches!(
            self.state,
            Some(ReaderState::Failed { .. } | ReaderState::Disconnected)
        ) {
            items.push(key(Context::ShareReader, ReaderCmd::Retry, "Retry"));
        }
        if self.waiting > 0 {
            items.push(key(Context::ShareReader, ReaderCmd::Decide, "Decide"));
        }
        if self.controls() {
            items.push(key(Context::ShareReader, ReaderCmd::Say, "Say"));
            items.push(key(Context::ShareReader, ReaderCmd::Stop, "Stop"));
        }
        items.push(key(Context::ShareReader, ReaderCmd::Up, "Scroll"));
        items.push(key(Context::ShareReader, ReaderCmd::PageUp, "Page"));
        items.push(key(Context::ShareReader, ReaderCmd::Top, "Oldest"));
        if self.scroll > 0 {
            items.push(key(Context::ShareReader, ReaderCmd::Bottom, "Latest"));
        }
        items.push(close("Close"));
        items
    }

    /// Paint the reader into `area`: the state pinned on top, the rail pinned at the bottom,
    /// the rows between, following the newest unless the writer scrolled back.
    pub fn draw(&self, area: Rect, buf: &mut Buffer) {
        if area.width < 4 || area.height < 3 {
            return;
        }
        Clear.render(area, buf);
        let block = Block::default().borders(Borders::ALL).title(" Watching ");
        let inner = block.inner(area);
        block.render(area, buf);
        let width = usize::from(inner.width);
        let height = usize::from(inner.height);
        let rail = pack(&self.rail(), width);
        let rail_rows = rail.len().min(height.saturating_sub(1));
        let spare = height - rail_rows;
        let foot = self.foot(width);
        let foot_rows = foot.len().min(spare.saturating_sub(1));
        let head = self.head(width);
        // The rows keep at least one line: the head gives way, never the rows or the rail.
        let head_rows = head.len().min(spare.saturating_sub(foot_rows + 1));
        let room = spare - foot_rows - head_rows;
        let lines = self.lines(width);
        let max = lines.len().saturating_sub(room);
        self.max_scroll.set(max);
        let first = max - self.scroll.min(max);
        let plain = Style::default();
        let mut y = inner.y;
        for text in head.iter().take(head_rows) {
            buf.set_stringn(inner.x, y, text, width, plain);
            y += 1;
        }
        for text in lines.iter().skip(first).take(room) {
            buf.set_stringn(inner.x, y, text, width, plain);
            y += 1;
        }
        let foot_top = inner.y + u16::try_from(head_rows + room).unwrap_or(u16::MAX);
        for (row, text) in foot.iter().skip(foot.len() - foot_rows).enumerate() {
            let at = foot_top + u16::try_from(row).unwrap_or(u16::MAX);
            buf.set_stringn(inner.x, at, text, width, plain);
        }
        let rail_top = inner.y + u16::try_from(spare).unwrap_or(u16::MAX);
        for (row, text) in rail.iter().take(rail_rows).enumerate() {
            let at = rail_top + u16::try_from(row).unwrap_or(u16::MAX);
            buf.set_stringn(inner.x, at, text, width, plain);
        }
    }
}

/// What the issuer ending a grant says to the reader. `ended` is never said for a broken line.
fn ended_words(why: EndReason) -> &'static str {
    match why {
        EndReason::LinkRevoked => "Ended: the host revoked this link. It opens nothing now.",
        EndReason::PeerRevoked => "Ended: the host ended its pairing with you.",
        EndReason::SessionEnded => "Ended: the watched session ended.",
        EndReason::SharingOff => "Ended: the host turned sharing off.",
        EndReason::Restarted => "Ended: the host restarted. A new link is needed.",
        EndReason::WriterLeft => "Ended: the host's operator left. A new link is needed.",
    }
}

/// `812 B`, `3.4 KB`, `1.2 MB`.
fn bytes(count: u64) -> String {
    match count {
        0..=1_023 => format!("{count} B"),
        1_024..=1_048_575 => format!("{}.{} KB", count / 1_024, count % 1_024 * 10 / 1_024),
        _ => {
            let mb = count / 1_048_576;
            format!("{mb}.{} MB", count % 1_048_576 * 10 / 1_048_576)
        }
    }
}

/// Rail items, each kept whole, joined by two spaces into rows of at most `width` cells.
fn pack(items: &[String], width: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for item in items {
        match rows.last_mut() {
            Some(row) if geom::cells(row) + 2 + geom::cells(item) <= width => {
                row.push_str("  ");
                row.push_str(item);
            }
            _ => rows.push(item.clone()),
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::daemon::protocol::ReaderTool;

    fn event(event: ReaderEvent) -> DaemonFrame {
        DaemonFrame::ShareReader { event }
    }

    fn row(id: &str, speaker: &str, text: &str) -> ReaderRow {
        ReaderRow {
            id: id.to_owned(),
            speaker: speaker.to_owned(),
            text: text.to_owned(),
            tool: None,
        }
    }

    fn rows(reset: bool, omitted_before: bool, rows: Vec<ReaderRow>) -> DaemonFrame {
        event(ReaderEvent::Rows {
            reset,
            omitted_before,
            rows,
        })
    }

    fn connecting() -> DaemonFrame {
        event(ReaderEvent::State(ReaderState::Connecting { waited_ms: 0 }))
    }

    fn granted(role: Role, dialogs: bool) -> DaemonFrame {
        event(ReaderEvent::Granted { role, dialogs })
    }

    fn opened() -> SessionReader {
        let mut reader = SessionReader::default();
        assert!(reader.apply(&connecting()));
        reader.apply(&granted(Role::View, false));
        reader
    }

    fn controlling(turn: Option<u64>) -> SessionReader {
        let mut reader = SessionReader::default();
        assert!(reader.apply(&connecting()));
        reader.apply(&granted(Role::Control, false));
        reader.apply(&event(ReaderEvent::Turn { generation: turn }));
        live(&mut reader);
        reader
    }

    fn press(reader: &mut SessionReader, cmd: ReaderCmd) {
        reader.on_key(cmd);
    }

    fn type_into_say(reader: &mut SessionReader, text: &str) {
        for c in text.chars() {
            reader.say_char(c);
        }
    }

    fn live(reader: &mut SessionReader) {
        reader.apply(&event(ReaderEvent::State(ReaderState::Live)));
    }

    /// The inner rows of the reader painted at `width` x `height`, trailing spaces removed.
    fn screen(reader: &SessionReader, width: u16, height: u16) -> Vec<String> {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        reader.draw(area, &mut buf);
        (1..height - 1)
            .map(|y| {
                (1..width - 1)
                    .map(|x| buf[(x, y)].symbol().to_owned())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    fn text(reader: &SessionReader) -> String {
        screen(reader, 80, 24).join("\n")
    }

    fn actions(reader: &mut SessionReader) -> Vec<ShareAction> {
        reader
            .take_outbox()
            .into_iter()
            .map(|frame| match frame {
                ClientFrame::ShareAct { action } => action,
                other => panic!("not a share act: {other:?}"),
            })
            .collect()
    }

    #[test]
    fn each_reader_state_has_its_own_words_and_a_break_is_never_ended() {
        let mut reader = opened();
        let said = |reader: &SessionReader| text(reader);
        assert!(said(&reader).contains("Connecting to the host... 0 s"));
        reader.apply(&event(ReaderEvent::State(ReaderState::Connecting {
            waited_ms: 7_400,
        })));
        assert!(said(&reader).contains("Connecting to the host... 7 s"));
        reader.apply(&event(ReaderEvent::State(ReaderState::Loading {
            received: 3_500,
        })));
        assert!(said(&reader).contains("Loading the session: 3.4 KB received."));
        live(&mut reader);
        assert!(said(&reader).contains("Live."));
        reader.apply(&event(ReaderEvent::State(ReaderState::Disconnected)));
        let broken = said(&reader);
        assert!(broken.contains("Disconnected. Showing what arrived; reconnecting."));
        assert!(!broken.contains("Ended"));
        reader.apply(&event(ReaderEvent::State(ReaderState::Failed {
            cause: "the host did not answer".to_owned(),
        })));
        assert!(said(&reader).contains("The first load failed: the host did not answer."));
        for (why, words) in [
            (EndReason::LinkRevoked, "the host revoked this link"),
            (EndReason::PeerRevoked, "ended its pairing with you"),
            (EndReason::SessionEnded, "the watched session ended"),
            (EndReason::SharingOff, "turned sharing off"),
            (EndReason::Restarted, "the host restarted"),
        ] {
            reader.apply(&event(ReaderEvent::State(ReaderState::Ended { why })));
            assert!(said(&reader).contains(words), "{why:?}");
        }
    }

    #[test]
    fn rows_replace_by_id_and_a_reset_discards_what_was_shown_and_says_so() {
        let mut reader = opened();
        reader.apply(&rows(
            false,
            false,
            vec![row("a", "agent", "first"), row("b", "user", "second")],
        ));
        reader.apply(&rows(false, false, vec![row("a", "agent", "first, grown")]));
        let shown = text(&reader);
        assert!(shown.contains("Agent: first, grown"), "{shown}");
        assert!(shown.contains("Operator: second"));
        assert!(!shown.contains("Agent: first\n"));

        reader.apply(&rows(true, false, vec![row("z", "agent", "new history")]));
        let shown = text(&reader);
        assert!(!shown.contains("second"), "{shown}");
        assert!(shown.contains("Agent: new history"));
        assert!(shown.contains(RESET));
    }

    #[test]
    fn a_first_load_has_no_reset_notice_and_an_omitted_start_is_said_first() {
        let mut reader = opened();
        reader.apply(&rows(true, true, vec![row("a", "agent", "newest part")]));
        let shown = screen(&reader, 80, 24).join("\n");
        assert!(!shown.contains(RESET));
        let body_start = shown.find("Older rows are not shown").expect("the notice");
        assert!(body_start < shown.find("Agent: newest part").unwrap());
    }

    #[test]
    fn the_row_cap_drops_the_oldest_and_says_that_older_rows_are_missing() {
        let mut reader = opened();
        let many: Vec<ReaderRow> = (0..ROW_CAP + 3)
            .map(|n| row(&n.to_string(), "agent", &format!("row {n}")))
            .collect();
        reader.apply(&rows(true, false, many));
        assert_eq!(reader.rows.len(), ROW_CAP);
        assert_eq!(reader.rows[0].id, "3");
        assert!(reader.omitted_before);
    }

    #[test]
    fn a_closed_reader_takes_only_a_new_connection() {
        let mut reader = SessionReader::default();
        assert!(!reader.apply(&rows(true, false, vec![row("a", "agent", "late")])));
        assert!(!reader.apply(&event(ReaderEvent::State(ReaderState::Live))));
        assert!(!reader.is_open());
        assert!(reader.apply(&connecting()));
        assert!(reader.is_open());
        reader.apply(&rows(true, false, vec![row("a", "agent", "old")]));
        reader.on_key(ReaderCmd::Close);
        assert!(!reader.is_open());
        assert!(matches!(
            actions(&mut reader).as_slice(),
            [ShareAction::Close]
        ));
        // The next link starts empty.
        assert!(reader.apply(&connecting()));
        assert!(!text(&reader).contains("old"));
    }

    #[test]
    fn a_state_read_opens_a_reader_the_daemon_holds_but_never_an_ended_one() {
        let mut reader = SessionReader::default();
        assert!(!reader.on_status(None));
        assert!(!reader.on_status(Some(&ReaderState::Ended {
            why: EndReason::LinkRevoked
        })));
        assert!(!reader.is_open());
        assert!(reader.on_status(Some(&ReaderState::Live)));
        assert!(reader.is_open());
        assert!(text(&reader).contains("Live."));
    }

    #[test]
    fn retry_asks_again_after_a_failed_first_load_and_resumes_after_a_break_only() {
        let mut reader = opened();
        for state in [
            ReaderState::Connecting { waited_ms: 1 },
            ReaderState::Loading { received: 1 },
            ReaderState::Live,
            ReaderState::Ended {
                why: EndReason::SharingOff,
            },
        ] {
            reader.apply(&event(ReaderEvent::State(state)));
            reader.on_key(ReaderCmd::Retry);
            assert!(reader.take_outbox().is_empty());
        }
        reader.apply(&event(ReaderEvent::State(ReaderState::Failed {
            cause: "x".to_owned(),
        })));
        reader.on_key(ReaderCmd::Retry);
        assert!(matches!(
            actions(&mut reader).as_slice(),
            [ShareAction::Retry]
        ));
        reader.apply(&event(ReaderEvent::State(ReaderState::Disconnected)));
        reader.on_key(ReaderCmd::Retry);
        assert!(matches!(
            actions(&mut reader).as_slice(),
            [ShareAction::Resume]
        ));
    }

    #[test]
    fn scrolling_back_stops_following_and_the_end_key_follows_again() {
        let mut reader = opened();
        live(&mut reader);
        let many: Vec<ReaderRow> = (0..60)
            .map(|n| row(&format!("{n:02}"), "agent", &format!("line {n:02}")))
            .collect();
        reader.apply(&rows(true, false, many));
        assert!(text(&reader).contains("line 59"));
        assert!(!text(&reader).contains("line 00"));
        reader.on_key(ReaderCmd::Top);
        let top = text(&reader);
        assert!(top.contains("line 00") && !top.contains("line 59"), "{top}");
        assert!(top.contains("Latest"));
        reader.on_key(ReaderCmd::Bottom);
        reader.on_key(ReaderCmd::PageUp);
        let paged = text(&reader);
        assert!(
            paged.contains("line 51") && !paged.contains("line 59"),
            "{paged}"
        );
        reader.on_key(ReaderCmd::Bottom);
        assert!(text(&reader).contains("line 59"));
        // The new row arrives while following: it is the last line shown.
        reader.apply(&rows(false, false, vec![row("99", "agent", "newest")]));
        assert!(text(&reader).contains("Agent: newest"));
    }

    #[test]
    fn typing_is_refused_once_in_words_and_changes_nothing() {
        let mut reader = opened();
        assert!(!text(&reader).contains(VIEW_ONLY_TYPING));
        assert!(reader.refuse_typing());
        assert!(!reader.refuse_typing());
        assert!(!reader.refuse_typing());
        let shown = text(&reader);
        assert_eq!(shown.matches(VIEW_ONLY_TYPING).count(), 1, "{shown}");
        assert!(reader.take_outbox().is_empty());
    }

    #[test]
    fn another_hosts_words_cannot_repaint_the_screen_and_a_tool_shows_only_its_identity() {
        let mut reader = opened();
        let mut tool = row("t", "agent", "reading\u{1b}[2J the file");
        tool.tool = Some(ReaderTool {
            name: "read_file".to_owned(),
            is_error: true,
        });
        reader.apply(&rows(
            true,
            false,
            vec![tool, row("u", "peer", "multi\nline")],
        ));
        let shown = text(&reader);
        assert!(!shown.contains('\u{1b}'));
        assert!(shown.contains("tool read_file failed"), "{shown}");
        assert!(
            shown.contains("Peer: multi") && shown.contains("  line"),
            "{shown}"
        );
    }

    #[test]
    fn decisions_waiting_on_the_host_are_counts_and_nothing_else() {
        let mut reader = opened();
        reader.apply(&event(ReaderEvent::Counts {
            ordinary: 1,
            elevated: 2,
            consent: 0,
        }));
        assert!(text(&reader).contains("1 ordinary, 2 elevated, 0 consent"));
        reader.apply(&event(ReaderEvent::Counts {
            ordinary: 0,
            elevated: 0,
            consent: 0,
        }));
        assert!(!text(&reader).contains("ordinary"));
    }

    #[test]
    fn offers_and_says_are_not_for_a_view_reader() {
        let mut reader = opened();
        assert!(!reader.apply(&event(ReaderEvent::OfferClosed {
            decision: crate::adapters::daemon::protocol::GuestDecisionRef {
                request_id: "r".to_owned(),
                offer_id: "o".to_owned(),
            },
        })));
    }

    #[test]
    fn the_80x24_frame_is_exactly_this() {
        let mut reader = opened();
        live(&mut reader);
        reader.apply(&rows(
            true,
            true,
            vec![
                row("a", "user", "what is in this folder?"),
                row("b", "agent", "Three files."),
            ],
        ));
        let rows = screen(&reader, 80, 24);
        assert_eq!(rows.len(), 22);
        assert_eq!(
            rows[..6],
            [
                "VIEW ONLY: you read another host's agent session. Nothing you type reaches it.",
                "Live.",
                "Older rows are not shown: the reader keeps only the newest part of the",
                "session.",
                "Operator: what is in this folder?",
                "Agent: Three files.",
            ]
        );
        assert!(rows[6..21].iter().all(String::is_empty));
        assert_eq!(
            rows[21],
            "[Up] Scroll  [PgUp] Page  [Home] Oldest  [Esc] Close"
        );
    }

    #[test]
    fn the_60x16_frame_pins_the_state_and_the_rail_and_follows_the_newest() {
        let mut reader = opened();
        reader.apply(&event(ReaderEvent::State(ReaderState::Disconnected)));
        let many: Vec<ReaderRow> = (0..30)
            .map(|n| row(&format!("{n}"), "agent", &format!("row number {n}")))
            .collect();
        reader.apply(&rows(true, false, many));
        let rows = screen(&reader, 60, 16);
        assert_eq!(rows.len(), 14);
        assert!(rows.iter().all(|row| geom::cells(row) <= 58), "{rows:?}");
        assert!(
            rows.iter().any(|row| row.starts_with("Disconnected.")),
            "{rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("row number 29")),
            "{rows:?}"
        );
        assert!(rows.last().unwrap().contains("Close"), "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("Retry")), "{rows:?}");
    }

    #[test]
    fn the_role_row_says_what_the_link_grants_and_never_guesses() {
        let mut reader = SessionReader::default();
        reader.apply(&connecting());
        assert!(text(&reader).contains("Waiting to learn what this link allows."));
        reader.apply(&granted(Role::View, false));
        assert!(text(&reader).contains("VIEW ONLY"));
        reader.apply(&granted(Role::Control, false));
        let shown = text(&reader).replace('\n', " ");
        assert!(
            shown.contains("CONTROL: you read another host's agent session"),
            "{shown}"
        );
        assert!(
            shown.contains("policy still decides what happens to what you say"),
            "{shown}"
        );
        assert!(
            !shown.contains("VIEW ONLY") && !shown.contains("dialogs"),
            "{shown}"
        );
        reader.apply(&granted(Role::Control, true));
        assert!(text(&reader).contains("ordinary permission dialogs"));
    }

    #[test]
    fn a_view_link_refuses_say_and_stop_in_words_and_sends_nothing() {
        let mut reader = opened();
        live(&mut reader);
        reader.apply(&event(ReaderEvent::Turn {
            generation: Some(3),
        }));
        press(&mut reader, ReaderCmd::Say);
        assert!(!reader.is_saying());
        assert!(text(&reader).contains(VIEW_ONLY_KEY));
        press(&mut reader, ReaderCmd::Stop);
        press(&mut reader, ReaderCmd::ConfirmStop);
        assert!(reader.take_outbox().is_empty());
        assert!(!text(&reader).contains("Say  ") && !text(&reader).contains("[s]"));
    }

    #[test]
    fn say_sends_the_draft_once_with_the_chosen_delivery_and_keeps_a_parked_draft() {
        let mut reader = controlling(None);
        press(&mut reader, ReaderCmd::Say);
        assert!(reader.is_saying());
        type_into_say(&mut reader, "check the build");
        press(&mut reader, ReaderCmd::SayPark);
        assert!(!reader.is_saying());
        press(&mut reader, ReaderCmd::Say);
        assert!(text(&reader).contains("> check the build_"));
        press(&mut reader, ReaderCmd::Delivery);
        press(&mut reader, ReaderCmd::SaySend);
        let sent = actions(&mut reader);
        assert!(matches!(
            sent.as_slice(),
            [ShareAction::Send { text, mode: DeliveryMode::Queue, say: 1 }] if text.expose() == "check the build"
        ));
        assert!(!reader.is_saying());
        assert!(text(&reader).contains("Your last message: handed over"));
        assert!(text(&reader).contains("not delivery"));
        // The draft is gone: the next Say opens empty.
        press(&mut reader, ReaderCmd::Say);
        assert!(!text(&reader).contains("check the build"));
    }

    #[test]
    fn delivery_cycles_steer_queue_interrupt_and_never_offers_hold() {
        let mut reader = controlling(None);
        press(&mut reader, ReaderCmd::Say);
        let mut seen = vec![reader.delivery()];
        for _ in 0..3 {
            press(&mut reader, ReaderCmd::Delivery);
            seen.push(reader.delivery());
        }
        assert_eq!(
            seen,
            [
                DeliveryMode::Steer,
                DeliveryMode::Queue,
                DeliveryMode::Interrupt,
                DeliveryMode::Steer
            ]
        );
        press(&mut reader, ReaderCmd::Delivery);
        press(&mut reader, ReaderCmd::Delivery);
        type_into_say(&mut reader, "now");
        press(&mut reader, ReaderCmd::SaySend);
        assert!(matches!(
            actions(&mut reader).as_slice(),
            [ShareAction::Send {
                mode: DeliveryMode::Interrupt,
                ..
            }]
        ));
    }

    #[test]
    fn an_empty_say_is_refused_and_an_oversized_draft_stops_growing() {
        let mut reader = controlling(None);
        press(&mut reader, ReaderCmd::Say);
        type_into_say(&mut reader, "   ");
        press(&mut reader, ReaderCmd::SaySend);
        assert!(reader.take_outbox().is_empty());
        assert!(reader.is_saying(), "the field stays open");
        assert!(text(&reader).contains("There is nothing to send."));
        for _ in 0..MAX_BODY_BYTES + 10 {
            reader.say_char('x');
        }
        assert_eq!(reader.saying.as_ref().unwrap().len(), MAX_BODY_BYTES);
    }

    #[test]
    fn a_receipt_is_shown_in_the_words_it_came_with_and_held_is_not_success() {
        let mut reader = controlling(None);
        say(&mut reader, "one");
        reader.apply(&event(ReaderEvent::Said {
            say: 1,
            words: "held: waits for the operator".to_owned(),
            state: SendState::Held,
        }));
        let shown = text(&reader);
        assert!(
            shown.contains("Your last message: held: waits for the operator"),
            "{shown}"
        );
        assert!(!shown.contains("delivered") && !shown.contains("answered"));
        reader.apply(&event(ReaderEvent::Said {
            say: 1,
            words: "queued\u{1b}[2J".to_owned(),
            state: SendState::Queued,
        }));
        let shown = text(&reader);
        assert!(shown.contains("Your last message: queued"));
        assert!(!shown.contains('\u{1b}'));
    }

    fn say(reader: &mut SessionReader, words: &str) {
        press(reader, ReaderCmd::Say);
        type_into_say(reader, words);
        press(reader, ReaderCmd::SaySend);
        reader.take_outbox();
    }

    #[test]
    fn a_receipt_of_an_earlier_say_is_never_shown_as_the_last_ones() {
        let mut reader = controlling(None);
        say(&mut reader, "first");
        say(&mut reader, "second");
        reader.apply(&event(ReaderEvent::Said {
            say: 2,
            words: "refused: interrupt is not permitted for this peer".to_owned(),
            state: SendState::Refused,
        }));
        assert!(
            !reader.apply(&event(ReaderEvent::Said {
                say: 1,
                words: "admitted".to_owned(),
                state: SendState::Admitted,
            })),
            "an earlier message's receipt changes nothing shown"
        );
        let shown = text(&reader);
        assert!(
            shown.contains("Your last message: refused: interrupt"),
            "{shown}"
        );
        assert!(!shown.contains("admitted"), "{shown}");
    }

    #[test]
    fn a_say_that_did_not_happen_shows_its_reason_and_gives_the_words_back() {
        let mut reader = controlling(None);
        say(&mut reader, "check the build");
        assert!(text(&reader).contains("Your last message: handed over"));
        reader.apply(&event(ReaderEvent::NotDone {
            act: ReaderAct::Say(1),
            reason: "not sent: no route".to_owned(),
        }));
        let shown = text(&reader);
        assert!(!shown.contains("handed over"), "{shown}");
        assert!(shown.contains("not sent: no route"), "{shown}");
        assert!(reader.is_saying(), "the field is open again");
        assert!(shown.contains("check the build"), "with its words: {shown}");
    }

    #[test]
    fn a_stop_that_did_not_happen_shows_its_reason() {
        let mut reader = controlling(Some(7));
        press(&mut reader, ReaderCmd::Stop);
        press(&mut reader, ReaderCmd::ConfirmStop);
        reader.take_outbox();
        reader.apply(&event(ReaderEvent::NotDone {
            act: ReaderAct::Stop,
            reason: "srv did not answer. The stop may not have happened.".to_owned(),
        }));
        assert!(text(&reader).contains("The stop may not have happened."));
    }

    #[test]
    fn a_refusal_before_the_act_was_handed_on_is_shown_like_any_other() {
        let mut reader = controlling(None);
        say(&mut reader, "words");
        assert!(reader.on_refused("Read-only: writer permission lost."));
        let shown = text(&reader);
        assert!(shown.contains("writer permission lost"), "{shown}");
        assert!(!shown.contains("handed over"), "{shown}");
    }

    #[test]
    fn keys_that_act_on_the_session_say_input_is_off_unless_it_is_followed() {
        for over in [
            ReaderState::Ended {
                why: crate::adapters::share::EndReason::LinkRevoked,
            },
            ReaderState::Disconnected,
            ReaderState::Failed {
                cause: "x".to_owned(),
            },
        ] {
            let mut reader = controlling(Some(7));
            reader.apply(&event(ReaderEvent::State(over.clone())));
            let shown = text(&reader);
            assert!(
                !shown.contains("The agent is running a turn."),
                "a turn does not outlive the link: {shown}"
            );
            for cmd in [
                ReaderCmd::Say,
                ReaderCmd::Stop,
                ReaderCmd::ConfirmStop,
                ReaderCmd::SaySend,
            ] {
                press(&mut reader, cmd);
                assert!(text(&reader).contains(INPUT_OFF), "{over:?} {cmd:?}");
                assert!(!reader.is_saying());
                assert!(reader.take_outbox().is_empty(), "{over:?} {cmd:?}");
            }
        }
        // Loading still takes them.
        let mut reader = controlling(None);
        reader.apply(&event(ReaderEvent::State(ReaderState::Loading {
            received: 1,
        })));
        press(&mut reader, ReaderCmd::Say);
        assert!(reader.is_saying());
    }

    #[test]
    fn stop_asks_first_and_only_the_confirmation_of_the_observed_turn_sends() {
        let mut reader = controlling(Some(7));
        press(&mut reader, ReaderCmd::ConfirmStop);
        assert!(reader.take_outbox().is_empty(), "no stop without a request");
        assert!(text(&reader).contains("first to ask for a stop"));
        press(&mut reader, ReaderCmd::Stop);
        assert!(
            reader.take_outbox().is_empty(),
            "the request alone stops nothing"
        );
        let asked = text(&reader);
        assert!(
            asked.contains("Stop the turn the agent is running now?"),
            "{asked}"
        );
        assert!(
            asked.contains("[y] Stop it") && asked.contains("[Esc] Keep it"),
            "{asked}"
        );
        press(&mut reader, ReaderCmd::ConfirmStop);
        assert!(matches!(
            actions(&mut reader).as_slice(),
            [ShareAction::Stop { turn: 7 }]
        ));
        // Confirmed once: a second press has nothing to confirm.
        press(&mut reader, ReaderCmd::ConfirmStop);
        assert!(reader.take_outbox().is_empty());
    }

    #[test]
    fn a_stale_confirmation_stops_nothing_and_escape_keeps_the_turn_and_the_reader() {
        let mut reader = controlling(Some(7));
        press(&mut reader, ReaderCmd::Stop);
        reader.apply(&event(ReaderEvent::Turn {
            generation: Some(8),
        }));
        assert!(text(&reader).contains("That turn is over. Nothing was stopped."));
        press(&mut reader, ReaderCmd::ConfirmStop);
        assert!(
            reader.take_outbox().is_empty(),
            "the successor is never stopped"
        );

        press(&mut reader, ReaderCmd::Stop);
        press(&mut reader, ReaderCmd::Close);
        assert!(reader.is_open(), "Esc on the confirmation keeps the reader");
        assert!(reader.take_outbox().is_empty());
        press(&mut reader, ReaderCmd::ConfirmStop);
        assert!(reader.take_outbox().is_empty(), "Esc withdrew the request");

        press(&mut reader, ReaderCmd::Stop);
        press(&mut reader, ReaderCmd::Up);
        press(&mut reader, ReaderCmd::ConfirmStop);
        assert!(
            reader.take_outbox().is_empty(),
            "any other key withdraws it"
        );

        // A turn that ended between the request and the confirmation.
        press(&mut reader, ReaderCmd::Stop);
        reader.apply(&event(ReaderEvent::Turn { generation: None }));
        press(&mut reader, ReaderCmd::ConfirmStop);
        assert!(reader.take_outbox().is_empty());
    }

    #[test]
    fn stop_with_no_turn_running_says_so() {
        let mut reader = controlling(None);
        press(&mut reader, ReaderCmd::Stop);
        assert!(text(&reader).contains("not running a turn: nothing to stop"));
    }

    #[test]
    fn a_control_reader_refuses_stray_typing_by_pointing_at_the_say_key() {
        let mut reader = controlling(None);
        reader.refuse_typing();
        let shown = text(&reader);
        assert!(
            shown.contains("Press [s] to say something to the session."),
            "{shown}"
        );
        assert!(!shown.contains(VIEW_ONLY_TYPING));
    }

    #[test]
    fn the_80x24_control_frame_with_the_say_field_open_is_exactly_this() {
        let mut reader = controlling(Some(2));
        reader.apply(&rows(
            true,
            false,
            vec![row("a", "agent", "Running the tests.")],
        ));
        press(&mut reader, ReaderCmd::Say);
        type_into_say(&mut reader, "stop after this file");
        let rows = screen(&reader, 80, 24);
        assert_eq!(rows.len(), 22);
        assert_eq!(
            rows[0],
            "CONTROL: you read another host's agent session, say things to it and stop its"
        );
        assert_eq!(
            rows[1],
            "current turn. Its host's policy still decides what happens to what you say."
        );
        assert_eq!(rows[2], "Live.");
        assert_eq!(rows[3], "The agent is running a turn.");
        assert_eq!(rows[4], "Agent: Running the tests.");
        assert_eq!(
            rows[19],
            "Say (steer: it reads this at its next step; [Tab] changes it):"
        );
        assert_eq!(rows[20], "> stop after this file_");
        assert_eq!(rows[21], "[Enter] Send  [Tab] Delivery  [Esc] Park");
    }

    #[test]
    fn the_60x16_control_frame_keeps_state_rows_field_and_rail() {
        let mut reader = controlling(Some(2));
        let many: Vec<ReaderRow> = (0..20)
            .map(|n| row(&n.to_string(), "agent", &format!("row number {n}")))
            .collect();
        reader.apply(&rows(true, false, many));
        press(&mut reader, ReaderCmd::Stop);
        let shown = screen(&reader, 60, 16);
        assert_eq!(shown.len(), 14);
        assert!(shown.iter().all(|row| geom::cells(row) <= 58), "{shown:?}");
        let joined = shown.join(" ");
        assert!(
            joined.contains("Stop the turn the agent is running now?"),
            "{joined}"
        );
        assert!(joined.contains("row number 19"), "{joined}");
        assert!(shown.last().unwrap().contains("[Esc] Keep it"), "{shown:?}");
        press(&mut reader, ReaderCmd::Close);
        press(&mut reader, ReaderCmd::Say);
        type_into_say(&mut reader, "hello");
        let shown = screen(&reader, 60, 16);
        assert!(shown.iter().any(|row| row == "> hello_"), "{shown:?}");
        assert!(shown.last().unwrap().contains("Park"), "{shown:?}");
        assert!(
            shown.iter().any(|row| row.contains("row number 19")),
            "{shown:?}"
        );
    }

    fn dialogs_reader() -> SessionReader {
        let mut reader = SessionReader::default();
        reader.apply(&connecting());
        reader.apply(&granted(Role::Control, true));
        live(&mut reader);
        reader
    }

    fn refusal(reader: &mut SessionReader) -> Result<(), &'static str> {
        reader.queue_decide(
            GuestDecisionRef {
                request_id: "r".to_owned(),
                offer_id: "o".to_owned(),
            },
            Decision::AllowOnce,
        )
    }

    #[test]
    fn an_answer_is_queued_only_where_the_link_is_open_controls_holds_the_option_and_is_live() {
        let mut reader = dialogs_reader();
        assert!(reader.takes_offers());
        assert_eq!(refusal(&mut reader), Ok(()));
        assert!(matches!(
            actions(&mut reader).as_slice(),
            [ShareAction::Decide { decision, outcome: Decision::AllowOnce }] if decision.request_id == "r"
        ));
        // Every one of the four conditions turns it off, each alone.
        let mut view = opened();
        live(&mut view);
        assert!(!view.takes_offers());
        assert!(refusal(&mut view).is_err());
        let mut no_option = controlling(None);
        assert!(!no_option.takes_offers());
        assert!(refusal(&mut no_option).is_err());
        let mut broken = dialogs_reader();
        broken.apply(&event(ReaderEvent::State(ReaderState::Disconnected)));
        assert!(!broken.takes_offers());
        assert_eq!(
            refusal(&mut broken),
            Err("The link is not live now. Nothing was sent.")
        );
        let mut closed = dialogs_reader();
        closed.close();
        closed.take_outbox();
        assert!(!closed.takes_offers());
        assert!(refusal(&mut closed).is_err());
        for outbox in [
            view.take_outbox(),
            no_option.take_outbox(),
            broken.take_outbox(),
        ] {
            assert!(outbox.is_empty(), "a refused answer queues nothing");
        }
    }

    #[test]
    fn a_dialog_may_be_shown_while_loading_but_answered_only_when_live() {
        let mut reader = dialogs_reader();
        reader.apply(&event(ReaderEvent::State(ReaderState::Loading {
            received: 1,
        })));
        assert!(reader.takes_offers());
        assert!(refusal(&mut reader).is_err());
    }

    #[test]
    fn waiting_dialogs_are_counted_on_the_reader_with_the_key_that_opens_them() {
        let mut reader = dialogs_reader();
        assert!(!text(&reader).contains("wait for your answer"));
        assert!(!text(&reader).contains("[d] Decide"));
        reader.set_waiting(1);
        let shown = text(&reader).replace('\n', " ");
        assert!(
            shown.contains("1 dialog of the host's agent waits for your answer."),
            "{shown}"
        );
        assert!(shown.contains("Press [d] to open the oldest."), "{shown}");
        assert!(shown.contains("[d] Decide"), "{shown}");
        reader.set_waiting(3);
        assert!(
            text(&reader)
                .replace('\n', " ")
                .contains("3 dialogs of the host's agent wait for your answer.")
        );
        reader.set_waiting(0);
        assert!(!text(&reader).contains("[d] Decide"));
    }
}
