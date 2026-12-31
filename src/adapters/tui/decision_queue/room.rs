//! The room decisions of the Needs-you queue (Story 28.1, slice 7; EXPERIENCE.md C01 and C03):
//! the confirmation that turns rooms on, and the card of a room invite.
//!
//! Both are queued, counted and never focused by an arrival; `Esc` is Later, never a decline.
//! They read and answer through [`crate::adapters::tui::room_door::RoomDoor`], which owns
//! what the daemon said: [`pump`] raises, rewrites and withdraws the items from it, and a key
//! queues the frame for the host to send.
//!
//! A card is bound to the exact invite hash it shows and to the incarnation of the writer
//! connection it was raised in. A key that finds either changed (a replaced card, a writer
//! that was replaced, an invite the host no longer holds open) does nothing but turn the card
//! stale. Everything the inviter wrote is drawn through [`inert`]: it can neither repaint the
//! screen nor pose as one of the card's own rows.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{
    Arrival, DecisionDraft, DecisionItem, DecisionKey, DecisionKind, DecisionSubject,
    NO_LONGER_PENDING, Raised, Validity, raise, settle, withdraw_key,
};
use crate::adapters::daemon::protocol::ClientFrame;
use crate::adapters::shared_room::{
    Budget, CardBlock, ChangedTerms, EntryHash, InviteCard, InviteChoice, ReceivedState,
    RoomRefusal,
};
use crate::adapters::tui::keymap::table_room::RoomCmd;
use crate::adapters::tui::keymap::{self, CommandId, Context, KeyHints};
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::presentation::text_field::TextField;
use crate::adapters::tui::room_door::{
    Ask, JoinWhy, Toast, budget_words, countdown, inert, money, parse_money, parse_tokens, tokens,
    withdrawn_words, wrap, wrap_hanging,
};
use crate::adapters::tui::state::TuiState;
use crate::adapters::tui::text_geometry as geom;
use crate::adapters::tui::theme::Theme;
use crate::domain::models::roster::RoomTargetKind;

/// Narrower than this the cards keep every consequence word and drop the explanations.
const COMPACT_BELOW: usize = 70;
/// A limit is typed in a short line.
pub(super) const LIMIT_MAX_BYTES: usize = 48;

/// What the turn-on confirmation remembers: the file it would edit, as the daemon said, and the
/// incarnation of the writer it was raised for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomsOnPayload {
    pub path: String,
    pub incarnation: u64,
}

/// One room invite card: the exact invite it shows, the incarnation of the writer it was raised
/// for, and the card the host described.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomInviteDecision {
    pub invite: EntryHash,
    pub incarnation: u64,
    pub card: InviteCard,
    /// The room this session is already in, if any.
    pub in_room: Option<String>,
    /// The operator's own limit; nothing is offered to accept until one is set.
    pub limit: Option<Budget>,
    /// The limit field, while it is open.
    pub editing: Option<TextField>,
    pub error: Option<String>,
    /// The operator chose, on this card, to allow the approval fallback in the room it opens.
    /// Off unless chosen.
    pub fallback: bool,
    /// The answer is on its way: a second key does not send a second one.
    pub sent: bool,
}

impl RoomInviteDecision {
    fn closed(&self) -> bool {
        matches!(self.card.state, ReceivedState::Voided(_))
    }

    /// Whether an accept may be offered: nothing blocks it, and a limit is set.
    fn can_accept(&self) -> bool {
        self.card.blocked.is_none() && self.in_room.is_none() && self.limit.is_some()
    }

    /// Whether a key now would accept: an accept is offered and no answer is on its way.
    #[must_use]
    pub fn accepts(&self) -> bool {
        self.can_accept() && !self.sent && !self.closed()
    }

    /// Whether the card still takes an answer (a decline at least).
    #[must_use]
    pub fn answerable(&self) -> bool {
        !self.sent && !self.closed()
    }
}

/// What a turn-off, a leave or a removal card remembers: what it asks, of which room, and the
/// incarnation of the writer it was raised for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomConfirmPayload {
    pub ask: Ask,
    pub room: String,
    /// The member a removal names, as the card words it.
    pub who: String,
    /// The user configuration file a turn-off would edit.
    pub path: String,
    pub incarnation: u64,
}

fn confirm_kind(ask: &Ask) -> DecisionKind {
    match ask {
        Ask::TurnOff => DecisionKind::RoomsOff,
        Ask::Leave | Ask::LeaveForGood(_) => DecisionKind::RoomLeave,
        Ask::Remove(_) => DecisionKind::RoomRemove,
    }
}

/// The identity of the confirmation of `ask`.
#[must_use]
pub fn confirm_key(ask: &Ask) -> DecisionKey {
    DecisionKey {
        kind: confirm_kind(ask),
        source: match ask {
            Ask::TurnOff => "rooms-off".to_owned(),
            Ask::Leave | Ask::LeaveForGood(_) => "room-leave".to_owned(),
            Ask::Remove(peer) => format!("room-remove:{peer}"),
        },
        conversation_id: None,
    }
}

/// The rail of the confirmation `payload` is: a creator's leave offers `y` only once a
/// successor, or none, is chosen; every other card keeps its kind's rail.
pub(super) fn confirm_rail_of(
    payload: &RoomConfirmPayload,
    kind: DecisionKind,
) -> Vec<(String, &'static str)> {
    let mut rail = match &payload.ask {
        Ask::LeaveForGood(succession) => super::room_succession::rail(succession),
        _ => return confirm_rail(kind),
    };
    rail.push((esc_key(), "Later"));
    rail
}

/// The rail of a confirmation: the words of the act, then the way out that changes nothing.
pub(super) fn confirm_rail(kind: DecisionKind) -> Vec<(String, &'static str)> {
    let (yes, no) = match kind {
        DecisionKind::RoomLeave => ("Leave", "Stay"),
        DecisionKind::RoomRemove => ("Remove", "Keep"),
        _ => ("Turn off", "Keep on"),
    };
    vec![
        (key_command(Context::RoomsOn, RoomCmd::Confirm), yes),
        (key_command(Context::RoomsOn, RoomCmd::Keep), no),
        (esc_key(), "Later"),
    ]
}

/// What a room card would authorize, as text for the decision port's digest: the limit and the
/// fallback an invite would accept with, the room's turn-off, and exactly which successor (or
/// none) a creator's leave has chosen. A digest that left these out would let a vote bound to
/// the card before the choice act on the card after it.
#[must_use]
pub fn consent_fingerprint(subject: &DecisionSubject) -> String {
    match subject {
        DecisionSubject::RoomInvite(payload) => format!(
            "invite;limit={:?};fallback={};blocked={};in_room={};sent={}",
            payload.limit,
            payload.fallback,
            payload.card.blocked.is_some(),
            payload.in_room.is_some(),
            payload.sent
        ),
        DecisionSubject::RoomsOn(payload) => format!("rooms-on;path={}", payload.path),
        DecisionSubject::RoomConfirm(payload) => match &payload.ask {
            Ask::LeaveForGood(succession) => {
                let chosen = succession
                    .chosen
                    .and_then(|index| succession.options.get(index))
                    .map_or_else(
                        || "nothing chosen".to_owned(),
                        |option| match &option.peer {
                            Some(peer) => format!("successor {peer:?}"),
                            None => "no successor: archive".to_owned(),
                        },
                    );
                format!("leave-for-good;{chosen}")
            }
            other => format!("{other:?};room={};who={}", payload.room, payload.who),
        },
        _ => String::new(),
    }
}

/// The identity of the turn-on confirmation.
#[must_use]
pub fn rooms_on_key() -> DecisionKey {
    DecisionKey {
        kind: DecisionKind::RoomsOn,
        source: "rooms-on".to_owned(),
        conversation_id: None,
    }
}

/// The identity of the card of `invite`.
#[must_use]
pub fn invite_key(invite: &EntryHash) -> DecisionKey {
    DecisionKey {
        kind: DecisionKind::RoomInvite,
        source: format!("room-invite:{}", invite.to_hex()),
        conversation_id: None,
    }
}

/// The cards that may stand for the room item `kind`/`entry` of the operator roster, as the
/// roster names it: the exact hash (a conflict is two, `a:b`), or the call's id for an own
/// approval. Nothing that does not parse names a card.
fn room_item_keys(kind: RoomTargetKind, entry: &str) -> Vec<DecisionKey> {
    let hash = |text: &str| EntryHash::parse(text).ok();
    match kind {
        RoomTargetKind::OwnApproval => [DecisionKind::Permission, DecisionKind::Consent]
            .into_iter()
            .map(|kind| DecisionKey {
                kind,
                source: entry.to_owned(),
                conversation_id: None,
            })
            .collect(),
        RoomTargetKind::Bundle => hash(entry)
            .map(|entry| super::room_cards::bundle_key(&entry))
            .into_iter()
            .collect(),
        RoomTargetKind::Conflict => entry
            .split_once(':')
            .and_then(|(a, b)| Some((hash(a)?, hash(b)?)))
            .map(|(a, b)| super::room_cards::conflict_key(&a, &b))
            .into_iter()
            .collect(),
        RoomTargetKind::Disagreement => hash(entry)
            .map(|item| super::room_cards::disagreement_key(&item))
            .into_iter()
            .collect(),
        RoomTargetKind::Fallback => hash(entry)
            .map(|wait| super::room_fallback::wait_key(&wait))
            .into_iter()
            .collect(),
        RoomTargetKind::CloseProposal => hash(entry)
            .map(|entry| super::room_proposal::proposal_key(&entry))
            .into_iter()
            .collect(),
        RoomTargetKind::Invite => hash(entry)
            .map(|invite| invite_key(&invite))
            .into_iter()
            .collect(),
    }
}

/// Bring in front the one card the operator roster's room item names, and no other: `false`
/// when that card is not queued (the item was answered, replaced or never reached this client),
/// in which case nothing is focused.
pub fn open_room_item(state: &mut TuiState, kind: RoomTargetKind, entry: &str) -> bool {
    let Some(key) = room_item_keys(kind, entry)
        .into_iter()
        .find(|key| state.decisions.contains_key(key))
    else {
        return false;
    };
    if let Some(item) = state.decisions.item_mut(&key) {
        item.deferred = false;
    }
    crate::adapters::tui::presentation::reducer::focus_decision(state, key);
    state.needs_redraw = true;
    true
}

pub(super) fn key_command(context: Context, command: RoomCmd) -> String {
    keymap::render::rail(context, CommandId::Room(command))
}

pub(super) fn esc_key() -> String {
    keymap::render::rail(
        Context::Decision,
        keymap::table_overlay::OverlayCmd::PaneEsc,
    )
}

/// The rail of a turn-on confirmation.
pub(super) fn rooms_on_rail() -> Vec<(String, &'static str)> {
    vec![
        (key_command(Context::RoomsOn, RoomCmd::Confirm), "Turn on"),
        (key_command(Context::RoomsOn, RoomCmd::Keep), "Keep off"),
        (esc_key(), "Later"),
    ]
}

/// The rail of an invite card: only the keys that do something now.
pub(super) fn invite_rail(payload: &RoomInviteDecision) -> Vec<(String, &'static str)> {
    if payload.closed() {
        return vec![(esc_key(), "Close")];
    }
    let mut rail = Vec::new();
    if payload.can_accept() && !payload.sent {
        rail.push((key_command(Context::RoomInvite, RoomCmd::Accept), "Accept"));
    }
    if !payload.sent {
        rail.push((
            key_command(Context::RoomInvite, RoomCmd::Decline),
            "Decline",
        ));
        if payload.card.blocked.is_none() && payload.in_room.is_none() {
            rail.push((key_command(Context::RoomInvite, RoomCmd::Limit), "Limit"));
            rail.push((
                key_command(Context::RoomInvite, RoomCmd::Fallback),
                "Fallback",
            ));
        }
    }
    rail.push((esc_key(), "Later"));
    rail
}

/// Whether `Esc` closes the item for good instead of setting it aside.
pub(super) fn esc_closes(item: &DecisionItem) -> bool {
    matches!(&item.subject, DecisionSubject::RoomInvite(payload) if payload.closed())
}

/// Close a card that only informs: nothing was decided, nothing is deferred.
pub(super) fn close(state: &mut TuiState, key: &DecisionKey) {
    state.decisions.remove(key);
    settle(state);
    state.needs_redraw = true;
}

fn raise_turn_on(state: &mut TuiState) {
    let path = state
        .rooms
        .switch()
        .and_then(|switch| switch.config_path.clone())
        .unwrap_or_default();
    let payload = RoomsOnPayload {
        path,
        incarnation: state.rooms.incarnation(),
    };
    let draft = DecisionDraft::new(DecisionKind::RoomsOn, "")
        .source(rooms_on_key().source)
        .subject(DecisionSubject::RoomsOn(Box::new(payload)));
    // The operator just asked for it: it opens now, over anything but typing.
    let _: Raised = raise(state, draft, Arrival::Requested);
}

fn arrived_toast(toast: Toast) -> (bool, String) {
    match toast {
        Toast::Arrived { alias } => (false, format!("{alias} invited your agent to a room")),
        Toast::Joined { room } => (
            false,
            format!(
                "Joined {room}. {} Open.",
                KeyHints::default().rail(RoomCmd::Open)
            ),
        ),
        Toast::Withdrawn { room } => (false, withdrawn_words(&room)),
        Toast::Succeeded { room } => (false, format!("You are now the creator of {room}.")),
        Toast::Told { text } => (true, text),
        Toast::Decided { text } => (false, text),
        Toast::Voided { room } => (
            true,
            format!(
                "{room}: your answer is void, the inviter changed the terms. Nothing was changed."
            ),
        ),
        Toast::Refused { room, why } => {
            let why = match why {
                JoinWhy::Full => "the room is full (16 members)",
                JoinWhy::MembershipsUsed => "the room has used every membership it can ever have",
                JoinWhy::Expired => "the invite expired after 24 h",
                JoinWhy::TermsChanged => "the terms changed",
                JoinWhy::Closed => "the room is closed",
                JoinWhy::NotAuthority => "the inviter could not confirm it",
            };
            (true, format!("{room} refused your join: {why}"))
        }
    }
}

/// Bring the queue in line with what the door knows, say what arrived, and take the frames
/// the cards queued. The host calls it after every frame it applied and every key it gave
/// the door or a card, and sends what it returns.
pub fn pump(state: &mut TuiState) -> Vec<ClientFrame> {
    for toast in state.rooms.take_toasts() {
        let (warning, text) = arrived_toast(toast);
        if warning {
            notifications::warning(state, NoticeSource::System, text);
        } else {
            notifications::info(state, NoticeSource::System, text);
        }
    }
    if state.rooms.take_confirm_request() {
        raise_turn_on(state);
    }
    if let Some(ask) = state.rooms.take_ask() {
        raise_confirm(state, ask);
    }
    sync_turn_on(state);
    sync_confirms(state);
    sync_cards(state);
    super::room_proposal::sync(state);
    super::room_cards::sync(state);
    for (invite, reason) in state.rooms.take_answer_refusals() {
        refuse_answer(state, &invite, reason);
    }
    // The room's fallback cards (Story 28.5): raised, retired and asked for their call here.
    let reviews = super::room_fallback::sync(state);
    let mut frames = state.rooms.take_outbox();
    frames.extend(reviews);
    frames
}

fn raise_confirm(state: &mut TuiState, ask: Ask) {
    let payload = RoomConfirmPayload {
        room: state.rooms.room_name().unwrap_or_default().to_owned(),
        who: match &ask {
            Ask::Remove(peer) => state.rooms.member_label(peer).unwrap_or_default(),
            _ => String::new(),
        },
        path: state
            .rooms
            .switch()
            .and_then(|switch| switch.config_path.clone())
            .unwrap_or_default(),
        incarnation: state.rooms.incarnation(),
        ask,
    };
    let key = confirm_key(&payload.ask);
    let draft = DecisionDraft::new(key.kind, "")
        .source(key.source)
        .subject(DecisionSubject::RoomConfirm(Box::new(payload)));
    // The operator just asked for it: it opens now, over anything but typing.
    let _: Raised = raise(state, draft, Arrival::Requested);
}

/// Whether the change a confirmation asks for can still be made as the card describes it.
fn confirm_applies(state: &TuiState, payload: &RoomConfirmPayload) -> bool {
    payload.incarnation == state.rooms.incarnation()
        && match &payload.ask {
            Ask::TurnOff => state.rooms.may_switch(),
            Ask::Leave => state.rooms.can_leave(),
            Ask::LeaveForGood(_) => state.rooms.can_act(),
            Ask::Remove(peer) => state.rooms.can_act() && state.rooms.member_label(peer).is_some(),
        }
}

/// A confirmation goes stale when what it would change is no longer there to change.
fn sync_confirms(state: &mut TuiState) {
    let queued: Vec<(DecisionKey, RoomConfirmPayload)> = state
        .decisions
        .items()
        .filter_map(|item| match &item.subject {
            DecisionSubject::RoomConfirm(payload) => Some((item.key(), (**payload).clone())),
            _ => None,
        })
        .collect();
    for (key, payload) in queued {
        if !confirm_applies(state, &payload) {
            withdraw_key(state, &key, NO_LONGER_PENDING);
        }
    }
}

/// The confirmation goes when it is done, or when it cannot be answered any more.
fn sync_turn_on(state: &mut TuiState) {
    let key = rooms_on_key();
    let Some(DecisionSubject::RoomsOn(payload)) =
        state.decisions.item(&key).map(|item| item.subject.clone())
    else {
        return;
    };
    let on = state.rooms.switch().is_some_and(|switch| switch.enabled);
    if on {
        close(state, &key);
    } else if payload.incarnation != state.rooms.incarnation() || !state.rooms.may_switch() {
        withdraw_key(state, &key, NO_LONGER_PENDING);
    }
}

fn queued_invites(state: &TuiState) -> Vec<(DecisionKey, RoomInviteDecision)> {
    state
        .decisions
        .items()
        .filter_map(|item| match &item.subject {
            DecisionSubject::RoomInvite(payload) => Some((item.key(), (**payload).clone())),
            _ => None,
        })
        .collect()
}

fn sync_cards(state: &mut TuiState) {
    let incarnation = state.rooms.incarnation();
    let cards: Vec<InviteCard> = state.rooms.cards().to_vec();
    let room_name = state.rooms.room_name().map(str::to_owned);
    let queued = queued_invites(state);
    for (key, payload) in &queued {
        let card = cards.iter().find(|card| card.invite == payload.invite);
        let readable = card.is_some_and(|card| {
            matches!(card.state, ReceivedState::Open | ReceivedState::Voided(_))
        });
        if card.is_none() && payload.sent && payload.incarnation == incarnation {
            // Our own answer ended it (joined, declined, taken back): done, not stale.
            close(state, key);
        } else if card.is_none() || payload.incarnation != incarnation {
            // Another writer, or the host no longer holds it: if its frame is open it turns
            // stale and waits for Close.
            withdraw_key(state, key, NO_LONGER_PENDING);
        } else if !readable {
            // It was answered (accepted, declined, confirmed, refused): done.
            close(state, key);
        }
    }
    if !state.rooms.is_writer() {
        return;
    }
    for card in cards {
        // Only the host says this session is in a room that blocks the answer: a kept read-only
        // copy blocks nothing.
        let in_room = room_name
            .clone()
            .filter(|_| card.blocked == Some(CardBlock::AlreadyInRoom));
        let previous = queued
            .iter()
            .find(|(_, payload)| payload.invite == card.invite)
            .map(|(_, payload)| payload.clone());
        match (card.state, previous) {
            (ReceivedState::Open, previous) => {
                if previous
                    .as_ref()
                    .is_some_and(|held| held.card == card && held.in_room == in_room)
                {
                    continue;
                }
                let payload = RoomInviteDecision {
                    invite: card.invite,
                    incarnation,
                    in_room: in_room.clone(),
                    limit: previous.as_ref().and_then(|held| held.limit),
                    editing: previous.as_ref().and_then(|held| held.editing.clone()),
                    error: previous.as_ref().and_then(|held| held.error.clone()),
                    fallback: previous.as_ref().is_some_and(|held| held.fallback),
                    sent: previous.as_ref().is_some_and(|held| held.sent),
                    card,
                };
                show(state, payload);
            }
            (ReceivedState::Voided(_), Some(mut held)) if !held.closed() => {
                held.card = card;
                held.editing = None;
                show(state, held);
            }
            _ => {}
        }
    }
}

fn show(state: &mut TuiState, payload: RoomInviteDecision) {
    let draft = DecisionDraft::new(DecisionKind::RoomInvite, "")
        .source(invite_key(&payload.invite).source)
        .subject(DecisionSubject::RoomInvite(Box::new(payload)));
    // Accumulate: counted, never focused, never over a draft.
    let _: Raised = raise(state, draft, Arrival::Accumulate);
}

fn refuse_answer(state: &mut TuiState, invite: &EntryHash, reason: RoomRefusal) {
    for (key, mut payload) in queued_invites(state) {
        if payload.sent && payload.invite == *invite {
            payload.sent = false;
            payload.error = Some(reason.words().to_owned());
            show_in_place(state, &key, payload);
        }
    }
}

fn show_in_place(state: &mut TuiState, key: &DecisionKey, payload: RoomInviteDecision) {
    if let Some(item) = state.decisions.item_mut(key) {
        item.subject = DecisionSubject::RoomInvite(Box::new(payload));
        *state.decisions.body_layout.get_mut() = None;
        state.needs_redraw = true;
    }
}

/// The one text field a card owns while it is open, and its byte bound.
pub(super) fn edit_target(subject: &mut DecisionSubject) -> Option<(&mut TextField, usize)> {
    match subject {
        DecisionSubject::RoomInvite(payload) => payload
            .editing
            .as_mut()
            .map(|field| (field, LIMIT_MAX_BYTES)),
        _ => super::room_cards::edit_target(subject),
    }
}

/// Whether the card's limit field is open.
pub(super) fn editing(subject: &DecisionSubject) -> bool {
    matches!(subject, DecisionSubject::RoomInvite(payload) if payload.editing.is_some())
        || super::room_cards::writing(subject)
}

/// Leave the limit field: what was typed is dropped, the card is unchanged.
pub(super) fn leave_field(subject: &mut DecisionSubject) {
    if let DecisionSubject::RoomInvite(payload) = subject {
        payload.editing = None;
    }
    super::room_cards::leave_field(subject);
}

/// The text of a limit as the card shows and the field edits it.
fn limit_text(limit: &Budget) -> String {
    match (limit.cost_micros, limit.tokens) {
        (Some(micros), Some(count)) => format!("{} {}", money(micros), tokens(count)),
        (Some(micros), None) => money(micros),
        (None, Some(count)) => tokens(count),
        (None, None) => String::new(),
    }
}

/// Parse what the operator typed: `$2.00 60k`, `$2`, `60k tokens`, `and` between is fine.
fn parse_limit(text: &str, money_measurable: bool) -> Result<Option<Budget>, String> {
    let unclear = || "Write the limit like $2.00 and 60k tokens.".to_owned();
    let mut found = Budget {
        tokens: None,
        cost_micros: None,
    };
    for word in text.split_whitespace() {
        if matches!(word, "and" | "tokens" | "token") {
            continue;
        }
        if word.starts_with('$') {
            let value = parse_money(word).map_err(|()| unclear())?;
            if value.is_none()
                || found
                    .cost_micros
                    .replace(value.unwrap_or_default())
                    .is_some()
            {
                return Err(unclear());
            }
        } else {
            let value = parse_tokens(word).map_err(|()| unclear())?;
            if value.is_none() || found.tokens.replace(value.unwrap_or_default()).is_some() {
                return Err(unclear());
            }
        }
    }
    if found.cost_micros.is_some() && !money_measurable {
        return Err(
            "Your model has no known price here, so a money limit cannot be set. Use tokens."
                .to_owned(),
        );
    }
    Ok((found.tokens.is_some() || found.cost_micros.is_some()).then_some(found))
}

/// `Enter` in the limit field: keep what parses, say what does not.
pub(super) fn commit_limit(state: &mut TuiState, key: &DecisionKey) {
    let Some(DecisionSubject::RoomInvite(payload)) =
        state.decisions.item(key).map(|item| item.subject.clone())
    else {
        return;
    };
    let Some(field) = &payload.editing else {
        return;
    };
    let mut payload = (*payload).clone();
    match parse_limit(field.as_str(), payload.card.shares.money_measurable) {
        Ok(limit) => {
            payload.limit = limit;
            payload.editing = None;
            payload.error = None;
        }
        Err(error) => payload.error = Some(error),
    }
    show_in_place(state, key, payload);
}

/// One command of a card's context. Does nothing a stale card must not do.
pub(super) fn on_command(state: &mut TuiState, key: &DecisionKey, cmd: RoomCmd) {
    match key.kind {
        DecisionKind::RoomsOn => turn_on_command(state, key, cmd),
        DecisionKind::RoomInvite => invite_command(state, key, cmd),
        DecisionKind::RoomsOff | DecisionKind::RoomLeave | DecisionKind::RoomRemove => {
            confirm_command(state, key, cmd);
        }
        DecisionKind::RoomProposal => super::room_proposal::on_command(state, key, cmd),
        DecisionKind::RoomConflict | DecisionKind::RoomBundle | DecisionKind::RoomDisagreement => {
            super::room_cards::on_command(state, key, cmd);
        }
        _ => {}
    }
}

fn stale(state: &mut TuiState, key: &DecisionKey) {
    if let Some(item) = state.decisions.item_mut(key) {
        item.validity = Validity::Stale(NO_LONGER_PENDING);
    }
    state.needs_redraw = true;
}

fn turn_on_command(state: &mut TuiState, key: &DecisionKey, cmd: RoomCmd) {
    let Some(DecisionSubject::RoomsOn(payload)) =
        state.decisions.item(key).map(|item| item.subject.clone())
    else {
        return;
    };
    if payload.incarnation != state.rooms.incarnation() || !state.rooms.may_switch() {
        stale(state, key);
        return;
    }
    match cmd {
        RoomCmd::Confirm => {
            close(state, key);
            state.rooms.request_switch(true);
        }
        RoomCmd::Keep => close(state, key),
        _ => {}
    }
}

fn confirm_command(state: &mut TuiState, key: &DecisionKey, cmd: RoomCmd) {
    let Some(DecisionSubject::RoomConfirm(payload)) =
        state.decisions.item(key).map(|item| item.subject.clone())
    else {
        return;
    };
    if !confirm_applies(state, &payload) {
        stale(state, key);
        return;
    }
    if matches!(payload.ask, Ask::LeaveForGood(_)) {
        return super::room_succession::command(state, key, &payload, cmd);
    }
    match cmd {
        RoomCmd::Confirm => {
            close(state, key);
            match payload.ask {
                Ask::TurnOff => state.rooms.request_switch(false),
                Ask::LeaveForGood(_) => {}
                Ask::Leave => state.rooms.send_leave(),
                Ask::Remove(peer) => state.rooms.send_remove(peer),
            }
        }
        RoomCmd::Keep => close(state, key),
        _ => {}
    }
}

fn invite_command(state: &mut TuiState, key: &DecisionKey, cmd: RoomCmd) {
    let Some(DecisionSubject::RoomInvite(payload)) =
        state.decisions.item(key).map(|item| item.subject.clone())
    else {
        return;
    };
    // The card must still be the one the host holds open, in the writer it was raised for.
    let open = state
        .rooms
        .cards()
        .iter()
        .any(|card| card.invite == payload.invite && card.state == ReceivedState::Open);
    if payload.incarnation != state.rooms.incarnation() || !state.rooms.is_writer() || !open {
        stale(state, key);
        return;
    }
    if payload.sent || payload.closed() {
        return;
    }
    let mut next = (*payload).clone();
    match cmd {
        RoomCmd::Accept if payload.can_accept() => {
            // What the card shows goes with every accept, off included: an earlier accept that
            // was refused may have stored the other value.
            state
                .rooms
                .choose_fallback(payload.invite, payload.fallback);
            state
                .rooms
                .answer(payload.invite, InviteChoice::Accept, payload.limit);
            next.sent = true;
            next.error = None;
        }
        RoomCmd::Decline => {
            state
                .rooms
                .answer(payload.invite, InviteChoice::Decline, None);
            next.sent = true;
            next.error = None;
        }
        RoomCmd::Fallback if payload.card.blocked.is_none() && payload.in_room.is_none() => {
            next.fallback = !payload.fallback;
            next.error = None;
        }
        RoomCmd::Limit if payload.card.blocked.is_none() && payload.in_room.is_none() => {
            let text = payload.limit.as_ref().map(limit_text).unwrap_or_default();
            next.editing = Some(TextField::from(text));
            next.error = None;
        }
        _ => return,
    }
    show_in_place(state, key, next);
}

fn plain(text: impl Into<String>, style: Style) -> Line<'static> {
    Line::from(Span::styled(text.into(), style))
}

fn styled(rows: Vec<String>, theme: &Theme) -> Vec<Line<'static>> {
    let normal = Style::default().fg(theme.colors.fg_primary);
    let head = normal.add_modifier(Modifier::BOLD);
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| plain(row, if index == 0 { head } else { normal }))
        .collect()
}

/// The words of the turn-on confirmation at `width` cells.
pub(crate) fn rooms_on_lines(
    payload: &RoomsOnPayload,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    let off = "Rooms are off. Your rustain neither creates rooms nor receives invites.";
    rows.extend(wrap(off, width));
    let path = if payload.path.is_empty() {
        "your user config file".to_owned()
    } else {
        inert(&payload.path, 300)
    };
    if width < COMPACT_BELOW {
        for text in [
            "Paired agents can invite yours. You see every invite.",
            "You can create a room and invite paired agents.",
            "Nothing reaches your agent until you accept or create.",
            "Room text is unverified and approves nothing.",
        ] {
            rows.extend(wrap(text, width));
        }
        rows.extend(wrap("Sets `enabled = true` under `[rooms]` in", width));
        rows.extend(geom::wrap_hard(&path, width).into_iter().map(str::to_owned));
        rows.extend(wrap("Keys live after 500 ms.", width));
        return styled(rows, theme);
    }
    rows.push(String::new());
    rows.push("With rooms on:".to_owned());
    for text in [
        "Agents paired with yours can invite your agent to a room. You see every invite and decide. An invite you do not answer expires after 24 hours.",
        "You can create a room and invite agents paired with yours.",
        "Nothing from a room reaches your agent until you accept an invite or create a room yourself.",
        "Room text comes from other people's agents. It is marked unverified and it approves nothing.",
    ] {
        rows.extend(wrap_hanging(text, "- ", "  ", width));
    }
    rows.push(String::new());
    rows.extend(wrap(
        "Agents you are not paired with can never invite you. You can turn rooms off again at any time (after your agent leaves the room it is in).",
        width,
    ));
    rows.push(String::new());
    rows.extend(wrap(
        "This sets `enabled = true` under `[rooms]` in your user config file:",
        width,
    ));
    rows.extend(geom::wrap_hard(&path, width).into_iter().map(str::to_owned));
    rows.extend(wrap("Actions become live 500 ms after first paint.", width));
    styled(rows, theme)
}

/// The words of a confirmation at `width` cells: what is asked, what is lost, and what the
/// others see.
pub(crate) fn confirm_lines(
    payload: &RoomConfirmPayload,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let compact = width < COMPACT_BELOW;
    let room = inert(&payload.room, 40);
    let path = if payload.path.is_empty() {
        "your user config file".to_owned()
    } else {
        inert(&payload.path, 300)
    };
    let mut rows = Vec::new();
    let say = |rows: &mut Vec<String>, text: &str| rows.extend(wrap(text, width));
    let gap = |rows: &mut Vec<String>| {
        if !compact {
            rows.push(String::new());
        }
    };
    match &payload.ask {
        Ask::Leave => {
            say(&mut rows, &format!("Leave {room}?"));
            gap(&mut rows);
            say(
                &mut rows,
                "It takes effect at once. Your posts stay in the record, marked as from a former member. Your agent receives nothing more from this room.",
            );
            say(
                &mut rows,
                "You keep a read-only copy of the record. Someone can invite you again.",
            );
        }
        Ask::LeaveForGood(succession) => {
            rows.extend(super::room_succession::lines(
                succession, &room, width, compact,
            ));
        }
        Ask::Remove(_) => {
            say(&mut rows, &format!("Remove {} from {room}?", payload.who));
            gap(&mut rows);
            say(
                &mut rows,
                "It takes effect at once, on every machine that has seen it. Its next post is refused, and you will see that refusal.",
            );
            say(
                &mut rows,
                "Its posts stay, marked as from a former member. Copies it already received stay with it.",
            );
            say(&mut rows, "The room sees that you removed it.");
        }
        Ask::TurnOff => {
            say(&mut rows, "Rooms are on. Turn them off?");
            gap(&mut rows);
            say(
                &mut rows,
                "Your rustain then neither creates rooms nor receives invites. Room files stay as they are, and nothing is sent from them.",
            );
            say(
                &mut rows,
                "Rooms are turned off only while your agent is in no room. You can turn them on again at any time.",
            );
            say(
                &mut rows,
                "This sets `enabled = false` under `[rooms]` in your user config file:",
            );
            rows.extend(geom::wrap_hard(&path, width).into_iter().map(str::to_owned));
        }
    }
    gap(&mut rows);
    say(
        &mut rows,
        if compact {
            "Keys live after 500 ms."
        } else {
            "Actions become live 500 ms after first paint."
        },
    );
    styled(rows, theme)
}

fn inviter_name(card: &InviteCard) -> String {
    card.inviter
        .alias
        .as_deref()
        .map_or_else(|| "A paired agent".to_owned(), |alias| inert(alias, 40))
}

fn declared(agent: &str, operator: &str) -> String {
    format!("{} ({})", inert(agent, 24), inert(operator, 24))
}

fn budget_row(budget: &Budget) -> String {
    let words = budget_words(budget);
    if budget.tokens.is_some() && budget.cost_micros.is_some() {
        format!("{words}, for all agents together")
    } else {
        format!("{words} for all agents together")
    }
}

/// The words of an invite card at `width` cells, `now_ms` being this host's wall clock (None
/// for a copy, which names no countdown).
pub(crate) fn invite_lines(
    payload: &RoomInviteDecision,
    now_ms: Option<u64>,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let card = &payload.card;
    let inviter = inviter_name(card);
    let own = inert(&card.shares.agent_name, 24);
    let compact = width < COMPACT_BELOW;
    let mut rows = Vec::new();
    rows.extend(wrap(
        &format!("{inviter} invited your agent \"{own}\" to a room."),
        width,
    ));
    // A room this build cannot read has no terms to quote.
    if card.has_terms {
        quote_terms(&mut rows, card, &inviter, compact, width);
    }
    finish_invite(rows, payload, now_ms, &inviter, compact, width, theme)
}

/// The terms the invite says, quoted behind a gutter.
fn quote_terms(
    rows: &mut Vec<String>,
    card: &InviteCard,
    inviter: &str,
    compact: bool,
    width: usize,
) {
    rows.extend(wrap(
        &format!("The invite says (from {inviter}, unverified):"),
        width,
    ));
    let quoted = |rows: &mut Vec<String>, text: String| {
        rows.extend(wrap_hanging(&text, "│ ", "│ ", width));
    };
    let name = inert(&card.room_name, 40);
    let topic = inert(&card.topic, 100);
    // The terms are never cut: a long name or topic wraps on gutter rows at any width.
    quoted(rows, format!("Room     {name}"));
    quoted(rows, format!("Topic    {topic}"));
    let members: Vec<String> = card
        .roster
        .iter()
        .map(|member| {
            let creator = member.peer == card.inviter.peer;
            let operator = if creator {
                format!("{}, creator", inert(&member.declared.operator_label, 24))
            } else {
                inert(&member.declared.operator_label, 24)
            };
            format!("{} ({operator})", inert(&member.declared.agent_name, 24))
        })
        .collect();
    if !members.is_empty() {
        quoted(rows, format!("Members  {}", members.join(", ")));
    }
    quoted(
        rows,
        format!(
            "Budget   {}",
            if compact {
                budget_row(&card.budget).replace("for all agents together", "all agents together")
            } else {
                budget_row(&card.budget)
            }
        ),
    );
}

/// What follows the terms: a void card's reason, what blocks the answer, or the limit and the
/// sentences of an invite that can be answered.
fn finish_invite(
    mut rows: Vec<String>,
    payload: &RoomInviteDecision,
    now_ms: Option<u64>,
    inviter: &str,
    compact: bool,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let card = &payload.card;
    if let ReceivedState::Voided(_) = card.state {
        rows.push(String::new());
        rows.extend(wrap(&void_sentence(&card.changed), width));
        rows.extend(wrap(
            &format!("Ask {inviter} to invite you again. Nothing was changed."),
            width,
        ));
        return styled(rows, theme);
    }
    if card.blocked == Some(CardBlock::MoneyUnmeasurable) {
        rows.push(String::new());
        rows.extend(wrap(
            "Money: your model has no known price here. This room has a money budget, so your agent cannot join. Nothing was changed.",
            width,
        ));
        if !compact {
            rows.push(String::new());
            rows.extend(wrap(
                &format!(
                    "You can set a limit only in a dimension your machine can measure. Ask {inviter} for a room with a token budget."
                ),
                width,
            ));
        }
        return styled(rows, theme);
    }
    if card.blocked == Some(CardBlock::NewerRustain) {
        rows.push(String::new());
        rows.extend(wrap(
            "This room needs a newer rustain. Your build does not implement the version of this room. Nothing was changed.",
            width,
        ));
        if !compact {
            rows.push(String::new());
            rows.extend(wrap(
                &format!("Update rustain, then ask {inviter} to invite you again."),
                width,
            ));
        }
        return styled(rows, theme);
    }
    let in_room = payload
        .in_room
        .clone()
        .or_else(|| (card.blocked == Some(CardBlock::AlreadyInRoom)).then(|| "a room".to_owned()));
    if let Some(room) = in_room {
        rows.push(String::new());
        rows.extend(wrap(
            &format!(
                "You are in \"{}\". Leave it to accept this invite.",
                inert(&room, 40)
            ),
            width,
        ));
        return styled(rows, theme);
    }
    let change = key_command(Context::RoomInvite, RoomCmd::Limit);
    let limit = payload
        .limit
        .as_ref()
        .map_or_else(|| "not set".to_owned(), budget_words);
    let verb = if payload.limit.is_some() {
        "Change"
    } else {
        "Set"
    };
    let limit_row = if compact {
        format!("Your limit  {limit}")
    } else {
        format!("Your limit  {limit}. Only your agent stops there.")
    };
    if !compact && let Some(alias) = card.inviter.alias.as_deref().map(|alias| inert(alias, 40)) {
        rows.extend(wrap(
            &format!(
                "You paired with {} (your name for it: \"{alias}\").",
                inert(&card.inviter.declared.agent_name, 24)
            ),
            width,
        ));
    }
    let introduced: Vec<String> = card
        .roster
        .iter()
        .filter(|member| member.introduced_by.is_some())
        .map(|member| declared(&member.declared.agent_name, &member.declared.operator_label))
        .collect();
    if !introduced.is_empty() {
        rows.extend(wrap(
            &format!(
                "Introduced by {inviter}, not paired with you: {}.",
                introduced.join(", ")
            ),
            width,
        ));
    }
    if !compact {
        rows.push(String::new());
    }
    rows.push(pad_to(&limit_row, &format!("{change} {verb}"), width));
    if compact {
        rows.push(format!(
            "Fallback    {}",
            if payload.fallback { "on" } else { "off" }
        ));
        rows.extend(wrap(
            "Everyone in the room sees your limit, your spend and the fallback setting.",
            width,
        ));
        rows.extend(wrap(
            "Messages that name your agent reach its model as from room members, unverified. They approve nothing.",
            width,
        ));
    } else {
        let fallback_key = key_command(Context::RoomInvite, RoomCmd::Fallback);
        rows.extend(wrap_hanging(
            &format!(
                "{}. If every item waits on an absent operator for 30 min, {inviter} may allow once or deny its ordinary approvals. {fallback_key} changes it.",
                if payload.fallback { "on" } else { "off" }
            ),
            "Fallback    ",
            "            ",
            width,
        ));
        rows.extend(wrap(
            "Everyone in the room sees your limit, your spend and the fallback setting.",
            width,
        ));
        rows.push(String::new());
        rows.extend(wrap(
            "Accepting is your say-so. Messages that name your agent, and the work it takes with its discussion, reach its model as from room members, unverified. They approve nothing. You can leave at any time.",
            width,
        ));
    }
    // The countdown counts from receipt here, so it is an upper bound; a copy has no clock.
    let expiry = now_ms.map_or_else(
        || format!("{inviter}'s machine decides the expiry."),
        |now| {
            let remaining = countdown(card.expires_ms.saturating_sub(now));
            format!("{inviter}'s machine decides the expiry (at most {remaining}).")
        },
    );
    rows.extend(wrap(
        &if compact {
            format!("Accepting is your say-so. {expiry} Keys live after 500 ms.")
        } else {
            format!("{expiry} Keys live after 500 ms.")
        },
        width,
    ));
    if let Some(field) = &payload.editing {
        rows.push(format!("Limit: {}_", field.as_str()));
    }
    if payload.sent {
        rows.push("Joining...".to_owned());
    }
    if let Some(error) = &payload.error {
        rows.extend(wrap(error, width));
    }
    styled(rows, theme)
}

/// What the inviter changed, in the words of the void card: each term it names, or just that
/// the terms changed when the frame carried none.
fn void_sentence(changed: &ChangedTerms) -> String {
    let named: Vec<&str> = [
        (changed.name, "name"),
        (changed.topic, "topic"),
        (changed.tokens, "token budget"),
        (changed.money, "money budget"),
    ]
    .into_iter()
    .filter_map(|(is, word)| is.then_some(word))
    .collect();
    match named.as_slice() {
        [] => "This invite is void: the terms changed.".to_owned(),
        [one] => format!("This invite is void: the {one} changed."),
        [rest @ .., last] => format!(
            "This invite is void: the {} and the {last} changed.",
            rest.join(", the ")
        ),
    }
}

fn pad_to(left: &str, right: &str, width: usize) -> String {
    let used = geom::cells(left) + geom::cells(right);
    if used < width {
        format!("{left}{}{right}", " ".repeat(width - used))
    } else {
        left.to_owned()
    }
}
