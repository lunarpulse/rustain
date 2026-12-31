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

pub mod decide;
pub mod decide_paint;
mod fallback;
mod form;
mod invite_more;
mod lifecycle;
#[cfg(test)]
mod lifecycle_tests;
mod optin;
mod paint;
mod reader;
#[cfg(test)]
mod reader_tests;
mod say;
mod spend;
#[cfg(test)]
mod tests;
mod words;
mod work;
#[cfg(test)]
mod work_tests;

pub(crate) use words::{
    budget_words, countdown, inert, money, parse_money, parse_tokens, tokens, withdrawn_words,
    wrap, wrap_hanging,
};

use std::collections::VecDeque;
use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::decision_queue::INERT_AFTER_PAINT;
use crate::adapters::daemon::protocol::{
    ClientFrame, CreateRoomOutcome, DaemonFrame, InviteOutcome, RoomOutcome, SwitchOutcome,
};
use crate::adapters::shared_room::{
    Budget, EntryHash, InviteAction, InviteCard, InviteChoice, ReceivedState, RoomRefusal,
    RoomView, RoomsLayer, RoomsSwitch, SwitchAction, SwitchRefusal,
};
use crate::adapters::tui::keymap::KeyHints;
use crate::adapters::tui::keymap::table_room::{RoomCmd, RoomPane};
use crate::adapters::tui::room_record::{self, Move, RoomCursor};
use crate::domain::clock::{Clock, SystemClock};
use crate::domain::models::PeerId;

use form::Form;
use say::{Expect, Say};

pub(crate) use fallback::FallbackWait;
pub use lifecycle::{Succession, SuccessorOption};
pub use say::Ask;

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
    /// A sentence of the door's own: what a key could not do and why.
    Plain(String),
    /// An invite this operator sent was refused: whose, and why.
    InviteRefused {
        who: String,
        reason: RoomRefusal,
    },
    /// The creator asked to leave, which this version of the room does not allow.
    CreatorLeave,
}

/// A frame sent that the host has not answered yet.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pending {
    /// An invite to this agent (its own name for it).
    Invite(String),
    /// An answer to this received invite.
    Answer(EntryHash),
    /// The choice of the approval fallback on this received invite, sent before its answer.
    Choice,
}

/// A mediator's proposal to close a discussion this operator opened, as the record says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalFacts {
    /// The entry that holds the proposal.
    pub entry: EntryHash,
    /// The mediator, as the record labels it.
    pub mediator: String,
    /// Its words, made safe to show.
    pub text: String,
    /// The time the discussion began, on this operator's clock.
    pub opened: String,
    /// The item the discussion belongs to: only a discussion of an item can be answered here.
    pub item: Option<EntryHash>,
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
    /// The inviter withdrew the invite while the operator's accepted answer waited.
    Voided { room: String },
    /// The creator left naming this agent: it holds the creator's authority now.
    Succeeded { room: String },
    /// What this host told its own operator and no other member: a body it did not post.
    Told { text: String },
    /// A decision the host took: the operator's own words for what was done.
    Decided { text: String },
}

/// Why a join was refused, in the words the operator reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinWhy {
    Full,
    /// The room has used every membership it can ever have.
    MembershipsUsed,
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
    /// The picker of paired agents to invite into the room that exists.
    picker: Option<invite_more::InvitePicker>,
    /// Agents to invite once the form's room exists.
    to_invite: Vec<PeerId>,
    members_open: bool,
    selected: usize,
    /// The first press of Withdraw was made; the second one sends it.
    /// The first press of Withdraw: the card it named and when. The second press answers
    /// that card once the inert interval has passed, never a held key.
    confirm_withdraw: Option<(EntryHash, u64)>,
    wants_confirm: bool,
    toasts: Vec<Toast>,
    /// Why the host refused an answer to a card, until the card shows it.
    answer_refusals: Vec<(EntryHash, RoomRefusal)>,
    /// The invites sent and answers given that the host has not answered, in the order asked.
    pending: VecDeque<Pending>,
    /// Invite lists asked by the attach itself, whose refusal (rooms off) is no news.
    attach_lists: u8,
    outbox: Vec<ClientFrame>,
    /// Where the reader is in the record, and what it opened.
    cursor: RoomCursor,
    /// The operator's own draft for the room.
    say: Say,
    /// The room answers the host still owes this door, oldest first.
    expect: VecDeque<Expect>,
    /// The proposals this operator answered and the host did not refuse: no card asks again
    /// before the record shows the answer.
    answered: std::collections::HashSet<EntryHash>,
    /// The decisions sent that the host has not answered: their cards are hidden meanwhile.
    deciding: std::collections::HashSet<decide::DecideKey>,
    /// The count of conflicts past the cards the operator was last told about.
    pub(crate) noted_more: u32,
    /// The last sentence the host told this operator that the door showed: said once.
    told: Option<String>,
    /// A change that waits for its confirmation card.
    ask: Option<Ask>,
    /// The Actions list, open on this row.
    actions: Option<usize>,
    /// Whether a room of this version has co-operators and a successor: the profile's answer.
    attendance: fn(u16) -> bool,
    /// Whether a room of this version has items: the profile's answer.
    items: fn(u16) -> bool,
    /// The Work block is open (it folds the members block).
    work_open: bool,
    /// The selected row of the Work block.
    work_sel: usize,
    /// The Post item form.
    item_form: Option<work::ItemForm>,
    /// The form for this writer's own limit.
    limit_form: Option<spend::LimitForm>,
    /// The first press of Release: the item it named and when.
    confirm_release: Option<(EntryHash, u64)>,
    /// The item the next mediator naming is for (`None`: the whole room).
    mediator_item: Option<EntryHash>,
    /// The contribution reader.
    reader: Option<reader::Reader>,
}

impl Default for RoomDoor {
    fn default() -> Self {
        let mut door = Self::with_clock(Arc::new(SystemClock::default()));
        // Clock times of the record read in the operator's own zone.
        door.cursor = RoomCursor::new(chrono::Local::now().offset().local_minus_utc());
        door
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
            picker: None,
            to_invite: Vec::new(),
            members_open: false,
            selected: 0,
            confirm_withdraw: None,
            wants_confirm: false,
            toasts: Vec::new(),
            answer_refusals: Vec::new(),
            attach_lists: 0,
            pending: VecDeque::new(),
            outbox: Vec::new(),
            cursor: RoomCursor::new(0),
            say: Say::default(),
            expect: VecDeque::new(),
            answered: std::collections::HashSet::new(),
            deciding: std::collections::HashSet::new(),
            noted_more: 0,
            told: None,
            ask: None,
            actions: None,
            attendance: lifecycle::profile_has_attendance,
            items: work::profile_has_items,
            work_open: false,
            work_sel: 0,
            item_form: None,
            limit_form: None,
            confirm_release: None,
            mediator_item: None,
            reader: None,
        }
    }

    /// A door that asks `attendance` instead of the profile which versions have co-operators:
    /// the seam a test uses to drive a room of the new version before the host creates one.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_attendance(mut self, attendance: fn(u16) -> bool) -> Self {
        self.attendance = attendance;
        self
    }

    /// A door that asks `items` instead of the profile which versions have items: the seam a
    /// test uses to drive a room with a Work block before the host creates one.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_items(mut self, items: fn(u16) -> bool) -> Self {
        self.items = items;
        self
    }

    /// What the host shows for the door: nothing, the door or room view, or a form that takes
    /// typed text.
    #[must_use]
    pub fn pane(&self) -> Option<RoomPane> {
        match (
            self.open,
            self.form.is_some()
                || self.item_form.is_some()
                || self.limit_form.is_some()
                || self.picker.is_some()
                || self.say.writing,
        ) {
            (false, _) => None,
            (true, false) => Some(RoomPane::Door),
            (true, true) => Some(RoomPane::Form),
        }
    }

    /// Say whether this connection is the writer. A change is a new incarnation: every card
    /// raised before it is withdrawn by the next sync.
    pub fn set_writer(&mut self, writer: bool) {
        if self.writer != writer {
            self.writer = writer;
            self.incarnation += 1;
            // Nothing asked as the old writer is answered to this one, and a picker opened as
            // it belongs to it.
            self.pending.clear();
            self.picker = None;
        }
    }

    /// This connection has just attached: say whether it is the writer and, if it is, ask for
    /// the invites held for it, so one that arrived while nobody was attached is not missed.
    /// With rooms off the host refuses before reading any file, and that refusal is silent.
    pub fn attach(&mut self, writer: bool) {
        self.set_writer(writer);
        if writer {
            self.attach_lists = self.attach_lists.saturating_add(1);
            self.outbox.push(ClientFrame::RoomInvite {
                action: InviteAction::ListInvites,
            });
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

    /// The proposals to close a discussion this operator opened. None for a client that cannot
    /// act: only the opener's writer is asked.
    #[must_use]
    pub(crate) fn proposals(&self) -> Vec<ProposalFacts> {
        let Room::In(view) = &self.room else {
            return Vec::new();
        };
        if !self.can_act() {
            return Vec::new();
        }
        view.proposals_for_viewer()
            .into_iter()
            .filter(|post| !self.answered.contains(&post.entry))
            .map(|post| ProposalFacts {
                entry: post.entry,
                mediator: room_record::label_of(view, post),
                text: words::inert(&post.text, 240),
                opened: view
                    .discussion_root(post)
                    .map(|root| self.cursor.time_of(root.at_ms))
                    .unwrap_or_default(),
                item: post.item,
            })
            .collect()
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

    pub(crate) fn take_answer_refusals(&mut self) -> Vec<(EntryHash, RoomRefusal)> {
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

    /// Choose, on the open card `invite`, whether the room it opens gets this host's approval
    /// fallback once the join is confirmed. Sent before every accept, so the host holds what
    /// the card shows and nothing else.
    pub(crate) fn choose_fallback(&mut self, invite: EntryHash, on: bool) {
        if !self.writer {
            return;
        }
        self.pending.push_back(Pending::Choice);
        self.outbox.push(ClientFrame::RoomInvite {
            action: InviteAction::ChooseFallback { invite, on },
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
        self.pending.push_back(Pending::Answer(invite));
        self.outbox.push(ClientFrame::RoomInvite {
            action: InviteAction::Answer {
                invite,
                choice,
                own_limit: limit,
            },
        });
    }

    fn refresh(&mut self) -> Vec<ClientFrame> {
        let read = self.read_room();
        let mut frames = vec![
            ClientFrame::RoomsSwitch {
                action: SwitchAction::Get,
            },
            read,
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
                // What the invites sent from an open room say changed with them.
                self.reread_when_open();
                true
            }
            DaemonFrame::RoomBody {
                contribution,
                text,
                truncated,
            } => {
                self.body_arrived(contribution, text, *truncated);
                true
            }
            DaemonFrame::RoomNotice { text } => {
                if self.told.as_ref() != Some(text) {
                    self.told = Some(text.clone());
                    self.toasts.push(Toast::Told {
                        text: words::inert(text, 160),
                    });
                }
                true
            }
            DaemonFrame::RoomInviteNotice { waiting } => {
                self.set_writer(false);
                self.waiting = *waiting;
                // The host sends it again when the room changes: an observer's open door reads
                // the room (with an observer's content) as the writer's does.
                self.reread_when_open();
                true
            }
            _ => false,
        }
    }

    /// What the host pushed says the room may have changed: an open door asks for it again, and
    /// so does a writer that holds a room, open or not, so that a conflict, a bundle or a
    /// disagreement that waits for this operator is a card when it arrives and not when the door
    /// is next opened.
    fn reread_when_open(&mut self) {
        let held = self.writer && matches!(self.room, Room::In(_));
        if (self.open || held) && self.enabled() {
            let read = self.read_room();
            self.outbox.push(read);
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
                    let read = self.read_room();
                    self.outbox.push(read);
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
                        // The direction asked; if a read answered first, the opposite of what is held.
                        enable: asked
                            .or_else(|| self.switch.as_ref().map(|held| !held.enabled))
                            .unwrap_or(true),
                        path: config_path.clone(),
                    }),
                };
                // The operator just asked for this: the answer is shown where they look.
                self.open = true;
            }
        }
    }

    fn on_room(&mut self, outcome: &RoomOutcome) {
        let expected = self.expect.pop_front().unwrap_or(Expect::Read);
        let refused = match outcome {
            RoomOutcome::View { .. } => None,
            RoomOutcome::Refused { reason } => Some(*reason),
        };
        match &expected {
            Expect::Post { text, named } => self.post_answered(text, named, refused),
            other => self.act_answered(other, refused),
        }
        match outcome {
            RoomOutcome::View { view } => {
                self.clamp_selection(view);
                self.succeeded(view);
                self.room = Room::In(view.clone());
                self.cursor.set_shared(view.shared.clone());
            }
            // An act that was refused leaves the room as it was: the refusal is not a fact
            // about the room.
            // The one thing it does say is that this connection no longer writes.
            RoomOutcome::Refused { reason } if !matches!(expected, Expect::Read) => {
                if matches!(reason, RoomRefusal::NotWriter) {
                    self.set_writer(false);
                }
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

    /// The new view is about to replace the held one: the selected member or invite stays
    /// selected whatever moved above it, and the index is kept in range otherwise.
    fn clamp_selection(&mut self, view: &RoomView) {
        self.work_sel = self.work_sel.min(view.items.len().saturating_sub(1));
        let held = match &self.room {
            Room::In(old) => paint::member_rows(old)
                .get(self.selected)
                .map(paint::MemberRow::id),
            _ => None,
        };
        let rows = paint::member_rows(view);
        if let Some(at) = held.and_then(|id| rows.iter().position(|row| row.id() == id)) {
            self.selected = at;
        }
        self.selected = self.selected.min(rows.len().saturating_sub(1));
    }

    fn on_created(&mut self, outcome: &CreateRoomOutcome) {
        match outcome {
            CreateRoomOutcome::Created { view } => {
                self.clamp_selection(view);
                self.room = Room::In(view.clone());
                self.cursor.set_shared(view.shared.clone());
                let paired = self
                    .form
                    .as_ref()
                    .and_then(|form| form.peers.clone())
                    .unwrap_or_default();
                self.form = None;
                for peer in std::mem::take(&mut self.to_invite) {
                    let alias = paired
                        .iter()
                        .find(|paired| paired.peer == peer)
                        .map_or_else(
                            || "paired agent".to_owned(),
                            |paired| words::inert(&paired.alias, 24),
                        );
                    self.pending.push_back(Pending::Invite(alias));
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
                self.offer_invite_picker(peers);
            }
            InviteOutcome::Invited { view, .. } => {
                if matches!(self.pending.front(), Some(Pending::Invite(_))) {
                    self.pending.pop_front();
                }
                self.clamp_selection(view);
                self.room = Room::In(view.clone());
                self.cursor.set_shared(view.shared.clone());
            }
            InviteOutcome::Cards { cards } => {
                self.attach_lists = self.attach_lists.saturating_sub(1);
                self.take_cards(cards.clone());
            }
            InviteOutcome::Answered { state, cards } => {
                if matches!(self.pending.front(), Some(Pending::Choice)) {
                    // The choice was kept; the card stays open until the answer that follows.
                    self.pending.pop_front();
                    self.take_cards(cards.clone());
                    return;
                }
                if matches!(self.pending.front(), Some(Pending::Answer(_))) {
                    self.pending.pop_front();
                }
                // The card the answer ended is gone from the list: name its room from the
                // copy held until now.
                let ended = self.cards.iter().find(|held| {
                    held.state.is_open() && !cards.iter().any(|now| now.invite == held.invite)
                });
                let room = ended.map_or_else(
                    || "the room".to_owned(),
                    |held| words::inert(&held.room_name, 40),
                );
                match state {
                    ReceivedState::Withdrawn => {
                        self.notice = Some(Notice::Withdrawn(room.clone()));
                        self.toasts.push(Toast::Withdrawn { room });
                    }
                    ReceivedState::Joined => {
                        self.toasts.push(Toast::Joined { room });
                        let read = self.read_room();
                        self.outbox.push(read);
                    }
                    _ => {}
                }
                // What the answer ended is accounted for here, not again as a departure.
                self.seen
                    .retain(|(hash, _)| cards.iter().any(|now| now.invite == *hash));
                self.confirm_withdraw = None;
                self.take_cards(cards.clone());
            }
            InviteOutcome::Refused { reason } => {
                if self.attach_lists > 0
                    && matches!(reason, RoomRefusal::RoomsOff | RoomRefusal::Unavailable)
                {
                    self.attach_lists -= 1;
                } else if matches!(reason, RoomRefusal::NotWriter) {
                    self.set_writer(false);
                } else if matches!(self.pending.front(), Some(Pending::Choice)) {
                    // The answer that follows still goes, with the fallback off.
                    self.pending.pop_front();
                    self.notice = Some(Notice::Refused(*reason));
                } else if let Some(Pending::Answer(invite)) = self.pending.front().cloned() {
                    // The card whose answer it was shows it, whatever else is open.
                    self.pending.pop_front();
                    self.notice = Some(Notice::Refused(*reason));
                    self.answer_refusals.push((invite, *reason));
                } else if let Some(form) = &mut self.form {
                    form.error = Some(reason.words().to_owned());
                } else if let Some(picker) =
                    self.picker.as_mut().filter(|picker| picker.peers.is_none())
                {
                    // The list of paired agents was refused: the picker says why and offers
                    // the way out and the retry.
                    picker.error = Some(reason.words().to_owned());
                } else if let Some(Pending::Invite(who)) = self.pending.front().cloned() {
                    self.pending.pop_front();
                    self.notice = Some(Notice::InviteRefused {
                        who,
                        reason: *reason,
                    });
                    // What the room shows of its invites is read again.
                    let read = self.read_room();
                    self.outbox.push(read);
                } else {
                    self.notice = Some(Notice::Refused(*reason));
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
                (Some(ReceivedState::Waiting), ReceivedState::Voided(_)) => {
                    self.toasts.push(Toast::Voided { room });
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
        // An accepted answer that leaves the list without a word of ours is the inviter's
        // confirmation: the host joined, the room is there to read.
        let confirmed = self.seen.iter().find(|(hash, state)| {
            *state == ReceivedState::Waiting && !cards.iter().any(|card| card.invite == *hash)
        });
        if let Some((hash, _)) = confirmed {
            let room = self
                .cards
                .iter()
                .find(|held| held.invite == *hash)
                .map_or_else(
                    || "the room".to_owned(),
                    |held| words::inert(&held.room_name, 40),
                );
            self.toasts.push(Toast::Joined { room });
            let read = self.read_room();
            self.outbox.push(read);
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
        if self.item_form.is_some() {
            self.item_form_key(cmd);
        } else if self.limit_form.is_some() {
            self.limit_form_key(cmd);
        } else if self.reader.is_some() {
            self.reader_key(cmd);
        } else if self.picker.is_some() {
            self.picker_key(cmd);
        } else if self.form.is_some() {
            self.form_key(cmd);
        } else if self.say.writing {
            self.say_key(cmd);
        } else {
            self.door_key(cmd);
        }
        self.take_outbox()
    }

    fn door_key(&mut self, cmd: RoomCmd) {
        if self.actions.is_some() {
            return self.actions_key(cmd);
        }
        match cmd {
            RoomCmd::Actions => self.open_actions(),
            RoomCmd::Fallback => self.fallback_key(),
            RoomCmd::Coop => self.coop_key(),
            RoomCmd::Work => self.work_key(),
            RoomCmd::PostItem => self.post_item_key(),
            RoomCmd::Release => self.release_key(),
            RoomCmd::Limit => self.limit_key(),
            RoomCmd::Mediator => self.mediator_key(),
            RoomCmd::Close => {
                // Closing first stops a fetch it is on, takes back an armed Withdraw or
                // Release, then folds the Work and members blocks.
                if self.cancel_fetch() {
                    return;
                }
                if self.confirm_release.take().is_some() {
                    return;
                }
                if self.confirm_withdraw.take().is_none() {
                    if self.work_open {
                        self.work_open = false;
                    } else if self.members_open {
                        self.members_open = false;
                    } else {
                        self.looked();
                        self.open = false;
                        self.notice = None;
                    }
                }
            }
            RoomCmd::TurnOn => {
                if self.may_switch() && !self.enabled() {
                    self.wants_confirm = true;
                }
            }
            RoomCmd::TurnOff => {
                if self.may_switch() && self.enabled() {
                    self.ask = Some(Ask::TurnOff);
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
                    // The second press answers the card the first one named, and no other.
                    let now = self.now_ms();
                    match self.confirm_withdraw {
                        Some((armed, at)) if armed == invite => {
                            let inert =
                                u64::try_from(INERT_AFTER_PAINT.as_millis()).unwrap_or(u64::MAX);
                            if now.saturating_sub(at) >= inert {
                                self.confirm_withdraw = None;
                                self.answer(invite, InviteChoice::Withdraw, None);
                            }
                        }
                        _ => self.confirm_withdraw = Some((invite, now)),
                    }
                }
            }
            RoomCmd::Members => {
                if matches!(self.room, Room::In(_)) {
                    self.members_open = !self.members_open;
                    if self.members_open {
                        self.work_open = false;
                    }
                }
            }
            RoomCmd::Up if self.work_open => self.work_move(false),
            RoomCmd::Down if self.work_open => self.work_move(true),
            RoomCmd::Up if !self.members_open => self.move_entry(Move::Previous),
            RoomCmd::Down if !self.members_open => self.move_entry(Move::Next),
            RoomCmd::Up => self.selected = self.selected.saturating_sub(1),
            RoomCmd::Down => {
                if let Room::In(view) = &self.room {
                    let last = paint::member_rows(view).len().saturating_sub(1);
                    self.selected = (self.selected + 1).min(last);
                }
            }
            RoomCmd::Say => self.start_say(),
            RoomCmd::Leave => self.ask_leave(),
            RoomCmd::Remove => self.ask_remove(),
            RoomCmd::Details => self.toggle_details(),
            RoomCmd::Share => self.share_key(),
            RoomCmd::Submit if self.work_open => self.work_open_item(),
            RoomCmd::Submit => self.open_selected(),
            RoomCmd::Invite if self.manage_notice().is_some() && self.members_open => {
                self.notice = self.manage_notice();
            }
            RoomCmd::Invite => {
                if let (true, Room::In(view)) = (self.writer && self.members_open, &self.room)
                    && let Some(peer) = paint::invite_again(view, self.selected)
                {
                    let alias = view
                        .sent
                        .iter()
                        .find(|sent| sent.to == peer)
                        .and_then(|sent| sent.alias.as_deref())
                        .map_or_else(
                            || "paired agent".to_owned(),
                            |alias| words::inert(alias, 24),
                        );
                    self.pending.push_back(Pending::Invite(alias));
                    self.outbox.push(ClientFrame::RoomInvite {
                        action: InviteAction::Invite { peer },
                    });
                } else if let (true, Room::In(view)) =
                    (self.writer && self.members_open, &self.room)
                    && lifecycle::you_create(view)
                    && self.picker.is_none()
                {
                    self.open_invite_picker();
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
        InviteRefusal::TooManyMemberships => JoinWhy::MembershipsUsed,
        InviteRefusal::Expired => JoinWhy::Expired,
        InviteRefusal::TermsChanged => JoinWhy::TermsChanged,
        InviteRefusal::Archived | InviteRefusal::Ended => JoinWhy::Closed,
        InviteRefusal::NotAuthority => JoinWhy::NotAuthority,
    }
}
