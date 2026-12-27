//! The server's dialogs offered to a control link that holds the dialogs option (Story 26.4,
//! slice S4; ADR-26-4-01 §6; EXPERIENCE.md S-QUEUE · Server permission).
//!
//! One item per offer, keyed by the request and the offer the issuer named. An ordinary tool
//! call is a [`DecisionKind::ServerPermission`]: its card shows the exact call, privately, and
//! offers allow once, deny and Later, nothing more (no always, no session). An ordinary
//! question with offered answers is a [`DecisionKind::ServerQuestion`]: the card lists the
//! offered answers and the key chooses one of them by the id the server gave it.
//!
//! Nothing here decides anything. A key hands the answer to the reader
//! ([`SessionReader::queue_decide`](crate::adapters::tui::session_reader::SessionReader::queue_decide)),
//! which refuses it unless the link is live and holds the option, and the host sends the frame
//! the issuer judges again at its effect. An answer that is on the wire is not an outcome: the
//! card says `sent`, takes no second answer, and stays until the issuer closes the offer
//! (decided anywhere, expired, or the grant ended), when it is withdrawn like every queued
//! decision whose source settled elsewhere.
//!
//! The words of the card are the issuer's projection of the dialog, drawn without the
//! terminal controls and bidirectional marks it could carry, and never written to a notice, a
//! log or the item's detail (which the list and the copy command read).

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

pub use super::room_fallback::DecisionOrigin;
use super::{
    Arrival, DecisionDraft, DecisionKey, DecisionKind, DecisionSubject, NO_LONGER_PENDING, Raised,
    StaleCopy, raise, withdraw_key,
};
use crate::adapters::daemon::protocol::{GuestDecisionRef, ReaderOffer};
use crate::adapters::share::{Decision, OfferChoice, OfferKind};
use crate::adapters::tui::keymap::table_card::CardCmd;
use crate::adapters::tui::keymap::table_overlay::OverlayCmd;
use crate::adapters::tui::keymap::{self, Context};
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::room_door::{inert, wrap};
use crate::adapters::tui::state::TuiState;
use crate::adapters::tui::text_geometry as geom;
use crate::domain::services::peer_text::sanitize_tool_text_block;

/// Longest label of an offered answer the card draws.
const LABEL_CHARS: usize = 120;

/// What was written for an offer: the card waits for the issuer to close it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sent {
    AllowOnce,
    Deny,
    /// The label of the answer chosen.
    Choice(String),
}

/// What the item remembers beside its summary: exactly which offer, what it asks, and whether
/// an answer is already on its way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerOfferPayload {
    pub decision: GuestDecisionRef,
    pub kind: OfferKind,
    /// The exact call, or the question, as the issuer sent it, made safe to draw.
    pub call: String,
    pub choices: Vec<OfferChoice>,
    pub selected: usize,
    pub sent: Option<Sent>,
    /// Why the issuer did not confirm the answer, when it said so and the card is still open:
    /// the decision may not have been made.
    pub unconfirmed: Option<String>,
    /// What the issuer said became of the answer, when it said the answer was acted on: the
    /// card then reads this, not "no longer pending", once the host closes the dialog.
    pub decided: Option<&'static str>,
    /// Where an answer goes: a control link's reader, or the room's fallback.
    pub origin: DecisionOrigin,
}

/// What a key asks of an offer, whichever registry row named it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    AllowOnce,
    Deny,
    Up,
    Down,
    Choose,
}

fn kind_of(kind: OfferKind) -> DecisionKind {
    match kind {
        OfferKind::Tool => DecisionKind::ServerPermission,
        OfferKind::Question => DecisionKind::ServerQuestion,
    }
}

/// The identity of one offer. The request and offer ids are the issuer's own text, so the
/// request is length-prefixed: two different pairs can never spell one identity.
fn source_of(decision: &GuestDecisionRef) -> String {
    format!(
        "share-offer:{}#{}:{}",
        decision.request_id.len(),
        decision.request_id,
        decision.offer_id
    )
}

fn key_of(decision: &GuestDecisionRef, kind: OfferKind) -> DecisionKey {
    DecisionKey {
        kind: kind_of(kind),
        source: source_of(decision),
        conversation_id: None,
    }
}

/// Every live offer, oldest first. An offer whose frame was open when the host closed it is
/// stale and waits only for Close: it is neither waiting nor ours to withdraw again.
fn queued(state: &TuiState) -> Vec<(DecisionKey, ServerOfferPayload)> {
    state
        .decisions
        .items()
        .filter(|item| !item.is_stale())
        .filter_map(|item| match &item.subject {
            // A room fallback card is the room's, not a control link's: the link's reader
            // never counts, withdraws or marks it.
            DecisionSubject::ServerOffer(payload)
                if payload.origin == DecisionOrigin::ControlLink =>
            {
                Some((item.key(), (**payload).clone()))
            }
            _ => None,
        })
        .collect()
}

/// How many offers wait for an answer on this client.
#[must_use]
pub fn waiting(state: &TuiState) -> usize {
    queued(state)
        .iter()
        .filter(|(_, payload)| payload.sent.is_none())
        .count()
}

/// Queue the card of `offer`. An arrival is counted, never focused; an offer that is already
/// queued is left as it is, so a repeat cannot reopen a card that was answered.
pub fn show(state: &mut TuiState, offer: &ReaderOffer) -> Option<Raised> {
    let key = key_of(&offer.decision, offer.kind);
    if state.decisions.contains_key(&key) {
        return None;
    }
    let call = sanitize_tool_text_block(offer.text.expose()).into_owned();
    let summary = match offer.kind {
        OfferKind::Tool => "The host's agent waits for a permission",
        OfferKind::Question => "The host's agent asks a question",
    };
    let payload = ServerOfferPayload {
        decision: offer.decision.clone(),
        kind: offer.kind,
        call,
        choices: offer.choices.clone(),
        selected: 0,
        sent: None,
        unconfirmed: None,
        decided: None,
        origin: DecisionOrigin::ControlLink,
    };
    let draft = DecisionDraft::new(kind_of(offer.kind), String::new())
        .source(source_of(&offer.decision))
        .summary(summary)
        .subject(DecisionSubject::ServerOffer(Box::new(payload)));
    Some(raise(state, draft, Arrival::Accumulate))
}

/// The issuer closed one offer (decided anywhere, expired, or the grant lost it). The card reads
/// what the issuer said of this holder's own answer if it said anything, else that the decision
/// is no longer pending.
pub fn withdraw(state: &mut TuiState, decision: &GuestDecisionRef) {
    for kind in [OfferKind::Tool, OfferKind::Question] {
        let key = key_of(decision, kind);
        let copy = match state.decisions.item(&key).map(|item| &item.subject) {
            Some(DecisionSubject::ServerOffer(payload)) => {
                payload.decided.map_or(NO_LONGER_PENDING, StaleCopy)
            }
            _ => NO_LONGER_PENDING,
        };
        withdraw_key(state, &key, copy);
    }
}

/// The issuer acted on this holder's answer: the card remembers the words, which it shows now
/// and keeps when the issuer's close turns it stale.
pub fn decided(state: &mut TuiState, decision: &GuestDecisionRef, outcome: &Decision) {
    for kind in [OfferKind::Tool, OfferKind::Question] {
        if let Some(DecisionSubject::ServerOffer(held)) = state
            .decisions
            .item_mut(&key_of(decision, kind))
            .map(|item| &mut item.subject)
        {
            held.decided = Some(decided_words(outcome));
        }
    }
    state.needs_redraw = true;
}

/// Every offer is over: the reader closed, ended, or left the state in which an answer could
/// be taken.
pub fn withdraw_all(state: &mut TuiState) {
    for (key, _) in queued(state) {
        withdraw_key(state, &key, NO_LONGER_PENDING);
    }
}

/// The issuer did not confirm an answer (it refused, or said nothing): every card that has an
/// answer on the wire says so, and none is closed here: only the issuer's `OfferClosed` does.
pub fn not_confirmed(state: &mut TuiState, reason: &str) {
    let reason = inert(reason, 200);
    for (key, payload) in queued(state) {
        if payload.sent.is_none() {
            continue;
        }
        if let Some(DecisionSubject::ServerOffer(held)) =
            state.decisions.item_mut(&key).map(|item| &mut item.subject)
        {
            held.unconfirmed = Some(reason.clone());
        }
    }
    state.needs_redraw = true;
}

/// The words of the toast for an answer the issuer acted on.
#[must_use]
pub fn decided_words(outcome: &Decision) -> &'static str {
    match outcome {
        Decision::AllowOnce => "You allowed it once (control link).",
        Decision::Deny => "You denied it (control link).",
        Decision::Choose(_) => "You answered the question (control link).",
    }
}

/// Bring the oldest unanswered offer in front. False when none waits.
pub fn open_first(state: &mut TuiState) -> bool {
    let Some((key, _)) = queued(state)
        .into_iter()
        .find(|(_, payload)| payload.sent.is_none())
    else {
        return false;
    };
    focus(state, key);
    true
}

/// Bring the one offer `decision` names in front, and no other. False when that offer is not
/// queued or already has an answer on the wire: the card of another offer is never opened in
/// its place.
pub fn open_exact(state: &mut TuiState, decision: &GuestDecisionRef) -> bool {
    let Some((key, _)) = queued(state)
        .into_iter()
        .find(|(_, payload)| payload.sent.is_none() && payload.decision == *decision)
    else {
        return false;
    };
    focus(state, key);
    true
}

fn focus(state: &mut TuiState, key: DecisionKey) {
    if let Some(item) = state.decisions.item_mut(&key) {
        item.deferred = false;
    }
    crate::adapters::tui::presentation::reducer::focus_decision(state, key);
    state.needs_redraw = true;
}

/// One key on an offer's card. A key the card's kind does not offer, or any key once an answer
/// is on the wire, changes nothing.
pub(super) fn on_input(
    state: &mut TuiState,
    key: &DecisionKey,
    payload: &ServerOfferPayload,
    input: Input,
) {
    if payload.sent.is_some() {
        return;
    }
    if matches!(payload.origin, DecisionOrigin::RoomFallback(_)) {
        match input {
            Input::AllowOnce => super::room_fallback::on_input(state, key, payload, true),
            Input::Deny => super::room_fallback::on_input(state, key, payload, false),
            _ => {}
        }
        return;
    }
    let (outcome, sent) = match (payload.kind, input) {
        (OfferKind::Tool, Input::AllowOnce) => (Decision::AllowOnce, Sent::AllowOnce),
        (OfferKind::Tool, Input::Deny) => (Decision::Deny, Sent::Deny),
        (OfferKind::Question, Input::Up | Input::Down) => {
            let last = payload.choices.len().saturating_sub(1);
            let selected = match input {
                Input::Up => payload.selected.saturating_sub(1),
                _ => (payload.selected + 1).min(last),
            };
            if let Some(DecisionSubject::ServerOffer(held)) =
                state.decisions.item_mut(key).map(|item| &mut item.subject)
            {
                held.selected = selected;
            }
            state.needs_redraw = true;
            return;
        }
        (OfferKind::Question, Input::Choose) => {
            let Some(choice) = payload.choices.get(payload.selected) else {
                return;
            };
            (
                Decision::Choose(choice.id.clone()),
                Sent::Choice(inert(&choice.label, LABEL_CHARS)),
            )
        }
        _ => return,
    };
    match state
        .share_reader
        .queue_decide(payload.decision.clone(), outcome)
    {
        Ok(()) => {
            if let Some(DecisionSubject::ServerOffer(held)) =
                state.decisions.item_mut(key).map(|item| &mut item.subject)
            {
                held.sent = Some(sent);
            }
        }
        Err(why) => notifications::warning(state, NoticeSource::Peer, why),
    }
    state.needs_redraw = true;
}

fn esc() -> String {
    keymap::render::rail(Context::Decision, OverlayCmd::PaneEsc)
}

/// The rail of an offer's card: the keys that do something now.
pub(super) fn rail(payload: &ServerOfferPayload) -> Vec<(String, &'static str)> {
    if let DecisionOrigin::RoomFallback(card) = &payload.origin {
        let confirm = |command: CardCmd| keymap::render::rail(Context::DecisionConfirm, command);
        return super::room_fallback::rail(
            payload,
            card,
            esc(),
            confirm(CardCmd::Yes),
            confirm(CardCmd::No),
        );
    }
    if payload.sent.is_some() {
        return vec![(esc(), "Later")];
    }
    match payload.kind {
        OfferKind::Tool => {
            let confirm =
                |command: CardCmd| keymap::render::rail(Context::DecisionConfirm, command);
            vec![
                (confirm(CardCmd::Yes), "Allow once"),
                (confirm(CardCmd::No), "Deny"),
                (esc(), "Later"),
            ]
        }
        OfferKind::Question => vec![
            (
                keymap::render::rail(Context::ServerQuestion, CardCmd::Confirm),
                "Choose",
            ),
            (
                format!(
                    "[{}]",
                    keymap::render::rail_pair(Context::ServerQuestion, CardCmd::Up, CardCmd::Down)
                ),
                "Select",
            ),
            (esc(), "Later"),
        ],
    }
}

/// The rail a kind paints before its item is known: the tool card's.
pub(super) fn kind_rail(kind: DecisionKind) -> Vec<(String, &'static str)> {
    let probe = ServerOfferPayload {
        decision: GuestDecisionRef {
            request_id: String::new(),
            offer_id: String::new(),
        },
        kind: if kind == DecisionKind::ServerQuestion {
            OfferKind::Question
        } else {
            OfferKind::Tool
        },
        call: String::new(),
        choices: Vec::new(),
        selected: 0,
        sent: None,
        unconfirmed: None,
        decided: None,
        origin: DecisionOrigin::ControlLink,
    };
    rail(&probe)
}

/// What a copy of the card puts on the clipboard: the exact call or the question.
#[must_use]
pub fn copy_text(payload: &ServerOfferPayload) -> String {
    payload.call.clone()
}

pub(super) fn plain(text: String) -> Line<'static> {
    Line::from(Span::raw(text))
}

pub(super) fn rows(text: &str, width: usize) -> Vec<Line<'static>> {
    wrap(text, width).into_iter().map(plain).collect()
}

/// The exact text, line by line, cut at the row edge and never reflowed.
pub(super) fn exact(call: &str, width: usize) -> Vec<Line<'static>> {
    call.split('\n')
        .flat_map(|line| {
            if line.is_empty() {
                vec![""]
            } else {
                geom::wrap_hard(line, width.max(8))
            }
        })
        .map(|row| plain(row.to_owned()))
        .collect()
}

/// The card's body.
#[must_use]
pub(crate) fn lines(payload: &ServerOfferPayload, width: usize) -> Vec<Line<'static>> {
    if let DecisionOrigin::RoomFallback(card) = &payload.origin {
        return super::room_fallback::lines(payload, card, width);
    }
    let mut out = Vec::new();
    // What happened to the holder's own answer comes first: it must stay in view however long
    // the call below is.
    if let Some(words) = payload.decided {
        out.extend(rows(words, width));
        out.push(plain(String::new()));
    } else if let Some(sent) = &payload.sent {
        let what = match sent {
            Sent::AllowOnce => "allow once".to_owned(),
            Sent::Deny => "deny".to_owned(),
            Sent::Choice(label) => label.clone(),
        };
        out.extend(rows(
            &format!(
                "Answer sent: {what}. This is not the outcome: the card closes when the host says the dialog is over."
            ),
            width,
        ));
        if let Some(reason) = &payload.unconfirmed {
            out.extend(rows(
                &format!("Not confirmed: {reason} The decision may not have been made."),
                width,
            ));
        }
        out.push(plain(String::new()));
    }
    match payload.kind {
        OfferKind::Tool => {
            out.extend(rows(
                "The host's agent waits to run this exact call:",
                width,
            ));
            out.push(plain(String::new()));
            out.extend(exact(&payload.call, width));
            out.push(plain(String::new()));
            out.extend(rows(
                "Allow once lets it run this one call. Deny refuses it. Nothing is remembered: the next call asks again.",
                width,
            ));
        }
        OfferKind::Question => {
            out.extend(rows("The host's agent asks:", width));
            out.push(plain(String::new()));
            out.extend(exact(&payload.call, width));
            out.push(plain(String::new()));
            for (index, choice) in payload.choices.iter().enumerate() {
                let marker = if index == payload.selected && payload.sent.is_none() {
                    "> "
                } else {
                    "  "
                };
                let text = format!(
                    "{marker}{}. {}",
                    index + 1,
                    inert(&choice.label, LABEL_CHARS)
                );
                let style = if index == payload.selected && payload.sent.is_none() {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                out.push(Line::from(Span::styled(text, style)));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::daemon::protocol::{
        ClientFrame, DaemonFrame, ReaderEvent, ReaderState, ShareAction,
    };
    use crate::adapters::share::{PrivateText, Role};

    fn feed(state: &mut TuiState, event: ReaderEvent) {
        state
            .share_reader
            .apply(&DaemonFrame::ShareReader { event });
    }

    /// A reader of a control link, live, with or without the dialogs option.
    fn reader(dialogs: bool) -> TuiState {
        let mut state = TuiState::new(80, 24);
        feed(
            &mut state,
            ReaderEvent::State(ReaderState::Connecting { waited_ms: 0 }),
        );
        feed(
            &mut state,
            ReaderEvent::Granted {
                role: Role::Control,
                dialogs,
            },
        );
        feed(&mut state, ReaderEvent::State(ReaderState::Live));
        state
    }

    fn decision(request: &str) -> GuestDecisionRef {
        GuestDecisionRef {
            request_id: request.to_owned(),
            offer_id: "o1".to_owned(),
        }
    }

    fn tool(request: &str, text: &str) -> ReaderOffer {
        ReaderOffer {
            decision: decision(request),
            kind: OfferKind::Tool,
            text: PrivateText::new(text),
            choices: Vec::new(),
        }
    }

    fn question(request: &str) -> ReaderOffer {
        ReaderOffer {
            decision: decision(request),
            kind: OfferKind::Question,
            text: PrivateText::new("Which branch?"),
            choices: ["main", "dev", "release"]
                .iter()
                .map(|label| OfferChoice {
                    id: format!("id-{label}"),
                    label: (*label).to_owned(),
                })
                .collect(),
        }
    }

    fn payload_of(state: &TuiState, offer: &ReaderOffer) -> (DecisionKey, ServerOfferPayload) {
        let key = key_of(&offer.decision, offer.kind);
        match &state.decisions.item(&key).expect("queued").subject {
            DecisionSubject::ServerOffer(payload) => (key, (**payload).clone()),
            other => panic!("not an offer: {other:?}"),
        }
    }

    fn acts(state: &mut TuiState) -> Vec<ShareAction> {
        state
            .share_reader
            .take_outbox()
            .into_iter()
            .map(|frame| match frame {
                ClientFrame::ShareAct { action } => action,
                other => panic!("not a share act: {other:?}"),
            })
            .collect()
    }

    fn text_of(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn an_offer_is_queued_counted_and_carries_its_call_nowhere_a_list_or_copy_reads() {
        let mut state = reader(true);
        let offer = tool("r1", "rm -rf build\n  --force");
        assert!(show(&mut state, &offer).is_some());
        assert_eq!(state.decisions.count(DecisionKind::ServerPermission), 1);
        assert_eq!(waiting(&state), 1);
        let item = state
            .decisions
            .item(&key_of(&offer.decision, offer.kind))
            .unwrap();
        assert!(
            item.detail.is_empty(),
            "the exact call is not the item's detail"
        );
        assert!(!item.summary.contains("rm -rf"));
        // The exact call keeps its own whitespace, apart from controls.
        let (_, payload) = payload_of(&state, &offer);
        assert_eq!(payload.call, "rm -rf build\n  --force");
        let mut dirty = tool("r2", "echo \u{1b}[2J hi");
        dirty.text = PrivateText::new("echo \u{1b}[2J hi");
        show(&mut state, &dirty);
        let (_, payload) = payload_of(&state, &dirty);
        assert!(!payload.call.contains('\u{1b}'));
    }

    #[test]
    fn allow_once_and_deny_queue_one_decide_and_a_second_key_sends_nothing() {
        for (input, expected) in [
            (Input::AllowOnce, Decision::AllowOnce),
            (Input::Deny, Decision::Deny),
        ] {
            let mut state = reader(true);
            let offer = tool("r1", "ls");
            show(&mut state, &offer);
            let (key, payload) = payload_of(&state, &offer);
            on_input(&mut state, &key, &payload, input);
            assert!(matches!(
                acts(&mut state).as_slice(),
                [ShareAction::Decide { decision, outcome }] if *decision == offer.decision && *outcome == expected
            ));
            let (_, sent) = payload_of(&state, &offer);
            assert!(sent.sent.is_some());
            // The card is answered once, whatever is pressed next.
            on_input(&mut state, &key, &sent, Input::AllowOnce);
            on_input(&mut state, &key, &sent, Input::Deny);
            assert!(acts(&mut state).is_empty());
            assert_eq!(waiting(&state), 0, "an answered card no longer waits");
            assert_eq!(state.decisions.count(DecisionKind::ServerPermission), 1);
        }
    }

    #[test]
    fn a_question_chooses_by_the_servers_own_id_and_clamps_its_selection() {
        let mut state = reader(true);
        let offer = question("q1");
        show(&mut state, &offer);
        let (key, payload) = payload_of(&state, &offer);
        // A tool key on a question, and a question key on a tool, do nothing.
        on_input(&mut state, &key, &payload, Input::AllowOnce);
        on_input(&mut state, &key, &payload, Input::Deny);
        assert!(acts(&mut state).is_empty());
        for _ in 0..5 {
            let (_, now) = payload_of(&state, &offer);
            on_input(&mut state, &key, &now, Input::Down);
        }
        assert_eq!(payload_of(&state, &offer).1.selected, 2);
        for _ in 0..5 {
            let (_, now) = payload_of(&state, &offer);
            on_input(&mut state, &key, &now, Input::Up);
        }
        assert_eq!(payload_of(&state, &offer).1.selected, 0);
        let (_, now) = payload_of(&state, &offer);
        on_input(&mut state, &key, &now, Input::Down);
        let (_, now) = payload_of(&state, &offer);
        on_input(&mut state, &key, &now, Input::Choose);
        assert!(matches!(
            acts(&mut state).as_slice(),
            [ShareAction::Decide { outcome: Decision::Choose(id), .. }] if id == "id-dev"
        ));
        let toolish = tool("t1", "ls");
        show(&mut state, &toolish);
        let (tool_key, tool_payload) = payload_of(&state, &toolish);
        on_input(&mut state, &tool_key, &tool_payload, Input::Choose);
        assert!(acts(&mut state).is_empty());
    }

    #[test]
    fn an_answer_is_refused_where_the_link_cannot_take_it_and_nothing_is_marked_sent() {
        // No dialogs option.
        let mut state = reader(false);
        let offer = tool("r1", "ls");
        show(&mut state, &offer);
        let (key, payload) = payload_of(&state, &offer);
        on_input(&mut state, &key, &payload, Input::AllowOnce);
        assert!(acts(&mut state).is_empty());
        assert!(payload_of(&state, &offer).1.sent.is_none());
        assert!(
            state
                .notifications
                .records()
                .any(|r| r.message.contains("does not allow answering"))
        );
        // A link that broke after the card was raised: the fence is read at the effect.
        let mut state = reader(true);
        show(&mut state, &offer);
        feed(&mut state, ReaderEvent::State(ReaderState::Disconnected));
        let (key, payload) = payload_of(&state, &offer);
        on_input(&mut state, &key, &payload, Input::AllowOnce);
        assert!(acts(&mut state).is_empty());
        assert!(payload_of(&state, &offer).1.sent.is_none());
        assert!(
            state
                .notifications
                .records()
                .any(|r| r.message.contains("not live now"))
        );
    }

    #[test]
    fn a_repeated_offer_does_not_reopen_an_answered_card_and_a_close_withdraws_it() {
        let mut state = reader(true);
        let offer = tool("r1", "ls");
        show(&mut state, &offer);
        let (key, payload) = payload_of(&state, &offer);
        on_input(&mut state, &key, &payload, Input::Deny);
        assert!(show(&mut state, &offer).is_none());
        assert!(payload_of(&state, &offer).1.sent.is_some());
        withdraw(&mut state, &offer.decision);
        assert_eq!(state.decisions.count(DecisionKind::ServerPermission), 0);
        // Two offers of one request but different offers are two cards; ids that only look
        // alike across the separator are never one.
        let a = GuestDecisionRef {
            request_id: "a#1:b".to_owned(),
            offer_id: "c".to_owned(),
        };
        let b = GuestDecisionRef {
            request_id: "a".to_owned(),
            offer_id: "1:b#1:c".to_owned(),
        };
        assert_ne!(source_of(&a), source_of(&b));
    }

    #[test]
    fn withdraw_all_drops_every_offer_and_the_queue_opens_the_oldest_unanswered() {
        let mut state = reader(true);
        let first = tool("r1", "ls");
        let second = tool("r2", "pwd");
        show(&mut state, &first);
        show(&mut state, &second);
        let (key, payload) = payload_of(&state, &first);
        on_input(&mut state, &key, &payload, Input::AllowOnce);
        assert_eq!(waiting(&state), 1);
        assert!(open_first(&mut state));
        assert_eq!(
            crate::adapters::tui::decision_queue::focused_key(&state),
            Some(key_of(&second.decision, second.kind)),
            "the answered card is not the one to open"
        );
        withdraw_all(&mut state);
        assert_eq!(waiting(&state), 0);
        assert!(!open_first(&mut state));
    }

    #[test]
    fn story26_5_the_exact_offer_opens_not_the_oldest_and_a_gone_offer_opens_nothing() {
        let mut state = reader(true);
        let first = tool("r1", "ls");
        let second = tool("r2", "pwd");
        show(&mut state, &first);
        show(&mut state, &second);
        assert!(open_exact(&mut state, &second.decision));
        assert_eq!(
            crate::adapters::tui::decision_queue::focused_key(&state),
            Some(key_of(&second.decision, second.kind)),
            "the offer the target names, not the oldest"
        );
        withdraw(&mut state, &second.decision);
        assert!(
            !open_exact(&mut state, &second.decision),
            "a withdrawn offer opens nothing"
        );
        let (key, payload) = payload_of(&state, &first);
        on_input(&mut state, &key, &payload, Input::Deny);
        assert!(
            !open_exact(&mut state, &first.decision),
            "an answered offer takes no second answer"
        );
    }

    #[test]
    fn the_tool_card_is_exactly_this_at_both_widths() {
        let mut state = reader(true);
        let offer = tool("r1", "git push --force origin main");
        show(&mut state, &offer);
        let (_, payload) = payload_of(&state, &offer);
        assert_eq!(
            text_of(&lines(&payload, 78)),
            [
                "The host's agent waits to run this exact call:",
                "",
                "git push --force origin main",
                "",
                "Allow once lets it run this one call. Deny refuses it. Nothing is remembered:",
                "the next call asks again.",
            ]
            .map(str::to_owned)
        );
        let narrow = text_of(&lines(&payload, 38));
        assert!(
            narrow.iter().all(|row| geom::cells(row) <= 38),
            "{narrow:?}"
        );
        assert_eq!(narrow[3], "git push --force origin main");
        let rail: Vec<String> = rail(&payload)
            .into_iter()
            .map(|(key, label)| format!("{key} {label}"))
            .collect();
        assert_eq!(rail, ["[y] Allow once", "[n] Deny", "[Esc] Later"]);
    }

    #[test]
    fn the_question_card_marks_the_selection_and_says_sent_is_not_the_outcome() {
        let mut state = reader(true);
        let offer = question("q1");
        show(&mut state, &offer);
        let (key, payload) = payload_of(&state, &offer);
        on_input(&mut state, &key, &payload, Input::Down);
        let (_, payload) = payload_of(&state, &offer);
        let shown = text_of(&lines(&payload, 60));
        assert_eq!(shown[0], "The host's agent asks:");
        assert_eq!(shown[2], "Which branch?");
        assert_eq!(shown[4..7], ["  1. main", "> 2. dev", "  3. release"]);
        let rail: Vec<String> = super::rail(&payload)
            .into_iter()
            .map(|(key, label)| format!("{key} {label}"))
            .collect();
        assert_eq!(rail, ["[Enter] Choose", "[Up/Down] Select", "[Esc] Later"]);
        on_input(&mut state, &key, &payload, Input::Choose);
        let (_, sent) = payload_of(&state, &offer);
        let after = text_of(&lines(&sent, 60)).join(" ");
        assert!(after.contains("Answer sent: dev."), "{after}");
        assert!(after.contains("This is not the outcome"), "{after}");
        assert!(
            !text_of(&lines(&sent, 60))
                .iter()
                .any(|row| row.starts_with("> "))
        );
        assert_eq!(super::rail(&sent).len(), 1);
    }

    #[test]
    fn an_unconfirmed_answer_says_so_on_the_card_and_the_card_stays_until_the_host_closes_it() {
        let mut state = reader(true);
        let offer = tool("r1", "ls");
        let other = tool("r2", "pwd");
        show(&mut state, &offer);
        show(&mut state, &other);
        let (key, payload) = payload_of(&state, &offer);
        on_input(&mut state, &key, &payload, Input::AllowOnce);
        not_confirmed(&mut state, "The host did not answer.");
        let (_, sent) = payload_of(&state, &offer);
        let shown = text_of(&lines(&sent, 78)).join(" ");
        assert!(
            shown.contains(
                "Not confirmed: The host did not answer. The decision may not have been made."
            ),
            "{shown}"
        );
        // A card with no answer on the wire is not blamed, and nothing was closed.
        assert!(payload_of(&state, &other).1.unconfirmed.is_none());
        assert_eq!(state.decisions.count(DecisionKind::ServerPermission), 2);
        // Nothing may be answered twice because the answer was not confirmed.
        on_input(&mut state, &key, &sent, Input::Deny);
        assert!(acts(&mut state).len() == 1);
    }

    #[test]
    fn the_toast_words_name_the_act_and_never_the_text_of_the_dialog() {
        assert_eq!(
            decided_words(&Decision::AllowOnce),
            "You allowed it once (control link)."
        );
        assert!(decided_words(&Decision::Choose("id-secret".to_owned())).contains("answered"));
        assert!(!decided_words(&Decision::Choose("id-secret".to_owned())).contains("secret"));
    }

    fn stale_copy(state: &TuiState, offer: &ReaderOffer) -> Option<&'static str> {
        match state
            .decisions
            .item(&key_of(&offer.decision, offer.kind))?
            .validity
        {
            super::super::Validity::Stale(copy) => Some(copy.0),
            super::super::Validity::Live => None,
        }
    }

    #[test]
    fn a_card_closed_after_the_issuers_decided_reads_what_ran_and_without_it_no_longer_pending() {
        // Decided, then the host's close: the writer reads what their own answer did.
        let mut state = reader(true);
        let offer = tool("r1", "ls");
        show(&mut state, &offer);
        let (key, payload) = payload_of(&state, &offer);
        on_input(&mut state, &key, &payload, Input::AllowOnce);
        assert!(open_first_any(&mut state, &key));
        decided(&mut state, &offer.decision, &Decision::AllowOnce);
        let (_, now) = payload_of(&state, &offer);
        assert!(
            text_of(&lines(&now, 78))
                .join(" ")
                .contains("You allowed it once (control link).")
        );
        withdraw(&mut state, &offer.decision);
        assert_eq!(
            stale_copy(&state, &offer),
            Some("You allowed it once (control link).")
        );

        // A close with no decided before it: decided elsewhere or withdrawn.
        let mut state = reader(true);
        let offer = tool("r2", "ls");
        show(&mut state, &offer);
        let (key, _) = payload_of(&state, &offer);
        assert!(open_first_any(&mut state, &key));
        withdraw(&mut state, &offer.decision);
        assert_eq!(
            stale_copy(&state, &offer),
            Some("This decision is no longer pending.")
        );

        // The question names its own words.
        let mut state = reader(true);
        let offer = question("q1");
        show(&mut state, &offer);
        let (key, _) = payload_of(&state, &offer);
        assert!(open_first_any(&mut state, &key));
        decided(
            &mut state,
            &offer.decision,
            &Decision::Choose("id-dev".to_owned()),
        );
        withdraw(&mut state, &offer.decision);
        assert_eq!(
            stale_copy(&state, &offer),
            Some("You answered the question (control link).")
        );
        // A decided for a card that is not queued does nothing.
        decided(&mut state, &decision("nobody"), &Decision::Deny);
    }

    /// Focus `key` whatever its answer state, so a close turns it stale rather than removing it.
    fn open_first_any(state: &mut TuiState, key: &DecisionKey) -> bool {
        if let Some(item) = state.decisions.item_mut(key) {
            item.deferred = false;
        }
        crate::adapters::tui::presentation::reducer::focus_decision(state, key.clone());
        crate::adapters::tui::decision_queue::focused_key(state).as_ref() == Some(key)
    }
}
