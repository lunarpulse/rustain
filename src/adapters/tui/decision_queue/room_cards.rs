//! The conflict, bundle and disagreement cards of the Needs-you queue (Story 28.4, unit D7b).
//!
//! A card exists on the host of a creator or a co-operator, and on no other: the door tells
//! [`sync`] what waits for this operator and nothing else raises one. It is queued, counted and
//! never focused by an arrival. The frames and the small state their keys move are
//! [`decide_paint`](crate::adapters::tui::room_door::decide_paint) and
//! [`room_decide`](super::room_decide); this file keeps them in the queue, turns the one thing a
//! frame may ask into the frame the host judges, and keeps typed text (a reason, the operator's
//! own words) in the card's own field, so a key typed there can never answer a card.
//!
//! The frame paints whole (its own title, crumb and rail): the queue's chrome is not drawn
//! around it. `Esc` is Later and decides nothing. A frame sent closes the card and the door
//! keeps the subject hidden until the host answers; what the host took is told once, in the
//! operator's words, and what it refused shows its sentence and the card is raised again, so an
//! outcome that did not happen is never shown as done.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::room::{close, esc_key};
use super::room_decide::{self, Sent, Step};
use super::{
    Arrival, DecisionDraft, DecisionKey, DecisionKind, DecisionSubject, NO_LONGER_PENDING, Raised,
    raise, withdraw_key,
};
use crate::adapters::shared_room::{
    ConflictChoice, DisagreementChoice, EntryHash, MAX_SEND_BACK_REASON_BYTES, RoomAction,
};
use crate::adapters::tui::keymap::KeyHints;
use crate::adapters::tui::keymap::table_room::RoomCmd;
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::presentation::text_field::TextField;
use crate::adapters::tui::room_door::decide::{
    BundleCard, ConflictCard, DecideKey, DecideSet, DisagreementCard,
};
use crate::adapters::tui::room_door::decide_paint::{
    BundleAsk, BundleStep, Chrome, ConflictAsk, ConflictOption, DisagreementAsk,
    DisagreementOutcome, Keys, OWN_WORDS_MAX_BYTES, bundle_page, conflict_page, disagreement_page,
    paint_bundle, paint_conflict, paint_disagreement,
};
use crate::adapters::tui::room_door::inert;
use crate::adapters::tui::state::TuiState;

/// One conflict card: what the room says, and where the operator's keys have got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomConflictPayload {
    pub card: ConflictCard,
    pub ask: ConflictAsk,
}

/// One bundle card; `field` holds the reason while it is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomBundlePayload {
    pub card: BundleCard,
    pub ask: BundleAsk,
    pub field: TextField,
}

/// One disagreement card; `field` holds the operator's own words while they are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomDisagreementPayload {
    pub card: DisagreementCard,
    pub ask: DisagreementAsk,
    pub field: TextField,
}

/// The key texts the frames name, read from the keymap table: they follow a rebinding.
#[must_use]
pub fn keys_of(hints: &KeyHints) -> Keys {
    Keys {
        select: format!(
            "{}/{}",
            hints.label_at(RoomCmd::Up, 0),
            hints.label_at(RoomCmd::Down, 0)
        ),
        choose: hints.label(RoomCmd::Toggle),
        confirm: hints.label(RoomCmd::Confirm),
        read: hints.label(RoomCmd::Read),
        send_back: hints.label(RoomCmd::SendBack),
        reason: hints.label(RoomCmd::Reason),
        summary: hints.label(RoomCmd::Summary),
        later: hints.label(RoomCmd::Later),
    }
}

fn chrome(pending: usize) -> Chrome {
    Chrome {
        keys: keys_of(&KeyHints::default()),
        pending,
    }
}

/// The identity of the card of the conflict between `a` and `b` (the lower hash first).
#[must_use]
pub fn conflict_key(a: &EntryHash, b: &EntryHash) -> DecisionKey {
    DecisionKey {
        kind: DecisionKind::RoomConflict,
        source: format!("room-conflict:{}:{}", a.to_hex(), b.to_hex()),
        conversation_id: None,
    }
}

/// The identity of the card of the bundle revision `entry`.
#[must_use]
pub fn bundle_key(entry: &EntryHash) -> DecisionKey {
    DecisionKey {
        kind: DecisionKind::RoomBundle,
        source: format!("room-bundle:{}", entry.to_hex()),
        conversation_id: None,
    }
}

/// The identity of the card of the disagreement about `item`.
#[must_use]
pub fn disagreement_key(item: &EntryHash) -> DecisionKey {
    DecisionKey {
        kind: DecisionKind::RoomDisagreement,
        source: format!("room-disagreement:{}", item.to_hex()),
        conversation_id: None,
    }
}

fn queued(state: &TuiState, kind: DecisionKind) -> Vec<DecisionKey> {
    state
        .decisions
        .items()
        .filter(|item| item.kind == kind)
        .map(|item| item.key())
        .collect()
}

fn put(state: &mut TuiState, key: &DecisionKey, subject: DecisionSubject) {
    if let Some(item) = state.decisions.item_mut(key) {
        item.subject = subject;
        *state.decisions.body_layout.get_mut() = None;
        state.needs_redraw = true;
    }
}

fn announce(state: &mut TuiState, what: &str) {
    notifications::info(
        state,
        NoticeSource::System,
        format!("{what} waits for your decision"),
    );
}

/// Bring the cards in line with what the door says waits for this operator: one is raised,
/// counted and never focused when it arrives, one is rewritten when the record changed what
/// it shows (what the operator chose is kept), and one goes when nothing waits for it.
pub(super) fn sync(state: &mut TuiState) {
    let set = if state.rooms.is_writer() {
        state.rooms.decide_set()
    } else {
        DecideSet::default()
    };

    // The conflicts that have no card are counted, once per change of the count.
    if set.more_conflicts != state.rooms.noted_more {
        state.rooms.noted_more = set.more_conflicts;
        if set.more_conflicts > 0 {
            notifications::info(
                state,
                NoticeSource::System,
                format!(
                    "And {} more conflicts wait in the room; decide the ones shown first",
                    set.more_conflicts
                ),
            );
        }
    }

    let wanted: Vec<DecisionKey> = set
        .conflicts
        .iter()
        .map(|card| conflict_key(&card.a, &card.b))
        .collect();
    for key in queued(state, DecisionKind::RoomConflict) {
        if !wanted.contains(&key) {
            withdraw_key(state, &key, NO_LONGER_PENDING);
        }
    }
    for card in set.conflicts {
        let key = conflict_key(&card.a, &card.b);
        match state.decisions.item(&key).map(|item| item.subject.clone()) {
            Some(DecisionSubject::RoomConflict(held)) if held.card != card => {
                let ask = held.ask.clone();
                put(
                    state,
                    &key,
                    DecisionSubject::RoomConflict(Box::new(RoomConflictPayload { card, ask })),
                );
            }
            Some(_) => {}
            None => {
                announce(
                    state,
                    &format!(
                        "A conflict between {} and {}",
                        inert(&card.view.a.label, 12),
                        inert(&card.view.b.label, 12)
                    ),
                );
                let draft = DecisionDraft::new(DecisionKind::RoomConflict, "")
                    .source(key.source)
                    .subject(DecisionSubject::RoomConflict(Box::new(
                        RoomConflictPayload {
                            card,
                            ask: ConflictAsk::default(),
                        },
                    )));
                let _: Raised = raise(state, draft, Arrival::Accumulate);
            }
        }
    }

    let wanted: Vec<DecisionKey> = set
        .bundles
        .iter()
        .map(|card| bundle_key(&card.entry))
        .collect();
    for key in queued(state, DecisionKind::RoomBundle) {
        if !wanted.contains(&key) {
            withdraw_key(state, &key, NO_LONGER_PENDING);
        }
    }
    for card in set.bundles {
        let key = bundle_key(&card.entry);
        match state.decisions.item(&key).map(|item| item.subject.clone()) {
            Some(DecisionSubject::RoomBundle(held)) if held.card != card => {
                let mut next = (*held).clone();
                next.card = card;
                put(state, &key, DecisionSubject::RoomBundle(Box::new(next)));
            }
            Some(_) => {}
            None => {
                announce(state, &format!("Bundle r{}", card.view.revision));
                let draft = DecisionDraft::new(DecisionKind::RoomBundle, "")
                    .source(key.source)
                    .subject(DecisionSubject::RoomBundle(Box::new(RoomBundlePayload {
                        card,
                        ask: BundleAsk::default(),
                        field: TextField::from(""),
                    })));
                let _: Raised = raise(state, draft, Arrival::Accumulate);
            }
        }
    }

    let wanted: Vec<DecisionKey> = set
        .disagreements
        .iter()
        .map(|card| disagreement_key(&card.item))
        .collect();
    for key in queued(state, DecisionKind::RoomDisagreement) {
        if !wanted.contains(&key) {
            withdraw_key(state, &key, NO_LONGER_PENDING);
        }
    }
    for card in set.disagreements {
        let key = disagreement_key(&card.item);
        match state.decisions.item(&key).map(|item| item.subject.clone()) {
            Some(DecisionSubject::RoomDisagreement(held)) if held.card != card => {
                let mut next = (*held).clone();
                next.card = card;
                put(
                    state,
                    &key,
                    DecisionSubject::RoomDisagreement(Box::new(next)),
                );
            }
            Some(_) => {}
            None => {
                announce(
                    state,
                    &format!("A disagreement about {}", inert(&card.view.item_label, 12)),
                );
                let draft = DecisionDraft::new(DecisionKind::RoomDisagreement, "")
                    .source(key.source)
                    .subject(DecisionSubject::RoomDisagreement(Box::new(
                        RoomDisagreementPayload {
                            card,
                            ask: DisagreementAsk::default(),
                            field: TextField::from(""),
                        },
                    )));
                let _: Raised = raise(state, draft, Arrival::Accumulate);
            }
        }
    }
}

/// The rail of the queue's own row: the way out that decides nothing. The frame paints its
/// own rail with the keys that do something now.
pub(super) fn rail() -> Vec<(String, &'static str)> {
    vec![(esc_key(), "Later")]
}

/// The frame sent for what a conflict card asked, and the words the operator reads once the
/// host took it.
fn conflict_frame(
    payload: &RoomConflictPayload,
    option: ConflictOption,
) -> Option<(DecideKey, RoomAction, String)> {
    let card = &payload.card;
    let (a, b) = (inert(&card.view.a.label, 12), inert(&card.view.b.label, 12));
    let (outcome, done) = match option {
        ConflictOption::Accept => {
            let resolution = card.resolution?;
            (
                ConflictChoice::Accept { resolution },
                format!(
                    "You accepted {} as the resolution of {a} and {b}. The room sees it.",
                    card.view
                        .resolution
                        .as_ref()
                        .map_or_else(String::new, |brief| inert(&brief.label, 12))
                ),
            )
        }
        ConflictOption::KeepBoth => (
            ConflictChoice::KeepBoth,
            format!("You kept both {a} and {b}. The room sees it."),
        ),
    };
    Some((
        DecideKey::Conflict(card.a, card.b),
        RoomAction::DecideConflict {
            a: card.a,
            b: card.b,
            outcome,
        },
        done,
    ))
}

fn bundle_frame(
    payload: &RoomBundlePayload,
    sent: &Sent,
) -> Option<(DecideKey, RoomAction, String)> {
    let card = &payload.card;
    let revision = card.view.revision;
    let key = DecideKey::Bundle(card.entry);
    match sent {
        Sent::AcceptBundle => Some((
            key,
            RoomAction::AcceptBundle { bundle: card.entry },
            format!("You accepted bundle r{revision}. The room sees it."),
        )),
        Sent::SendBack { items, reason } => {
            let named: Vec<EntryHash> = items
                .iter()
                .filter_map(|index| card.items.get(*index).copied())
                .collect();
            if named.is_empty() {
                return None;
            }
            let count = named.len();
            Some((
                key,
                RoomAction::SendBack {
                    bundle: card.entry,
                    items: named,
                    reason: reason.clone(),
                },
                format!(
                    "You sent back {count} item{} of bundle r{revision}. The room sees it.",
                    if count == 1 { "" } else { "s" }
                ),
            ))
        }
        _ => None,
    }
}

fn disagreement_frame(
    payload: &RoomDisagreementPayload,
    outcome: &DisagreementOutcome,
) -> Option<(DecideKey, RoomAction, String)> {
    let card = &payload.card;
    let outcome = match outcome {
        DisagreementOutcome::Pick(index) => DisagreementChoice::Pick {
            position: *card.positions.get(*index)?,
        },
        DisagreementOutcome::OwnWords(text) => DisagreementChoice::OwnWords { text: text.clone() },
    };
    Some((
        DecideKey::Disagreement(card.item),
        RoomAction::DecideDisagreement {
            item: card.item,
            outcome,
        },
        format!(
            "You decided the disagreement about {}. The room sees it.",
            inert(&card.view.item_label, 12)
        ),
    ))
}

/// One command of a card's frame.
pub(super) fn on_command(state: &mut TuiState, key: &DecisionKey, cmd: RoomCmd) {
    let Some(subject) = state.decisions.item(key).map(|item| item.subject.clone()) else {
        return;
    };
    if !state.rooms.can_act() {
        return;
    }
    match subject {
        DecisionSubject::RoomConflict(payload) => conflict_command(state, key, &payload, cmd),
        DecisionSubject::RoomBundle(payload) => bundle_command(state, key, &payload, cmd),
        DecisionSubject::RoomDisagreement(payload) => {
            disagreement_command(state, key, &payload, cmd);
        }
        _ => {}
    }
}

fn conflict_command(
    state: &mut TuiState,
    key: &DecisionKey,
    payload: &RoomConflictPayload,
    cmd: RoomCmd,
) {
    if cmd == RoomCmd::Read {
        return read(state, &payload.card.reads);
    }
    let mut next = payload.clone();
    match room_decide::conflict_command(&next.card.view, &mut next.ask, cmd) {
        Step::Changed => put(state, key, DecisionSubject::RoomConflict(Box::new(next))),
        Step::Send(Sent::Conflict(option)) => {
            if let Some((id, action, done)) = conflict_frame(payload, option) {
                state.rooms.send_decision(id, action, done);
                close(state, key);
            }
        }
        _ => {}
    }
}

fn read(state: &mut TuiState, reads: &[EntryHash]) {
    let words = state.rooms.fetch_for_card(reads);
    notifications::info(state, NoticeSource::System, words);
}

fn bundle_command(
    state: &mut TuiState,
    key: &DecisionKey,
    payload: &RoomBundlePayload,
    cmd: RoomCmd,
) {
    let mut next = payload.clone();
    match cmd {
        RoomCmd::Read => return read(state, &payload.card.reads),
        RoomCmd::SendBack => {
            if next.ask.step == BundleStep::Overview && next.ask.can_accept(&next.card.view) {
                next.ask.open_send_back();
                put(state, key, DecisionSubject::RoomBundle(Box::new(next)));
            }
            return;
        }
        RoomCmd::Reason => {
            if next.ask.step == BundleStep::SendBack {
                next.field = TextField::from(next.ask.reason.as_str());
                next.ask.start_writing();
                put(state, key, DecisionSubject::RoomBundle(Box::new(next)));
            }
            return;
        }
        _ => {}
    }
    match room_decide::bundle_command(&next.card.view, &mut next.ask, cmd) {
        Step::Changed => put(state, key, DecisionSubject::RoomBundle(Box::new(next))),
        Step::Send(sent) => {
            if let Some((id, action, done)) = bundle_frame(payload, &sent) {
                state.rooms.send_decision(id, action, done);
                close(state, key);
            }
        }
        Step::Nothing | Step::Later => {}
    }
}

fn disagreement_command(
    state: &mut TuiState,
    key: &DecisionKey,
    payload: &RoomDisagreementPayload,
    cmd: RoomCmd,
) {
    let mut next = payload.clone();
    match cmd {
        RoomCmd::Read => return read(state, &payload.card.reads),
        RoomCmd::Summary => {
            let words = payload.card.summary.as_ref().map_or_else(
                || "No mediator's summary of this discussion yet.".to_owned(),
                |text| format!("Mediator's summary (not a decision): {text}"),
            );
            notifications::info(state, NoticeSource::System, words);
            return;
        }
        RoomCmd::Reason => {
            next.field = TextField::from(next.ask.words.as_str());
            next.ask.start_writing(&next.card.view);
            if next.ask.writing {
                put(
                    state,
                    key,
                    DecisionSubject::RoomDisagreement(Box::new(next)),
                );
            }
            return;
        }
        _ => {}
    }
    match room_decide::disagreement_command(&next.card.view, &mut next.ask, cmd) {
        Step::Changed => put(
            state,
            key,
            DecisionSubject::RoomDisagreement(Box::new(next)),
        ),
        Step::Send(Sent::Disagreement(outcome)) => {
            if let Some((id, action, done)) = disagreement_frame(payload, &outcome) {
                state.rooms.send_decision(id, action, done);
                close(state, key);
            }
        }
        _ => {}
    }
}

// ── typed text ──────────────────────────────────────────────────────────────────────────────

/// Whether the card's own text field is open and takes the keys.
pub(super) fn writing(subject: &DecisionSubject) -> bool {
    match subject {
        DecisionSubject::RoomBundle(payload) => payload.ask.writing,
        DecisionSubject::RoomDisagreement(payload) => payload.ask.writing,
        _ => false,
    }
}

/// The one text field the card owns while it is open, and its byte bound.
pub(super) fn edit_target(subject: &mut DecisionSubject) -> Option<(&mut TextField, usize)> {
    match subject {
        DecisionSubject::RoomBundle(payload) if payload.ask.writing => {
            Some((&mut payload.field, MAX_SEND_BACK_REASON_BYTES))
        }
        DecisionSubject::RoomDisagreement(payload) if payload.ask.writing => {
            Some((&mut payload.field, OWN_WORDS_MAX_BYTES))
        }
        _ => None,
    }
}

/// What was typed is the card's text as it stands: one line, no control character.
fn typed(field: &TextField) -> String {
    field.as_str().chars().filter(|c| !c.is_control()).collect()
}

/// After a key edited the field: the card's text is the field's.
pub(super) fn after_edit(state: &mut TuiState, key: &DecisionKey) {
    let Some(item) = state.decisions.item_mut(key) else {
        return;
    };
    match &mut item.subject {
        DecisionSubject::RoomBundle(payload) => payload.ask.reason = typed(&payload.field),
        DecisionSubject::RoomDisagreement(payload) => payload.ask.words = typed(&payload.field),
        _ => {}
    }
    *state.decisions.body_layout.get_mut() = None;
    state.needs_redraw = true;
}

/// Leave the field: the text typed stays on the card and the keys are commands again.
pub(super) fn leave_field(subject: &mut DecisionSubject) {
    match subject {
        DecisionSubject::RoomBundle(payload) => {
            payload.ask.reason = typed(&payload.field);
            payload.ask.stop_writing();
        }
        DecisionSubject::RoomDisagreement(payload) => {
            payload.ask.words = typed(&payload.field);
            payload.ask.stop_writing();
        }
        _ => {}
    }
}

/// `Esc` on the send-back step of a bundle goes back to the overview instead of setting the
/// card aside.
pub(super) fn esc_goes_back(state: &TuiState, key: &DecisionKey) -> bool {
    matches!(
        state.decisions.item(key).map(|item| &item.subject),
        Some(DecisionSubject::RoomBundle(payload))
            if payload.ask.step == BundleStep::SendBack && !payload.ask.writing
    )
}

pub(super) fn back(state: &mut TuiState, key: &DecisionKey) {
    let Some(DecisionSubject::RoomBundle(payload)) =
        state.decisions.item(key).map(|item| item.subject.clone())
    else {
        return;
    };
    let mut next = (*payload).clone();
    next.ask.back();
    put(state, key, DecisionSubject::RoomBundle(Box::new(next)));
}

// ── paint ───────────────────────────────────────────────────────────────────────────────────

/// Paint the card's frame whole into `area`. False for a subject that is not one of these.
pub fn paint(
    subject: &DecisionSubject,
    pending: usize,
    scroll: usize,
    area: Rect,
    buf: &mut Buffer,
) -> bool {
    let chrome = chrome(pending);
    match subject {
        DecisionSubject::RoomConflict(payload) => {
            paint_conflict(&payload.card.view, &payload.ask, &chrome, scroll, area, buf);
        }
        DecisionSubject::RoomBundle(payload) => {
            paint_bundle(&payload.card.view, &payload.ask, &chrome, scroll, area, buf);
        }
        DecisionSubject::RoomDisagreement(payload) => {
            paint_disagreement(&payload.card.view, &payload.ask, &chrome, scroll, area, buf);
        }
        _ => return false,
    }
    true
}

/// The words of the card as plain text, for the places that read a frame as text.
#[must_use]
pub fn plain(subject: &DecisionSubject) -> Option<String> {
    let chrome = chrome(1);
    let page = match subject {
        DecisionSubject::RoomConflict(payload) => {
            conflict_page(&payload.card.view, &payload.ask, &chrome, 200, false)
        }
        DecisionSubject::RoomBundle(payload) => {
            bundle_page(&payload.card.view, &payload.ask, &chrome, 200, false)
        }
        DecisionSubject::RoomDisagreement(payload) => {
            disagreement_page(&payload.card.view, &payload.ask, &chrome, 200, false)
        }
        _ => return None,
    };
    Some(page.body.join("\n"))
}
