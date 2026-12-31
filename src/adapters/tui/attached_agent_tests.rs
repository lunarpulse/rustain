//! Story 26.5 (protocol 30): the attached host's agent page and instruction editor, driven the
//! way the attach front door drives them (`presentation::route` as `Host::Attached`), with the
//! daemon's answers fed in as frames. What leaves the host is only what its outbox holds.

use super::*;
use crate::adapters::daemon::protocol::{RosterDetail, RosterOutcome, RosterRequest};
use crate::adapters::tui::agent_window;
use crate::adapters::tui::keymap::{Host, Key};
use crate::adapters::tui::notification_log::LogFacts;
use crate::adapters::tui::presentation::route::{self, RouteEffect};
use crate::adapters::tui::roster_client::{self, fixtures};
use crate::domain::models::roster::{RosterGroup, RosterKey, RosterTally, RosterView, TargetRef};

fn child_row(agent: &AgentId, label: &str, status: &str) -> RosterRow {
    let mut row = fixtures::row(
        RosterKey::Local {
            agent_id: agent.clone(),
        },
        label,
        false,
        RosterGroup::Working,
    );
    row.status = status.to_owned();
    row.open = Some(TargetRef::Child {
        agent_id: agent.clone(),
        attempt: None,
    });
    row
}

fn view(seq: u64, rows: Vec<RosterRow>) -> RosterView {
    RosterView {
        epoch: 1,
        seq,
        rows: Some(rows),
        targets: Some(Vec::new()),
        tally: RosterTally::default(),
        omitted: 0,
    }
}

fn press(state: &mut TuiState, key: Key) -> Option<RouteEffect> {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    let (code, mods) = match key {
        Key::Char(c) => (KeyCode::Char(c), KeyModifiers::NONE),
        Key::Ctrl(c) => (KeyCode::Char(c), KeyModifiers::CONTROL),
        Key::Enter => (KeyCode::Enter, KeyModifiers::NONE),
        Key::Esc => (KeyCode::Esc, KeyModifiers::NONE),
        other => panic!("not needed here: {other:?}"),
    };
    let raw = Event::Key(KeyEvent::new(code, mods));
    let mouse = crate::domain::models::MouseConfig::default();
    let event = crate::adapters::tui::app::convert_crossterm_event(&raw, &mouse).unwrap();
    route::route(state, &event, Host::Attached, &LogFacts::default())
}

fn screen(state: &TuiState) -> String {
    let backend = ratatui::backend::TestBackend::new(80, 24);
    let mut term = ratatui::Terminal::new(backend).unwrap();
    term.draw(|frame| {
        let area = frame.area();
        crate::adapters::tui::widgets::agent_window::render(frame, area, state, "Agent", true);
    })
    .unwrap();
    let buffer = term.backend().buffer();
    let mut out = String::new();
    for y in 0..24 {
        for x in 0..80 {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

/// An attached host with one working child, its page opened the way the daemon's answer opens it.
fn opened(label: &str) -> (TuiState, AgentId) {
    let mut state = TuiState::new(80, 24);
    state.roster.set_attached();
    let agent = AgentId::new();
    roster_client::apply_view(
        &mut state,
        view(1, vec![child_row(&agent, label, "working")]),
    );
    roster_client::open_row(&mut state, agent.as_str());
    let frames = state.roster.take_outbox();
    let [
        ClientFrame::Roster {
            request,
            action:
                RosterRequest::Open {
                    target,
                    generation: None,
                },
        },
    ] = frames.as_slice()
    else {
        panic!("one open of the child's own target, got {frames:?}");
    };
    assert_eq!(
        *target,
        TargetRef::Child {
            agent_id: agent.clone(),
            attempt: None
        }
    );
    roster_client::on_result(
        &mut state,
        *request,
        RosterOutcome::Opened {
            target: target.key(),
            detail: RosterDetail::Child {
                page: format!("{label}\nstate: Running\nturns: 3"),
            },
        },
    );
    (state, agent)
}

/// The editor open on `text`, painted so its send hint is live.
fn editor(state: &mut TuiState, text: &str) {
    let _ = screen(state);
    press(state, Key::Char('e'));
    assert!(
        agent_engagement::editing(state),
        "the `e` row opens the editor"
    );
    agent_engagement::paste(state, text);
    let _ = screen(state);
}

fn send(state: &mut TuiState) -> Vec<ClientFrame> {
    press(state, Key::Ctrl('x'));
    let effect = press(state, Key::Enter);
    assert!(
        matches!(effect, Some(RouteEffect::Consumed)),
        "the attached host runs no standalone action: {effect:?}"
    );
    state.roster.take_outbox()
}

#[test]
fn story26_5_enter_on_a_local_child_opens_its_page_and_the_editor_is_offered() {
    let (mut state, agent) = opened("worker");
    assert!(
        agent_window::is_top(&state),
        "the child's page is the top frame"
    );
    let shown = screen(&state);
    assert!(shown.contains("Agent: worker"), "{shown}");
    assert!(
        shown.contains("turns: 3"),
        "the daemon's own page is the body\n{shown}"
    );
    assert!(shown.contains("[e] Engage"), "{shown}");
    assert!(
        !shown.contains("[p]") && !shown.contains("[x]"),
        "no pause or kill hint\n{shown}"
    );
    assert_eq!(state.agent_window.as_ref().unwrap().agent_id, agent);
    // Back returns to the frame beneath, as for the standalone page.
    press(&mut state, Key::Esc);
    assert!(!agent_window::is_top(&state));
}

#[test]
fn story26_5_a_send_is_one_frame_for_that_child_and_the_receipt_follows_the_daemons_answer() {
    let (mut state, agent) = opened("worker");
    editor(&mut state, "check the cache\nthen the logs");
    let frames = send(&mut state);
    let [
        ClientFrame::InstructChild {
            request,
            correlation,
            agent_id,
            text,
        },
    ] = frames.as_slice()
    else {
        panic!("exactly one instruction frame, got {frames:?}");
    };
    assert_eq!(*agent_id, agent);
    assert_eq!(text.expose(), "check the cache\nthen the logs");
    assert!(
        !format!("{frames:?}").contains("cache"),
        "debug prints no part of it"
    );
    assert_eq!(
        agent_engagement::status(&state),
        None,
        "submitting, not yet answered"
    );
    // A second press while the first is unanswered sends nothing.
    assert!(send(&mut state).is_empty());
    on_result(&mut state, *request, correlation, InstructOutcome::Accepted);
    assert_eq!(
        agent_engagement::status(&state),
        Some(&LocalEngageStatus::Handed)
    );
    let shown = screen(&state);
    assert!(shown.contains("Receipt: Handed"), "{shown}");
    // Handed is the last word of a send: the next instruction can be written and sent.
    agent_engagement::paste(&mut state, "and then stop");
    let _ = screen(&state);
    let again = send(&mut state);
    assert!(
        matches!(again.as_slice(), [ClientFrame::InstructChild { text, .. }] if text.expose() == "and then stop"),
        "{again:?}"
    );
}

#[test]
fn story26_5_a_refusal_is_shown_in_the_daemons_words_and_never_taken_for_delivery() {
    let (mut state, _agent) = opened("worker");
    editor(&mut state, "do it");
    let frames = send(&mut state);
    let [
        ClientFrame::InstructChild {
            request,
            correlation,
            ..
        },
    ] = frames.as_slice()
    else {
        panic!("{frames:?}");
    };
    on_result(
        &mut state,
        *request,
        correlation,
        InstructOutcome::Refused {
            reason: "That agent has finished. Nothing was sent.".to_owned(),
        },
    );
    assert!(matches!(
        agent_engagement::status(&state),
        Some(LocalEngageStatus::Refused { .. })
    ));
    let shown = screen(&state);
    assert!(shown.contains("Receipt: Refused"), "{shown}");
    assert!(
        shown.contains("Daemon: That agent has finished. Nothing was sent."),
        "{shown}"
    );
    assert!(!shown.contains("Handed"), "{shown}");
}

#[test]
fn story26_5_an_answer_that_is_not_for_the_send_is_ignored_and_a_lost_connection_is_unknown() {
    let (mut state, _agent) = opened("worker");
    editor(&mut state, "do it");
    let frames = send(&mut state);
    let [
        ClientFrame::InstructChild {
            request,
            correlation,
            ..
        },
    ] = frames.as_slice()
    else {
        panic!("{frames:?}");
    };
    // Another correlation under the same request number, and a number nobody sent.
    on_result(
        &mut state,
        *request,
        "another-send",
        InstructOutcome::Accepted,
    );
    on_result(
        &mut state,
        request.wrapping_add(9),
        correlation,
        InstructOutcome::Accepted,
    );
    assert_eq!(
        agent_engagement::status(&state),
        None,
        "neither answer was for this send"
    );
    roster_client::lost(&mut state);
    assert_eq!(
        agent_engagement::status(&state),
        Some(&LocalEngageStatus::Unknown)
    );
    // The source is gone with the connection: the private view is shielded, never resent.
    let shown = screen(&state);
    assert!(shown.contains("Source unavailable"), "{shown}");
    assert!(!shown.contains("do it"), "{shown}");
    assert!(send(&mut state).is_empty());
}

#[test]
fn story26_5_a_child_that_left_the_roster_or_settled_offers_no_send() {
    let (mut state, agent) = opened("worker");
    // A draft written while it ran is parked.
    editor(&mut state, "too late");
    press(&mut state, Key::Esc);
    // It finished: the roster says so, and the editor is told why nothing can be sent.
    roster_client::apply_view(
        &mut state,
        view(2, vec![child_row(&agent, "worker", "finished")]),
    );
    let _ = screen(&state);
    press(&mut state, Key::Char('e'));
    assert!(
        agent_engagement::editing(&state),
        "the parked draft is still readable"
    );
    let shown = screen(&state);
    assert!(
        shown.contains("Send unavailable: Attempt is terminal"),
        "{shown}"
    );
    assert!(send(&mut state).is_empty(), "nothing was queued");
    // It is gone altogether.
    roster_client::apply_view(&mut state, view(3, Vec::new()));
    assert!(state.agent_window.as_ref().unwrap().gone);
    let shown = screen(&state);
    assert!(
        !shown.contains("Send to"),
        "no send hint for a vanished child\n{shown}"
    );
    assert!(send(&mut state).is_empty());
}

#[test]
fn story26_5_a_standalone_host_never_opens_the_daemons_page() {
    let mut state = TuiState::new(80, 24);
    let agent = AgentId::new();
    // Not attached: a row's page stays in the detail pane, nothing opens, nothing is queued.
    roster_client::apply_view(
        &mut state,
        view(1, vec![child_row(&agent, "worker", "working")]),
    );
    roster_client::open_row(&mut state, agent.as_str());
    let frames = state.roster.take_outbox();
    let [
        ClientFrame::Roster {
            request,
            action: RosterRequest::Open { target, .. },
        },
    ] = frames.as_slice()
    else {
        panic!("{frames:?}");
    };
    roster_client::on_result(
        &mut state,
        *request,
        RosterOutcome::Opened {
            target: target.key(),
            detail: RosterDetail::Child {
                page: "worker".to_owned(),
            },
        },
    );
    assert!(state.agent_window.is_none());
}
