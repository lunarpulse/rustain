//! Terminal program status: the two rich hosts' fact gatherers (OSC 7501).
//!
//! Each host calls its function between draws, never from a widget and never per token;
//! the reporter dedups, so a tick, a resize or a streaming delta writes nothing. With the
//! gate off (`terminal_status::armed()` is false) a call costs one atomic load.

use crate::adapters::tui::state::TuiState;
use crate::adapters::tui::terminal_status::{self, Facts, OutcomeTracker};
use crate::domain::models::{Conversation, HistorySource, StreamingState};
use crate::domain::services::reducer::ReducerState;

use super::attach_interrupt::AttachedInterrupt;
use super::tui_turn_lifecycle::TuiTurnLifecycle;

/// The local rich TUI's facts: its active conversation's own producer, outcome and waits.
/// A child, a peer or a background tab never moves the root.
fn local_facts<'a>(
    state: &TuiState,
    lifecycle: &TuiTurnLifecycle,
    conversation_id: &'a str,
    streaming: &StreamingState,
) -> Facts<'a> {
    let outcome = lifecycle.outcome(conversation_id);
    Facts {
        conversation: conversation_id,
        wait: terminal_status::wait_of(state, conversation_id),
        live: lifecycle.is_live(conversation_id) || streaming.is_streaming,
        outcome,
        composer: composer(state, outcome.is_some()),
        known: true,
    }
}

/// Report the local rich TUI's state. Called between draws by `event_loop::run`.
pub fn local(
    state: &TuiState,
    lifecycle: &TuiTurnLifecycle,
    conversation: &Conversation,
    streaming: &StreamingState,
) {
    if terminal_status::armed() {
        terminal_status::observe(&local_facts(state, lifecycle, &conversation.id, streaming));
    }
}

/// The attached rich client's facts, from what its existing projection supplies: its own
/// open turn (peer display is other agents' activity), the writer's active-turn frame, the
/// provider chunks it applied and the approvals its queue holds. A read-only mirror, which
/// receives only a count of approvals owed, never reports a reason. Nothing is known (and
/// nothing is reported) until a first fact arrives.
fn attached_facts<'a>(
    state: &TuiState,
    conversation_id: &'a str,
    reducer: &ReducerState,
    interrupt: &AttachedInterrupt,
    outcomes: &OutcomeTracker,
) -> Facts<'a> {
    let own_turn = reducer
        .open_turn
        .as_ref()
        .is_some_and(|turn| turn.history_source != HistorySource::PeerDisplay);
    let outcome = outcomes.outcome();
    Facts {
        conversation: conversation_id,
        wait: terminal_status::wait_of(state, conversation_id),
        live: own_turn || interrupt.turn_projected(),
        outcome,
        composer: composer(state, outcome.is_some()),
        known: false,
    }
}

/// Report the attached rich client's state. Called between draws by `run_attached`.
pub(crate) fn attached(
    state: &TuiState,
    conversation: &Conversation,
    reducer: &ReducerState,
    interrupt: &AttachedInterrupt,
    outcomes: &OutcomeTracker,
) {
    if terminal_status::armed() {
        terminal_status::observe(&attached_facts(
            state,
            &conversation.id,
            reducer,
            interrupt,
            outcomes,
        ));
    }
}

/// SIGTERM for an armed rich attachment: it is a client-only detach, through the loop's own
/// teardown (which clears the terminal). Rich attach returns through the daemon dispatch before
/// the local signal handlers exist, so an armed client claims the signal itself; with the gate
/// off nothing is installed and the default disposition is unchanged.
pub(crate) fn sigterm_if_armed() -> Option<tokio::signal::unix::Signal> {
    use tokio::signal::unix::{SignalKind, signal};
    terminal_status::armed()
        .then(|| signal(SignalKind::terminate()).ok())
        .flatten()
}

/// Resolves when the armed client received SIGTERM; never otherwise.
pub(crate) async fn sigterm(signal: &mut Option<tokio::signal::unix::Signal>) {
    match signal {
        Some(signal) => {
            signal.recv().await;
        }
        None => std::future::pending().await,
    }
}

fn composer(state: &TuiState, pending: bool) -> u64 {
    if pending {
        terminal_status::composer_fingerprint(&state.input_buffer)
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::tui::decision_queue::{Arrival, DecisionDraft, DecisionKind, raise};
    use crate::adapters::tui::terminal_status::{BlockKind, Outcome, Projector, Status};
    use crate::domain::models::{StopReason, StreamChunk};
    use tokio_util::sync::CancellationToken;

    fn lifecycle_with_producer(
        conversation_id: &str,
        tx: &tokio::sync::mpsc::UnboundedSender<crate::domain::events::AppEvent>,
    ) -> (TuiTurnLifecycle, u64) {
        let mut lifecycle = TuiTurnLifecycle::default();
        lifecycle.track_outcomes(true);
        let (identity, _sender) = lifecycle.register(
            conversation_id.to_string(),
            CancellationToken::new(),
            "model".to_string(),
            tx.clone(),
        );
        (lifecycle, identity)
    }

    fn chunk(
        conversation_id: &str,
        producer_id: u64,
        chunk: StreamChunk,
    ) -> crate::domain::events::AppEvent {
        crate::domain::events::AppEvent::LocalProviderChunk {
            conversation_id: conversation_id.to_string(),
            producer_id,
            chunk,
        }
    }

    /// The root describes the active parent session only: a child (or any other
    /// conversation) that is running, blocked or failed leaves an idle parent idle.
    #[tokio::test]
    async fn a_running_child_alone_does_not_move_an_idle_parent() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (lifecycle, _id) = lifecycle_with_producer("child", &tx);
        let mut state = TuiState::new(80, 24);
        raise(
            &mut state,
            DecisionDraft::new(DecisionKind::Permission, "x").conversation("child"),
            Arrival::Accumulate,
        );
        let streaming = StreamingState::default();
        let mut projector = Projector::default();
        let facts = local_facts(&state, &lifecycle, "parent", &streaming);
        assert_eq!(projector.project(&facts), Some(Status::Idle));
        // The same inputs describe the child itself as working and blocked.
        let child = local_facts(&state, &lifecycle, "child", &streaming);
        assert_eq!(
            projector.project(&child),
            Some(Status::Blocked(BlockKind::Permission))
        );
    }

    /// The local turn: live while the producer owns it (a tool continuation included), a
    /// permission or question wait outranks it even when set aside, an `EndTurn` leaves
    /// `done`, and the next producer replaces it directly.
    #[tokio::test]
    async fn the_local_turn_projects_through_the_lifecycles_own_admission() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (mut lifecycle, id) = lifecycle_with_producer("conv", &tx);
        let mut state = TuiState::new(80, 24);
        let streaming = StreamingState::default();
        let mut projector = Projector::default();
        let mut now = |state: &TuiState, lifecycle: &TuiTurnLifecycle| {
            projector.project(&local_facts(state, lifecycle, "conv", &streaming))
        };
        assert_eq!(now(&state, &lifecycle), Some(Status::Working));

        // A tool continuation is not a completed turn.
        assert!(
            lifecycle
                .admit(chunk(
                    "conv",
                    id,
                    StreamChunk::TurnComplete {
                        stop_reason: StopReason::ToolUse,
                        explicit_terminal: true,
                    },
                ))
                .is_some()
        );
        assert_eq!(now(&state, &lifecycle), Some(Status::Working));

        raise(
            &mut state,
            DecisionDraft::new(DecisionKind::Question, "q").conversation("conv"),
            Arrival::Accumulate,
        );
        assert_eq!(
            now(&state, &lifecycle),
            Some(Status::Blocked(BlockKind::Question))
        );
        state.decisions = Default::default();

        let (event, _model) = lifecycle
            .admit(chunk(
                "conv",
                id,
                StreamChunk::TurnComplete {
                    stop_reason: StopReason::EndTurn,
                    explicit_terminal: true,
                },
            ))
            .expect("the live producer's terminal is admitted");
        drop(event);
        assert_eq!(lifecycle.outcome("conv").map(|o| o.0), Some(Outcome::Done));
        assert_eq!(now(&state, &lifecycle), Some(Status::Done));
        // Redraws change nothing; a composer edit acknowledges.
        assert_eq!(now(&state, &lifecycle), Some(Status::Done));
        state.input_buffer.push('x');
        assert_eq!(now(&state, &lifecycle), Some(Status::Idle));
    }

    /// A provider failure stops the turn as `error`; an ordinary interruption is idle.
    #[tokio::test]
    async fn a_failed_turn_is_an_error_and_an_interruption_is_idle() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (mut lifecycle, id) = lifecycle_with_producer("conv", &tx);
        let state = TuiState::new(80, 24);
        let streaming = StreamingState::default();
        let mut projector = Projector::default();
        assert!(
            lifecycle
                .admit(chunk(
                    "conv",
                    id,
                    StreamChunk::Error {
                        content: "boom".into()
                    },
                ))
                .is_some()
        );
        lifecycle.retire("conv");
        let facts = local_facts(&state, &lifecycle, "conv", &streaming);
        assert_eq!(projector.project(&facts), Some(Status::Error));

        // A new turn replaces it directly; interrupting that one reports idle, not done.
        let (_identity, _sender) = lifecycle.register(
            "conv".to_string(),
            CancellationToken::new(),
            "model".to_string(),
            tx.clone(),
        );
        let facts = local_facts(&state, &lifecycle, "conv", &streaming);
        assert_eq!(projector.project(&facts), Some(Status::Working));
        lifecycle.retire("conv");
        let facts = local_facts(&state, &lifecycle, "conv", &streaming);
        assert_eq!(projector.project(&facts), Some(Status::Idle));
    }

    /// F7: with the gate off the lifecycle records no outcome at all.
    #[tokio::test]
    async fn without_the_gate_no_outcome_is_recorded() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut lifecycle = TuiTurnLifecycle::default();
        let (id, _sender) = lifecycle.register(
            "conv".to_string(),
            CancellationToken::new(),
            "model".to_string(),
            tx,
        );
        assert!(
            lifecycle
                .admit(chunk(
                    "conv",
                    id,
                    StreamChunk::TurnComplete {
                        stop_reason: StopReason::EndTurn,
                        explicit_terminal: true,
                    },
                ))
                .is_some()
        );
        assert_eq!(lifecycle.outcome("conv"), None);
    }

    /// An attached client with no fact reports nothing; peer display is not its turn.
    #[test]
    fn an_attached_client_reports_only_what_its_projection_supplies() {
        let state = TuiState::new(80, 24);
        let mut reducer = ReducerState::new(0, std::time::Instant::now());
        let interrupt = AttachedInterrupt::new(false);
        let outcomes = OutcomeTracker::default();
        let mut projector = Projector::default();
        let facts = attached_facts(&state, "conv", &reducer, &interrupt, &outcomes);
        assert_eq!(projector.project(&facts), None);

        // A peer-display turn is another agent's activity, not this session's.
        let mut turn = crate::domain::models::Turn::new(String::new(), 0);
        turn.history_source = HistorySource::PeerDisplay;
        reducer.open_turn = Some(turn);
        let facts = attached_facts(&state, "conv", &reducer, &interrupt, &outcomes);
        assert_eq!(projector.project(&facts), None);

        // The session's own open turn is working.
        reducer.open_turn = Some(crate::domain::models::Turn::new(String::new(), 0));
        let facts = attached_facts(&state, "conv", &reducer, &interrupt, &outcomes);
        assert_eq!(projector.project(&facts), Some(Status::Working));
    }
}
