//! The room door (Story 28.1, slice 7; EXPERIENCE.md C01 to C05 and C09): what this client
//! knows about rooms, and the screens built from it.
//!
//! [`RoomDoor`] is fed by the daemon's frames and by keys, and sends nothing itself: a key
//! returns the frames to put on the wire, and the host drains anything a decision card
//! queued with [`RoomDoor::take_outbox`]. It never decides what is true. The switch, the room,
//! the cards and the invite rows are exactly what the last frames said; a refusal is shown in
//! its own words and changes nothing.
//!
//! Everything another host wrote (room name, topic, declared names) goes through
//! [`words::inert`] before it is drawn, so it cannot repaint the screen or pose as chrome.
//! Every key text comes from the [`KeyHints`] of the keymap table.
//!
//! The decision cards themselves (turn rooms on, a room invite) live in the Needs-you queue:
//! [`crate::adapters::tui::decision_queue::room`] raises them from this state and answers
//! through it.

mod form;
mod paint;
#[cfg(test)]
mod tests;
mod words;

pub(crate) use words::{
    budget_words, countdown, inert, money, parse_money, parse_tokens, tokens, withdrawn_words,
    wrap, wrap_hanging,
};

use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use crate::adapters::daemon::protocol::{
    ClientFrame, CreateRoomOutcome, DaemonFrame, InviteOutcome, RoomOutcome, SwitchOutcome,
};
use crate::adapters::shared_room::{
    Budget, EntryHash, InviteAction, InviteCard, InviteChoice, ReceivedState, RoomRefusal,
    RoomView, RoomsLayer, RoomsSwitch, SwitchAction, SwitchRefusal,
};
use crate::adapters::tui::keymap::KeyHints;
use crate::adapters::tui::keymap::table_room::{RoomCmd, RoomPane};
use crate::domain::clock::{Clock, SystemClock};
use crate::domain::models::PeerId;

use form::Form;

/// What the client knows about its room.
#[derive(Debug)]
enum Room {
    /// Nothing asked yet.
    Unknown,
    /// The daemon says this session is in no room.
    None,
    In(Box<RoomView>),
    /// The daemon refused to say, for this reason.
    Refused(RoomRefusal),
}

/// Why the last switch change did not happen, as the door words it.
#[derive(Debug, PartialEq, Eq)]
enum Notice {
    NotSaved {
        enable: bool,
        path: String,
    },
    InRoom(String),
    InOtherSession(String),
    Refused(RoomRefusal),
    /// The operator took back its answer to this room's invite; the session is free.
    Withdrawn(String),
}

/// A line the host shows once, as a toast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Toast {
    /// An invite arrived: from the sender's own alias, never from its declared words.
    Arrived { alias: String },
    /// This host's agent joined the room.
    Joined { room: String },
    /// The inviter's host refused the join.
    Refused { room: String, why: JoinWhy },
    /// The operator took back its answer; the session is free.
    Withdrawn { room: String },
}

/// Why a join was refused, in the words the operator reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinWhy {
    Full,
    Expired,
    TermsChanged,
    Closed,
    NotAuthority,
}

/// What the client knows about rooms: the switch and its source, its own room, the invites it
/// received and sent, and the open form.
pub struct RoomDoor {
    clock: Arc<dyn Clock>,
    open: bool,
    writer: bool,
    /// Bumped whenever the connection's standing as the writer changes: a decision made
    /// before that answers nothing.
    incarnation: u64,
    switch: Option<RoomsSwitch>,
    notice: Option<Notice>,
    /// The switch change asked and not yet answered.
    asked: Option<bool>,
    room: Room,
    cards: Vec<InviteCard>,
    /// Decisions waiting for the writer, as a read-only mirror is told.
    waiting: usize,
    seen: Vec<(EntryHash, ReceivedState)>,
    form: Option<Form>,
    /// Agents to invite once the form's room exists.
    to_invite: Vec<PeerId>,
    members_open: bool,
    selected: usize,
    /// The first press of Withdraw was made; the second one sends it.
    confirm_withdraw: bool,
    wants_confirm: bool,
    toasts: Vec<Toast>,
    /// Why the host refused an answer to a card, until the card shows it.
    answer_refusals: Vec<RoomRefusal>,
    outbox: Vec<ClientFrame>,
}

impl Default for RoomDoor {
    fn default() -> Self {
        Self::with_clock(Arc::new(SystemClock::default()))
    }
}

impl std::fmt::Debug for RoomDoor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoomDoor")
            .field("open", &self.open)
            .field("writer", &self.writer)
            .finish_non_exhaustive()
    }
}

impl RoomDoor {
    /// A door that tells time by `clock` (the invite countdown).
    #[must_use]
    pub fn with_clock(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            open: false,
            writer: true,
            incarnation: 0,
            switch: None,
            notice: None,
            asked: None,
            room: Room::Unknown,
            cards: Vec::new(),
            waiting: 0,
            seen: Vec::new(),
            form: None,
            to_invite: Vec::new(),
            members_open: false,
            selected: 0,
            confirm_withdraw: false,
            wants_confirm: false,
            toasts: Vec::new(),
            answer_refusals: Vec::new(),
            outbox: Vec::new(),
        }
    }

    /// What the host shows for the door: nothing, the door or room view, or a form that takes
    /// typed text.
    #[must_use]
    pub fn pane(&self) -> Option<RoomPane> {
        match (self.open, &self.form) {
            (false, _) => None,
            (true, None) => Some(RoomPane::Door),
            (true, Some(_)) => Some(RoomPane::Form),
        }
    }

    /// Say whether this connection is the writer. A change is a new incarnation: every card
    /// raised before it is withdrawn by the next sync.
    pub fn set_writer(&mut self, writer: bool) {
        if self.writer != writer {
            self.writer = writer;
            self.incarnation += 1;
        }
    }

    #[must_use]
    pub fn is_writer(&self) -> bool {
        self.writer
    }

    /// The connection's incarnation as the writer; a card is bound to the one it was raised in.
    #[must_use]
    pub fn incarnation(&self) -> u64 {
        self.incarnation
    }

    #[must_use]
    pub fn cards(&self) -> &[InviteCard] {
        &self.cards
    }

    /// The switch as the daemon last said it.
    #[must_use]
    pub fn switch(&self) -> Option<&RoomsSwitch> {
        self.switch.as_ref()
    }

    /// The name of the room this session is in, as its record declares it.
    #[must_use]
    pub fn room_name(&self) -> Option<&str> {
        match &self.room {
            Room::In(view) => Some(&view.name),
            _ => None,
        }
    }

    pub(crate) fn now_ms(&self) -> u64 {
        u64::try_from(self.clock.wall_now_ms()).unwrap_or_default()
    }

    /// Frames a decision card queued, to be sent now.
    pub fn take_outbox(&mut self) -> Vec<ClientFrame> {
        std::mem::take(&mut self.outbox)
    }

    pub(crate) fn take_toasts(&mut self) -> Vec<Toast> {
        std::mem::take(&mut self.toasts)
    }

    pub(crate) fn take_answer_refusals(&mut self) -> Vec<RoomRefusal> {
        std::mem::take(&mut self.answer_refusals)
    }

    /// Whether the operator asked to turn rooms on and the confirmation is yet to be raised.
    pub(crate) fn take_confirm_request(&mut self) -> bool {
        std::mem::take(&mut self.wants_confirm)
    }

    /// Ask the daemon to turn rooms on or off. Only the writer asks.
    pub(crate) fn request_switch(&mut self, enable: bool) {
        if !self.writer {
            return;
        }
        self.asked = Some(enable);
        self.notice = None;
        self.outbox.push(ClientFrame::RoomsSwitch {
            action: SwitchAction::Set { enable },
        });
    }

    /// Answer the card `invite`. Only the writer answers, and only the card it names.
    pub(crate) fn answer(
        &mut self,
        invite: EntryHash,
        choice: InviteChoice,
        limit: Option<Budget>,
    ) {
        if !self.writer {
            return;
        }
        self.outbox.push(ClientFrame::RoomInvite {
            action: InviteAction::Answer {
                invite,
                choice,
                own_limit: limit,
            },
        });
    }

    fn refresh(&self) -> Vec<ClientFrame> {
        let mut frames = vec![
            ClientFrame::RoomsSwitch {
                action: SwitchAction::Get,
            },
            ClientFrame::GetRoom,
        ];
        if self.writer {
            frames.push(ClientFrame::RoomInvite {
                action: InviteAction::ListInvites,
            });
        }
        frames
    }

    /// Whether this client may turn the switch itself: the writer, with no layer above the
    /// user's file deciding it.
    pub(crate) fn may_switch(&self) -> bool {
        self.writer
            && self.switch.as_ref().is_some_and(|switch| {
                matches!(switch.layer, RoomsLayer::Default | RoomsLayer::User)
            })
    }

    /// The invite whose accepted answer still waits for the inviter, while this session is in
    /// no room.
    fn waiting_card(&self) -> Option<EntryHash> {
        if matches!(self.room, Room::In(_)) {
            return None;
        }
        self.cards
            .iter()
            .find(|card| card.state == ReceivedState::Waiting)
            .map(|card| card.invite)
    }

    fn enabled(&self) -> bool {
        self.switch.as_ref().is_some_and(|switch| switch.enabled)
    }

    /// Take in a frame the daemon sent. True when the screen changed.
    pub fn apply(&mut self, frame: &DaemonFrame) -> bool {
        match frame {
            DaemonFrame::RoomsSwitchResult { outcome } => {
                self.on_switch(outcome);
                true
            }
            DaemonFrame::RoomResult { outcome } => {
                self.on_room(outcome);
                true
            }
            DaemonFrame::CreateRoomResult { outcome } => {
                self.on_created(outcome);
                true
            }
            DaemonFrame::RoomInviteResult { outcome } => {
                self.on_invite(outcome);
                true
            }
            DaemonFrame::RoomInvites { cards } => {
                self.set_writer(true);
                self.take_cards(cards.clone());
                true
            }
            DaemonFrame::RoomInviteNotice { waiting } => {
                self.set_writer(false);
                self.waiting = *waiting;
                true
            }
            _ => false,
        }
    }

    fn on_switch(&mut self, outcome: &SwitchOutcome) {
        let asked = self.asked.take();
        match outcome {
            SwitchOutcome::Switch { switch } => {
                let changed = self.switch.as_ref().map(|held| held.enabled) != Some(switch.enabled);
                self.switch = Some(switch.clone());
                self.notice = None;
                if changed {
                    self.room = Room::Unknown;
                    self.outbox.push(ClientFrame::GetRoom);
                    if self.writer {
                        self.outbox.push(ClientFrame::RoomInvite {
                            action: InviteAction::ListInvites,
                        });
                    }
                }
            }
            SwitchOutcome::Refused { reason } => {
                self.notice = match reason {
                    SwitchRefusal::Gate { reason } => {
                        if matches!(
                            reason,
                            RoomRefusal::NotWriter | RoomRefusal::NotTrustedLocal
                        ) {
                            self.set_writer(false);
                        }
                        Some(Notice::Refused(*reason))
                    }
                    SwitchRefusal::HigherLayer { layer } => {
                        if let Some(switch) = &mut self.switch {
                            switch.layer = layer.clone();
                        }
                        None
                    }
                    SwitchRefusal::InRoom { room } => Some(Notice::InRoom(room.clone())),
                    SwitchRefusal::InOtherSession { room } => {
                        Some(Notice::InOtherSession(room.clone()))
                    }
                    SwitchRefusal::NotSaved { config_path } => Some(Notice::NotSaved {
                        enable: asked.unwrap_or(true),
                        path: config_path.clone(),
                    }),
                };
                // The operator just asked for this: the answer is shown where they look.
                self.open = true;
            }
        }
    }

    fn on_room(&mut self, outcome: &RoomOutcome) {
        match outcome {
            RoomOutcome::View { view } => {
                self.clamp_selection(view);
                self.room = Room::In(view.clone());
            }
            RoomOutcome::Refused { reason } => {
                self.room = match reason {
                    RoomRefusal::NotInRoom => Room::None,
                    other => Room::Refused(*other),
                };
                if *reason == RoomRefusal::RoomsOff
                    && let Some(switch) = &mut self.switch
                {
                    switch.enabled = false;
                }
                if matches!(reason, RoomRefusal::NotWriter) {
                    self.set_writer(false);
                }
            }
        }
    }

    fn clamp_selection(&mut self, view: &RoomView) {
        let rows = paint::member_rows(view).len();
        self.selected = self.selected.min(rows.saturating_sub(1));
    }

    fn on_created(&mut self, outcome: &CreateRoomOutcome) {
        match outcome {
            CreateRoomOutcome::Created { view } => {
                self.clamp_selection(view);
                self.room = Room::In(view.clone());
                self.form = None;
                for peer in std::mem::take(&mut self.to_invite) {
                    self.outbox.push(ClientFrame::RoomInvite {
                        action: InviteAction::Invite { peer },
                    });
                }
            }
            CreateRoomOutcome::Refused { reason } => {
                self.to_invite.clear();
                if matches!(reason, RoomRefusal::NotWriter) {
                    self.set_writer(false);
                }
                if let Some(form) = &mut self.form {
                    form.creating = false;
                    form.error = Some(format!("Could not create the room: {}", reason.words()));
                }
            }
        }
    }

    fn on_invite(&mut self, outcome: &InviteOutcome) {
        match outcome {
            InviteOutcome::Invitable { peers } => {
                if let Some(form) = &mut self.form {
                    form.offer(peers.clone());
                }
            }
            InviteOutcome::Invited { view, .. } => {
                self.clamp_selection(view);
                self.room = Room::In(view.clone());
            }
            InviteOutcome::Cards { cards } => self.take_cards(cards.clone()),
            InviteOutcome::Answered { state, cards } => {
                if *state == ReceivedState::Withdrawn {
                    // The card that waited is gone from the list: name its room from the copy
                    // held until now.
                    let room = self
                        .cards
                        .iter()
                        .find(|held| {
                            held.state == ReceivedState::Waiting
                                && !cards.iter().any(|now| now.invite == held.invite)
                        })
                        .map_or_else(
                            || "the room".to_owned(),
                            |held| words::inert(&held.room_name, 40),
                        );
                    self.notice = Some(Notice::Withdrawn(room.clone()));
                    self.toasts.push(Toast::Withdrawn { room });
                }
                self.confirm_withdraw = false;
                self.take_cards(cards.clone());
            }
            InviteOutcome::Refused { reason } => {
                if matches!(reason, RoomRefusal::NotWriter) {
                    self.set_writer(false);
                } else if let Some(form) = &mut self.form {
                    form.error = Some(reason.words().to_owned());
                } else {
                    self.notice = Some(Notice::Refused(*reason));
                    self.answer_refusals.push(*reason);
                }
            }
        }
    }

    /// The cards as the host holds them now: what arrived, and what became of what was shown.
    fn take_cards(&mut self, cards: Vec<InviteCard>) {
        for card in &cards {
            let before = self
                .seen
                .iter()
                .find(|(hash, _)| *hash == card.invite)
                .map(|(_, state)| *state);
            let room = words::inert(&card.room_name, 40);
            match (before, card.state) {
                (None, ReceivedState::Open) => {
                    let alias = card
                        .inviter
                        .alias
                        .as_deref()
                        .map_or_else(|| "A paired agent".to_owned(), |a| words::inert(a, 40));
                    self.toasts.push(Toast::Arrived { alias });
                }
                (Some(ReceivedState::Waiting), ReceivedState::Joined)
                | (Some(ReceivedState::Open), ReceivedState::Joined) => {
                    self.toasts.push(Toast::Joined { room });
                    self.outbox.push(ClientFrame::GetRoom);
                }
                (
                    Some(ReceivedState::Waiting | ReceivedState::Open),
                    ReceivedState::Refused(why),
                ) => {
                    self.toasts.push(Toast::Refused {
                        room,
                        why: join_why(why),
                    });
                }
                _ => {}
            }
        }
        self.seen = cards.iter().map(|card| (card.invite, card.state)).collect();
        self.waiting = cards.iter().filter(|card| card.is_open()).count();
        self.cards = cards;
    }

    /// One key at the door. Returns the frames to send; the host also drains
    /// [`Self::take_outbox`].
    pub fn on_key(&mut self, cmd: RoomCmd) -> Vec<ClientFrame> {
        if cmd == RoomCmd::Open {
            self.open = true;
            return self.refresh();
        }
        if !self.open {
            return Vec::new();
        }
        if self.form.is_some() {
            self.form_key(cmd);
        } else {
            self.door_key(cmd);
        }
        self.take_outbox()
    }

    fn door_key(&mut self, cmd: RoomCmd) {
        match cmd {
            RoomCmd::Close => {
                if self.confirm_withdraw {
                    self.confirm_withdraw = false;
                } else if self.members_open {
                    self.members_open = false;
                } else {
                    self.open = false;
                    self.notice = None;
                }
            }
            RoomCmd::TurnOn => {
                if self.may_switch() && !self.enabled() {
                    self.wants_confirm = true;
                }
            }
            RoomCmd::TurnOff => {
                if self.may_switch() && self.enabled() {
                    self.request_switch(false);
                }
            }
            RoomCmd::New => {
                if self.writer
                    && self.enabled()
                    && matches!(self.room, Room::None)
                    && self.form.is_none()
                {
                    self.form = Some(Form::new());
                    self.outbox.push(ClientFrame::RoomInvite {
                        action: InviteAction::ListInvitable,
                    });
                }
            }
            RoomCmd::Withdraw => {
                let waiting = self.waiting_card();
                if let (true, Some(invite)) = (self.writer, waiting) {
                    if self.confirm_withdraw {
                        self.confirm_withdraw = false;
                        self.answer(invite, InviteChoice::Withdraw, None);
                    } else {
                        self.confirm_withdraw = true;
                    }
                }
            }
            RoomCmd::Members => {
                if matches!(self.room, Room::In(_)) {
                    self.members_open = !self.members_open;
                }
            }
            RoomCmd::Up => self.selected = self.selected.saturating_sub(1),
            RoomCmd::Down => {
                if let Room::In(view) = &self.room {
                    let last = paint::member_rows(view).len().saturating_sub(1);
                    self.selected = (self.selected + 1).min(last);
                }
            }
            RoomCmd::Invite => {
                if let (true, Room::In(view)) = (self.writer && self.members_open, &self.room)
                    && let Some(peer) = paint::invite_again(view, self.selected)
                {
                    self.outbox.push(ClientFrame::RoomInvite {
                        action: InviteAction::Invite { peer },
                    });
                }
            }
            _ => {}
        }
    }

    fn form_key(&mut self, cmd: RoomCmd) {
        let Some(form) = &mut self.form else { return };
        if form.creating {
            return;
        }
        match cmd {
            RoomCmd::Close => self.form = None,
            RoomCmd::NextField => form.next(),
            RoomCmd::PrevField => form.prev(),
            RoomCmd::Up => form.up(),
            RoomCmd::Down => form.down(),
            RoomCmd::Toggle => form.toggle(),
            RoomCmd::Char(c) => form.type_char(c),
            RoomCmd::Backspace => form.backspace(),
            RoomCmd::Submit => match form.ask() {
                Ok(ask) => {
                    form.creating = true;
                    form.error = None;
                    self.to_invite = ask.invite;
                    self.outbox.push(ClientFrame::CreateRoom {
                        name: ask.name,
                        topic: ask.topic,
                        budget: ask.budget,
                        own_limit: ask.own_limit,
                    });
                }
                Err(error) => form.error = Some(format!("Could not create the room: {error}.")),
            },
            _ => {}
        }
    }

    /// Paint the door, the form or the room into `area`.
    pub fn draw(&self, area: Rect, buf: &mut Buffer, keys: &KeyHints) {
        let width = usize::from(area.width.saturating_sub(2));
        let sheet = paint::sheet(self, keys, width, usize::from(area.height));
        paint::render(area, buf, &sheet);
    }
}

fn join_why(why: crate::adapters::shared_room::InviteRefusal) -> JoinWhy {
    use crate::adapters::shared_room::InviteRefusal;
    match why {
        InviteRefusal::RoomFull => JoinWhy::Full,
        InviteRefusal::Expired => JoinWhy::Expired,
        InviteRefusal::TermsChanged => JoinWhy::TermsChanged,
        InviteRefusal::Archived | InviteRefusal::Ended => JoinWhy::Closed,
        InviteRefusal::NotAuthority => JoinWhy::NotAuthority,
    }
}
