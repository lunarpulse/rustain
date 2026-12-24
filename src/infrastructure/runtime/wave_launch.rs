//! Starting a fan-out wave: the in-flight marker, the orchestrator run in its own task, and
//! its terminal outcome on the event bus.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::adapters::tui::state::TuiState;
use crate::domain::events::AppEvent;
use crate::infrastructure::runtime::app_state::AppState;

pub(super) fn launch_wave_request(
    state: &mut TuiState,
    app_state: &AppState,
    conversation_id: crate::domain::models::tab::ConversationId,
    mut request: crate::domain::ports::ForkJoinRequest,
    origin: crate::domain::ports::WorkOrigin,
) {
    // The in-flight marker is set synchronously at launch, so two launches (two
    // tabs) can never overlap: the second is refused, not interleaved.
    if state.active_wave_id.is_some() {
        let _ = app_state.event_bus.emit_domain(AppEvent::SystemNotice {
            conversation_id: Some(conversation_id),
            level: crate::domain::models::NoticeLevel::Warning,
            message: "A fan-out wave is already running; wait for it or cancel it first."
                .to_string(),
        });
        state.needs_redraw = true;
        return;
    }
    let Some(orchestrator) = app_state.orchestrator.clone() else {
        let _ = app_state.event_bus.emit_domain(AppEvent::SystemNotice {
            conversation_id: Some(conversation_id),
            level: crate::domain::models::NoticeLevel::Warning,
            message: "/fanout unavailable: subagent orchestrator is not configured.".to_string(),
        });
        state.needs_redraw = true;
        return;
    };

    request.session_id = Some(conversation_id.as_str().to_owned());
    let event_bus = app_state.event_bus.clone();
    let wave_cancel = tokio_util::sync::CancellationToken::new();
    state.wave_cancel = Some(wave_cancel.clone());
    let wave_id = state.begin_wave_fanout();
    spawn_wave_run_from(
        orchestrator,
        event_bus,
        conversation_id,
        request,
        wave_cancel,
        wave_id,
        origin,
    );
    state.needs_redraw = true;
}

/// Spawn a fan-out wave on the orchestrator and publish its terminal outcome on
/// the event bus — the spawn-and-publish core of the `/fanout` front door.
///
/// Extracted as a `pub(crate)` seam (Story 17.3d-RC-B / RC-1) so the front-door
/// keystone can enter the EXACT production path — `run_wave` on the real
/// orchestrator, then `WaveRunReady` / `WaveTerminated` on the real `EventBus` —
/// without constructing a full `AppState` / `TuiState`. `wave_cancel` IS the
/// root wave-cancel token that `state.request_wave_cancel` fires; its
/// child-token tree terminates every descendant.
#[doc(hidden)]
pub fn spawn_wave_run(
    orchestrator: Arc<dyn crate::domain::ports::Orchestrator>,
    event_bus: Arc<crate::infrastructure::runtime::event_bus::EventBus>,
    conversation_id: crate::domain::models::tab::ConversationId,
    request: crate::domain::ports::ForkJoinRequest,
    wave_cancel: CancellationToken,
    wave_id: u64,
) {
    spawn_wave_run_from(
        orchestrator,
        event_bus,
        conversation_id,
        request,
        wave_cancel,
        wave_id,
        crate::domain::ports::WorkOrigin::operator(),
    );
}

/// [`spawn_wave_run`] for work with a stated origin. The origin is moved into the spawned wave
/// task and scoped around the run, because a spawned task inherits nothing: the orchestrator
/// reserves the whole wave against it before any spoke starts and carries it into each spoke.
pub(crate) fn spawn_wave_run_from(
    orchestrator: Arc<dyn crate::domain::ports::Orchestrator>,
    event_bus: Arc<crate::infrastructure::runtime::event_bus::EventBus>,
    conversation_id: crate::domain::models::tab::ConversationId,
    request: crate::domain::ports::ForkJoinRequest,
    wave_cancel: CancellationToken,
    wave_id: u64,
    origin: crate::domain::ports::WorkOrigin,
) {
    let conv_id = conversation_id;
    let wave = tokio::spawn(
        crate::domain::ports::LAUNCH_ORIGIN.scope(origin, async move {
            use crate::domain::ports::Orchestrator;
            orchestrator.run_wave(request, wave_cancel, None).await
        }),
    );
    tokio::spawn(async move {
        match wave.await {
            Ok(Ok(handle)) => {
                let snap = handle.snapshot();
                let summary = snap.outcome.synthesis.summary.clone();
                let _ = event_bus.emit_domain(AppEvent::WaveRunReady(handle));
                let _ = event_bus.emit_domain(AppEvent::SystemNotice {
                    conversation_id: Some(conv_id),
                    level: crate::domain::models::NoticeLevel::Info,
                    message: format!("Fan-out complete: {summary}"),
                });
            }
            Ok(Err(e)) => {
                let _ = event_bus.emit_domain(AppEvent::SystemNotice {
                    conversation_id: Some(conv_id.clone()),
                    level: crate::domain::models::NoticeLevel::Warning,
                    message: format!("Fan-out failed: {e}"),
                });
                let _ = event_bus.emit_domain(AppEvent::WaveTerminated { id: wave_id });
            }
            Err(join_err) if join_err.is_panic() => {
                let _ = event_bus.emit_domain(AppEvent::SystemNotice {
                    conversation_id: Some(conv_id.clone()),
                    level: crate::domain::models::NoticeLevel::Warning,
                    message: "Fan-out task panicked — see logs.".to_string(),
                });
                let _ = event_bus.emit_domain(AppEvent::WaveTerminated { id: wave_id });
            }
            Err(_) => {
                let _ = event_bus.emit_domain(AppEvent::SystemNotice {
                    conversation_id: Some(conv_id.clone()),
                    level: crate::domain::models::NoticeLevel::Info,
                    message: "Fan-out task was cancelled.".to_string(),
                });
                let _ = event_bus.emit_domain(AppEvent::WaveTerminated { id: wave_id });
            }
        }
    });
}
