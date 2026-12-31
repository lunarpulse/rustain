//! Effect shell between the event loop and runtime bridge seams
//! (Stories 18.2 and 18.3c).
//!
//! Exists to keep `event_loop.rs` inside its line ratchet
//! (`EVENT_LOOP_HARD_BUDGET`) and to keep `adapters/tui/handlers/` free of
//! `crate::infrastructure::*` imports, which its module contract forbids. The
//! handlers receive data; this module performs the I/O.
//!
//! Deliberately **not** in `handlers/`: it performs journal reads and file
//! writes, and the handler contract is data-in/data-out.

use crate::adapters::tui::handlers::team_command::{TeamLogArgs, TeamLogInput};
use crate::adapters::tui::state::TuiState;
use crate::domain::models::AppConfig;
use crate::domain::services::transparency::{
    TransparencyExport, TransparencyFilter, TransparencyReport, TransparencyRow,
};
use crate::infrastructure::runtime::app_state::AppState;

/// Message shown when the workspace has no orchestration journal at all.
const NO_JOURNAL: &str =
    "this session has no orchestration journal (the subagent subsystem is not composed)";

/// Story 19.16h — the reset revision a log read about to start belongs to:
/// the durable seen preference, loaded **before** the journal read. The
/// observer's projection lags a fresh start and another client's confirmed
/// reset, and a visit bound to it is rejected as `Stale`. Order is the
/// soundness argument: a reset is confirmed only after the replacement
/// journal exists, so a load that sees it precedes a read of the new
/// journal, while a reset confirmed after the load leaves the candidate on
/// the older revision — rejected, never old rows labelled with the new one.
///
/// `None` when the preference is untrusted or the load failed; the caller
/// then binds the projection (19.16g behavior).
async fn durable_reset_revision(
    service: &crate::infrastructure::transparency::TransparencyService,
) -> Option<u64> {
    use crate::infrastructure::transparency_awareness::{SeenLoad, SeenStore};

    let store = SeenStore::for_workspace(service.workspace());
    match tokio::task::spawn_blocking(move || store.load()).await {
        Ok(SeenLoad::Valid(boundary)) => Some(boundary.reset_revision),
        Ok(SeenLoad::Missing) => Some(0),
        Ok(SeenLoad::Untrusted(_)) | Err(_) => None,
    }
}

/// Story 19.16g — the session's transparency-log reminder observer. Hidden
/// (no observation) when no journal is composed, matching `/team log`'s own
/// "no orchestration journal" answer.
pub(crate) fn log_awareness_observer(
    app_state: &AppState,
) -> crate::infrastructure::transparency_awareness::LogAwarenessObserver {
    use crate::infrastructure::transparency_awareness::LogAwarenessObserver;
    if app_state.transparency.is_some() {
        LogAwarenessObserver::for_workspace(&app_state.compose_snapshot.workspace_path)
    } else {
        LogAwarenessObserver::disabled()
    }
}

/// Replay tickets once when there is no composed transparency observer.
/// The temporary observer is dropped after its first completed fold.
pub(crate) async fn replay_uncomposed_tickets(
    workspace: &std::path::Path,
    state: &mut TuiState,
    bridge: &mut super::ticket_bridge::TicketBridge,
    #[cfg(feature = "mcp")] runtimes: &[std::sync::Arc<
        crate::adapters::mcp::task_driver::McpTaskRuntime,
    >],
) {
    let mut observer =
        crate::infrastructure::transparency_awareness::LogAwarenessObserver::for_workspace(
            workspace,
        );
    let mut view = crate::adapters::tui::state::LogAwarenessView::default();
    observer.tick(&mut view);
    observer.settle(&mut view).await;
    bridge
        .observe(
            state,
            &observer,
            crate::adapters::tui::decision_queue::Responder::Local,
            false,
            #[cfg(feature = "mcp")]
            runtimes,
        )
        .await;
}

/// Write exactly one already-read transparency report to the regenerable
/// export. Keeping the report argument explicit prevents a panel export from
/// racing a fresh journal read and claiming a different snapshot.
pub(crate) async fn export_report(
    app_state: &AppState,
    report: &TransparencyReport,
) -> Result<TransparencyExport, String> {
    let service = app_state
        .transparency
        .as_ref()
        .ok_or_else(|| NO_JOURNAL.to_owned())?;
    service
        .export_report(report)
        .await
        .map_err(|error| error.to_string())
}

/// Export the snapshot the panel is currently showing, then report the outcome
/// as an operator notice.
///
/// Reads the report out of the panel rather than re-reading the journal, so the
/// exported bytes are exactly the snapshot on screen — the same anti-race
/// reasoning as `export_report`'s explicit report argument.
///
/// Story 18.3 Task 0.5 pulled this out of the `InputAction::ExportTransparency`
/// arm, which was 31 inline lines of the event loop's line budget.
pub async fn export_command(app_state: &AppState, state: &mut TuiState, conversation_id: &str) {
    let export = match state
        .mission_control
        .messages
        .as_ref()
        .and_then(|page| page.report.as_ref())
    {
        Some(report) => export_report(app_state, report).await,
        None => Err("open the A2A log (Messages) before exporting its snapshot".to_owned()),
    };
    let (level, message) = match export {
        Ok(export) => (
            crate::domain::models::NoticeLevel::Warning,
            format!(
                "Transparency export written to {} ({} unfiltered rows).",
                export.path.display(),
                export.rows
            ),
        ),
        Err(error) => (
            crate::domain::models::NoticeLevel::Error,
            format!("Transparency export failed: {error}"),
        ),
    };
    let _ = app_state
        .event_bus
        .emit_domain(crate::domain::events::AppEvent::SystemNotice {
            conversation_id: Some(conversation_id.to_owned()),
            level,
            message,
        });
    state.needs_redraw = true;
}

/// Gather everything `/team log` needs: the filtered rows, the divergence
/// report, and the export result when `--export` was asked for.
pub(crate) async fn team_log_input(app_state: &AppState, args: &TeamLogArgs) -> TeamLogInput {
    team_log_input_from(app_state.transparency.as_deref(), args).await
}

/// The rail-independent core of [`team_log_input`]: one report read, shared
/// by the standalone dispatch arm and the attached client's local log.
pub(crate) async fn team_log_input_from(
    service: Option<&crate::infrastructure::transparency::TransparencyService>,
    args: &TeamLogArgs,
) -> TeamLogInput {
    let failed = |error: String, divergence: Option<String>| TeamLogInput {
        rows: Err(error),
        divergence,
        export: None,
        snapshot_max_seq: 0,
        reset_revision: None,
        report: None,
    };
    let Some(service) = service else {
        return failed(NO_JOURNAL.to_owned(), None);
    };
    // Filtered views cannot contribute a visit; load only for an unfiltered
    // read, and always BEFORE that read (Story 19.16h).
    let reset_revision = if args.filter.is_none() {
        durable_reset_revision(service).await
    } else {
        None
    };
    let report = match service.report().await {
        Ok(report) => report,
        Err(error) => return failed(error.to_string(), None),
    };
    let divergence = report.structural_divergence_report();
    let rows = match filter_rows(&report.rows, args.filter.as_deref()) {
        Ok(rows) => rows,
        Err(error) => return failed(error, divergence),
    };
    // The export renders the WHOLE supplied report, never the filtered view:
    // a filtered export would be a different file every time and would stop
    // being byte-identically regenerable.
    let export = if args.export {
        Some(
            service
                .export_report(&report)
                .await
                .map_err(|error| error.to_string()),
        )
    } else {
        None
    };
    let snapshot_max_seq = report.rows.iter().map(|row| row.seq).max().unwrap_or(0);
    TeamLogInput {
        rows: Ok(rows),
        divergence,
        export,
        snapshot_max_seq,
        reset_revision,
        report: Some(report),
    }
}

/// `Ctrl+X l` in the standalone host: the same read `/team log` runs with default arguments,
/// opened as Mission Control's Messages tab.
pub async fn open_messages(app_state: &AppState, state: &mut TuiState, conversation_id: &str) {
    let args = TeamLogArgs::default();
    let input = team_log_input(app_state, &args).await;
    for event in crate::adapters::tui::handlers::team_command::team_command(
        state,
        conversation_id,
        &args,
        input,
    ) {
        let _ = app_state.event_bus.emit_domain(event);
    }
}

/// Story 19.16g — `/team log` on the daemon-attached client: a **local**
/// read of the same workspace journal (attach is a Unix-socket client of this
/// filesystem, not a journal replica), rendered in the thread inspector.
/// ⛔ Never a model turn and never daemon write authority. The handler's
/// notices come back as plain strings for the client's own non-turn-fatal
/// transcript line — never the daemon's turn-control stream.
pub(crate) async fn attached_team_log(
    service: &crate::infrastructure::transparency::TransparencyService,
    state: &mut TuiState,
    args: &TeamLogArgs,
) -> Vec<String> {
    use crate::adapters::tui::handlers::team_command as handler;

    let input = team_log_input_from(Some(service), args).await;
    handler::team_command(state, "", args, input)
        .into_iter()
        .filter_map(|event| match event {
            crate::domain::events::AppEvent::SystemNotice { message, .. } => Some(message),
            _ => None,
        })
        .collect()
}

fn filter_rows(
    rows: &[TransparencyRow],
    spec: Option<&str>,
) -> Result<Vec<TransparencyRow>, String> {
    let Some(spec) = spec else {
        return Ok(rows.to_vec());
    };
    let filter = TransparencyFilter::parse(spec)?;
    Ok(rows
        .iter()
        .filter(|row| filter.matches(row))
        .cloned()
        .collect())
}

/// One-call shell for the `/fanout` dispatch arm.
///
/// Story 18.3c Task 0.7 moved the established command path here unchanged so
/// `event_loop.rs` retains budget for new behavior. This is an effect shell,
/// not a second decision core: parsing, request construction, spawn-gate
/// selection, cancellation, and notice text remain the shipped implementations.
pub(crate) fn fanout_command(
    state: &mut TuiState,
    conversation_id: &str,
    cmd_arg: Option<&str>,
    is_streaming: bool,
    config: &AppConfig,
    app_state: &AppState,
) {
    use crate::adapters::tui::widgets::exceptional_spawn_gate::{GateDecision, gate_decision};
    use crate::domain::events::AppEvent;
    use crate::domain::models::NoticeLevel;

    if cmd_arg.map(str::trim) == Some("cancel") {
        if let Some(cancel) = &state.wave_cancel {
            if !cancel.is_cancelled() {
                cancel.cancel();
                state.rerunning_slot = None;
                let _ = app_state.event_bus.emit_domain(AppEvent::SystemNotice {
                    conversation_id: Some(conversation_id.to_owned()),
                    level: NoticeLevel::Info,
                    message: "Fan-out wave cancelled.".to_string(),
                });
            } else {
                let _ = app_state.event_bus.emit_domain(AppEvent::SystemNotice {
                    conversation_id: Some(conversation_id.to_owned()),
                    level: NoticeLevel::Info,
                    message: "Wave already cancelled.".to_string(),
                });
            }
        } else {
            let _ = app_state.event_bus.emit_domain(AppEvent::SystemNotice {
                conversation_id: Some(conversation_id.to_owned()),
                level: NoticeLevel::Info,
                message: "No active wave to cancel.".to_string(),
            });
        }
        state.needs_redraw = true;
    } else if is_streaming {
        let _ = app_state.event_bus.emit_domain(AppEvent::SystemNotice {
            conversation_id: Some(conversation_id.to_owned()),
            level: NoticeLevel::Info,
            message:
                "/fanout unavailable while a turn is in progress — try again after it finishes."
                    .to_string(),
        });
        state.needs_redraw = true;
    } else if state.wave_state.is_some() || state.active_wave_id.is_some() {
        let _ = app_state.event_bus.emit_domain(AppEvent::SystemNotice {
            conversation_id: Some(conversation_id.to_owned()),
            level: NoticeLevel::Info,
            message: "A fan-out wave is already in flight — wait for it to finish.".to_string(),
        });
        state.needs_redraw = true;
    } else {
        match crate::adapters::tui::fanout_spec::parse_fanout(cmd_arg) {
            Ok(spec) => {
                // An empty model leaves the spokes unpinned, exactly as the event loop does.
                let effective_model = state.selected_model.as_deref().unwrap_or("");
                match crate::adapters::tui::fanout_spec::to_request(&spec, effective_model) {
                    Ok(request) => {
                        let requested = request.spokes.len();
                        let threshold = config.fanout_spawn_gate_threshold;
                        match gate_decision(requested, threshold) {
                            GateDecision::Allow => {
                                super::wave_launch::launch_wave_request(
                                    state,
                                    app_state,
                                    conversation_id.to_owned(),
                                    request,
                                    crate::domain::ports::WorkOrigin::operator(),
                                );
                            }
                            GateDecision::Refuse => {
                                crate::adapters::tui::decision_queue::raise_spawn_gate(
                                    state,
                                    conversation_id,
                                    crate::adapters::tui::decision_queue::PendingSpawnGate {
                                        spec,
                                        requested,
                                        threshold,
                                        adjusted: None,
                                    },
                                );
                                state.needs_redraw = true;
                            }
                        }
                    }
                    Err(err) => {
                        let _ = app_state.event_bus.emit_domain(AppEvent::SystemNotice {
                            conversation_id: Some(conversation_id.to_owned()),
                            level: NoticeLevel::Warning,
                            message: err.to_string(),
                        });
                        state.needs_redraw = true;
                    }
                }
            }
            Err(msg) => {
                let _ = app_state.event_bus.emit_domain(AppEvent::SystemNotice {
                    conversation_id: Some(conversation_id.to_owned()),
                    level: NoticeLevel::Warning,
                    message: msg.to_string(),
                });
                state.needs_redraw = true;
            }
        }
    }
}

/// One-call shell for the `/team` dispatch arm: parse, read, render, emit.
///
/// The parse and the rendering are pure and live in
/// `handlers::team_command`; this wrapper exists so the event-loop arm is two
/// lines instead of twenty — `EVENT_LOOP_HARD_BUDGET` is a ceiling, not a
/// budget, and Story 18.2 had 24 lines for all of Cluster B.
///
/// Emits its own notices rather than returning them (Story 18.3 Task 0.5): the
/// caller's `for … emit_domain` loop cost three lines of a budget that Story
/// 18.2 had already overrun. The pure `handlers::team_command` still returns
/// its events, so the behavioural tests are unaffected.
/// Exact first-contact card copy shared by daemon state and TUI rendering.
///
/// The rotated-key clause interpolates
/// [`crate::domain::services::peer_admission::ROTATED_KEY_DOCTRINE`] (Story
/// 18.4b): AC4's key-mismatch alarm states the same doctrine, and two literals
/// are two doctrines waiting to diverge. The rendered string is unchanged.
///
/// Story 19.18d `P22` — exhaustive over the principal's rail: a pseudonym and
/// a RAP pin keep today's bytes; an operator-bound A2A key's `[a]` line says
/// what `[a]` trusts there, the pin
/// ([`crate::domain::services::peer_admission::BOUND_KEY_CONSENT_LINE`]).
pub(crate) fn consent_card_text(sender: &crate::domain::models::PolicyPrincipal) -> String {
    use crate::adapters::tui::keymap::{Context, render::rail, table_card::CardCmd};
    use crate::domain::models::{PinnedVia, PolicyPrincipal};
    use crate::domain::services::peer_admission::{BOUND_KEY_CONSENT_LINE, ROTATED_KEY_DOCTRINE};

    let peer = sender.peer();
    let (allow_once, always, decline) = (
        rail(Context::Consent, CardCmd::Yes),
        rail(Context::Consent, CardCmd::Always),
        rail(Context::Consent, CardCmd::No),
    );
    let key_line = || {
        format!(
            "{always} trusts the key this sender presents, not the person; {ROTATED_KEY_DOCTRINE}."
        )
    };
    let trust_line = match sender {
        PolicyPrincipal::Pseudonymous(_) => key_line(),
        PolicyPrincipal::Pinned { via, .. } => match via {
            PinnedVia::Rap => key_line(),
            PinnedVia::BoundA2a => format!("{always} {BOUND_KEY_CONSENT_LINE}"),
        },
    };
    format!(
        "Consent required — {peer}\n\
         No standing consent is recorded for this sender.\n\
         {allow_once} Allow once  {always} Always allow  {decline} Decline\n\
         {trust_line}\n\
         Awaiting your decision.\n\
         Logged immediately for safety; interruption timing follows your policy."
    )
}

/// The `/team` dispatch arm (rail 3, the DEFAULT rail). `pub` so the Story
/// 19.16f front-door keystones enter exactly where the operator's typed
/// command does (the `artifact_bridge::artifact_command` precedent).
pub async fn team_command(
    state: &mut TuiState,
    conversation_id: &str,
    cmd_arg: Option<&str>,
    app_state: &AppState,
) {
    use crate::adapters::tui::handlers::team_command::{self as handler, TeamCommandArgs};

    let command = match handler::parse_team_command(cmd_arg) {
        Ok(command) => command,
        Err(message) => {
            emit_team_warning(state, conversation_id, app_state, message);
            return;
        }
    };
    match command {
        // Story 19.16b AC3 — the DEFAULT rail, and the only one that holds the
        // A2A egress this verb needs. ⛔ Not a silent `=> {}`: this match is
        // compile-forced over `TeamCommandArgs`, and a swallowed board would
        // leave the operator believing no recipient has acknowledged when in
        // fact nothing was ever asked.
        TeamCommandArgs::Board { selector } => {
            #[cfg(feature = "a2a")]
            {
                let Some(runtime) = app_state.a2a_send.clone() else {
                    // ⛔ Not `emit_team_warning`: Warning is turn-fatal
                    // (`NoticeLevel::is_turn_fatal`), and this arm's own rule
                    // is that a board refusal must never abort an unrelated
                    // streaming turn (19.16b review). The refusal renders in
                    // the same stable block the board itself uses.
                    handler::show_team_board(
                        state,
                        "· no A2A send runtime is configured for this session, so there is \
                         no roster to read the board from."
                            .to_owned(),
                    );
                    return;
                };
                let event_bus = app_state.event_bus.clone();
                let conversation_id = conversation_id.to_owned();
                // Session-scoped like `/team send` (19.16b review): a board
                // issued against unresponsive peers must not keep its task
                // and sockets alive past the session, then emit a notice for
                // a conversation that is gone.
                let cancel = app_state.session_cancel.child_token();
                // Spawned, never awaited inline: the board is N concurrent
                // remote reads and the event loop must not stall on peer
                // timeouts. The result arrives as a `TeamBoardReady` view
                // event, which replaces the stable `team-board` block —
                // ⛔ never a stacked dismissible notice, ⛔ never a
                // turn-fatal Warning.
                tokio::spawn(async move {
                    let (message, observations) = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        result = team_board_result_at(&runtime, &selector, std::time::Instant::now(), true) => result,
                    };
                    if !observations.is_empty() {
                        let _ = event_bus.emit_domain(
                            crate::domain::events::AppEvent::TeamBoardObserved(observations),
                        );
                    }
                    let _ =
                        event_bus.emit_domain(crate::domain::events::AppEvent::TeamBoardReady {
                            conversation_id,
                            message,
                        });
                });
            }
            #[cfg(not(feature = "a2a"))]
            {
                let _ = selector;
                handler::show_team_board(
                    state,
                    "· `/team board` needs the `a2a` feature; this build was compiled without \
                     it. Use a build that includes it."
                        .to_owned(),
                );
            }
        }
        // Story 19.16f `AC3(b)` — rail 3 SERVES the retract: the only rail
        // holding this session's own A2A egress. Spawned, never awaited
        // inline, and never a turn-fatal Warning: the confirm-time read
        // arrives as `TeamRetractPreviewReady`, which raises the card.
        TeamCommandArgs::Retract { peer, item_id } => {
            #[cfg(feature = "a2a")]
            {
                let Some(runtime) = app_state.a2a_send.clone() else {
                    handler::show_team_retract(
                        state,
                        "· no A2A send runtime is configured for this session, so there is no \
                         peer to retract on. Nothing was marked."
                            .to_owned(),
                    );
                    return;
                };
                let event_bus = app_state.event_bus.clone();
                let conversation_id = conversation_id.to_owned();
                let cancel = app_state.session_cancel.child_token();
                tokio::spawn(async move {
                    let preview = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        preview = team_retract_preview(&runtime, &peer, &item_id) => preview,
                    };
                    let _ = event_bus.emit_domain(
                        crate::domain::events::AppEvent::TeamRetractPreviewReady {
                            conversation_id,
                            preview,
                        },
                    );
                });
            }
            #[cfg(not(feature = "a2a"))]
            {
                let _ = (peer, item_id);
                handler::show_team_retract(
                    state,
                    "· `/team retract` needs the `a2a` feature; this build was compiled \
                     without it. Nothing was marked. Use a build that includes it."
                        .to_owned(),
                );
            }
        }
        TeamCommandArgs::Send {
            recipients,
            text,
            message_type,
            subject,
            stories,
            holders_of,
        } => {
            let _ = start_team_send(
                state,
                conversation_id,
                app_state,
                TeamSendPayload::Typed { recipients, text },
                message_type,
                None,
                subject,
                stories,
                holders_of,
                crate::domain::models::Authorship::HumanWritten,
            )
            .await;
        }
        // Story 19.18 `AC7` — a follow-up IS a 19.17 delivery, N = 1, with the
        // reply-to carrier: the same validation, block, settle handler, rows
        // and outcome words. ⛔ No second send path (`M21`): the sent frame's
        // follow-up field calls the same `start_followup`.
        TeamCommandArgs::Followup {
            peer,
            turn_id,
            text,
        } => {
            let _ = start_followup(state, conversation_id, app_state, peer, turn_id, text).await;
        }
        // Story 19.18 `AC6` — rail 3 SERVES the thread read: the only rail
        // holding this session's own A2A egress. Spawned, never awaited
        // inline; the answer arrives as `TeamThreadReady` and fills the
        // originating thread window.
        TeamCommandArgs::Thread { peer, item_id } => {
            read_team_thread(state, conversation_id, peer, item_id, app_state);
        }
        TeamCommandArgs::View { item_id } => {
            if let Err(error) = super::thread_open::open_received(
                &app_state.compose_snapshot.workspace_path,
                None,
                &item_id,
                state,
                crate::adapters::tui::state::ThreadAccess::LocalOnly,
                super::recipient_view::ReceivedThreadWindow::Newest,
            )
            .await
            {
                emit_team_warning(state, conversation_id, app_state, error.to_string());
            }
        }
        // Story 19.18 `AC9(b)` — answering an item needs the daemon that
        // holds it. ⛔ Not a silent `=> {}`: the ack/remove refusal shape.
        TeamCommandArgs::Reply { .. } => {
            emit_team_warning(
                state,
                conversation_id,
                app_state,
                "Replying to a recipient item requires a daemon-attached session.".to_owned(),
            );
        }
        TeamCommandArgs::Defer { .. } => {
            emit_team_warning(
                state,
                conversation_id,
                app_state,
                "/team defer requires a daemon-attached session".to_owned(),
            );
        }
        TeamCommandArgs::Context { .. } => {
            emit_team_warning(
                state,
                conversation_id,
                app_state,
                "/team context requires a daemon-attached session".to_owned(),
            );
        }
        TeamCommandArgs::Acknowledge { item_id: _ } => {
            emit_team_warning(
                state,
                conversation_id,
                app_state,
                "Recipient acknowledgement requires a daemon-attached session.".to_owned(),
            );
        }
        TeamCommandArgs::Remove { item_id: _ } => {
            // ⛔ NOT a silent `=> {}`. This is the non-attached, DEFAULT rail:
            // a swallowed removal would let an operator believe peer-supplied
            // content is disposed of while the projection still holds it and
            // the ledger still lists it. Mirrors the acknowledgement's shape,
            // and mints no new refusal idiom.
            emit_team_warning(
                state,
                conversation_id,
                app_state,
                "Recipient item removal requires a daemon-attached session.".to_owned(),
            );
        }
        TeamCommandArgs::Log(args) => {
            let input = team_log_input(app_state, &args).await;
            for event in handler::team_command(state, conversation_id, &args, input) {
                let _ = app_state.event_bus.emit_domain(event);
            }
        }
        TeamCommandArgs::Untrust(target) => match revoke_sender_consent(app_state, &target).await {
            Ok(message) => handler::show_team_status(state, message),
            Err(message) => emit_team_warning(state, conversation_id, app_state, message),
        },
        TeamCommandArgs::Status => match load_team_status(app_state).await {
            Ok(message) => handler::show_team_status(state, message),
            Err(message) => emit_team_warning(state, conversation_id, app_state, message),
        },
    }
}

/// The local host's `x` on a sent thread: the same `/team retract <peer> <item>` preview (the
/// confirm-time read and 21-6's L3 decision stay the only raisers; nothing is marked here). A
/// read-only tab never retracts (the rail is not painted there either: `retract_plan`).
pub async fn retract_sent(
    state: &mut TuiState,
    conversation_id: &str,
    peer: &str,
    item: &str,
    read_only: bool,
    app_state: &AppState,
) {
    if read_only {
        crate::adapters::tui::notifications::warning(
            state,
            crate::adapters::tui::notifications::NoticeSource::Tabs,
            super::mission_bridge::READ_ONLY,
        );
        return;
    }
    team_command(
        state,
        conversation_id,
        Some(&format!("retract {peer} {item}")),
        app_state,
    )
    .await;
}

/// Open the sent-thread window for `/team thread` (the same reader `/team thread` and 21-6's
/// `[Enter] Read thread` share, without reparsing identifiers) and spawn the read; the answer
/// fills the window that issued it (`team_thread_ready`). Without the a2a feature or a send
/// runtime there is no peer to read: a Warning notice and no window.
pub fn read_team_thread(
    state: &mut TuiState,
    conversation_id: &str,
    peer: String,
    item_id: String,
    app_state: &AppState,
) {
    use crate::adapters::tui::notifications::{self, NoticeSource};
    #[cfg(feature = "a2a")]
    {
        let Some(runtime) = app_state.a2a_send.clone() else {
            notifications::warning(
                state,
                NoticeSource::Team,
                "· no A2A send runtime is configured for this session, so there is no peer to read a thread from.",
            );
            return;
        };
        let generation = super::thread_open::open_sent(
            state,
            crate::adapters::tui::state::ThreadAccess::Writer,
            &peer,
            &item_id,
            conversation_id,
        );
        drop(spawn_team_thread(
            runtime,
            app_state.event_bus.clone(),
            conversation_id.to_owned(),
            generation,
            peer,
            item_id,
            app_state.session_cancel.child_token(),
        ));
    }
    #[cfg(not(feature = "a2a"))]
    {
        let _ = (peer, item_id, conversation_id, app_state);
        notifications::warning(
            state,
            NoticeSource::Team,
            "· `/team thread` needs the `a2a` feature; this build was compiled without it. Use a build that includes it.",
        );
    }
}

/// Keep a reviewed proposal shared while its send is in flight; the Review
/// history may still own the same body, so copying it into a task is unnecessary.
enum TeamSendPayload {
    Typed {
        recipients: Vec<String>,
        text: String,
    },
    #[cfg(feature = "a2a")]
    Proposed(std::sync::Arc<crate::domain::models::TeamProposal>),
}

impl TeamSendPayload {
    fn parts(&self) -> (&[String], &str) {
        match self {
            Self::Typed { recipients, text } => (recipients, text),
            #[cfg(feature = "a2a")]
            Self::Proposed(proposal) => (&proposal.recipients, &proposal.body),
        }
    }
}

#[cfg(feature = "a2a")]
pub(crate) async fn start_proposed_team_send(
    state: &mut TuiState,
    conversation_id: &str,
    app_state: &AppState,
    proposal: std::sync::Arc<crate::domain::models::TeamProposal>,
) {
    let message_type = Some(proposal.message_type);
    let _ = start_team_send(
        state,
        conversation_id,
        app_state,
        TeamSendPayload::Proposed(proposal),
        message_type,
        None,
        None,
        None,
        None,
        crate::domain::models::Authorship::AgentComposed,
    )
    .await;
}

/// Story `agents-thread` D7 — what starting a follow-up did.
#[derive(Debug, PartialEq, Eq)]
pub enum FollowupStart {
    /// Rows were painted: the `team-send-N` block that carries the send.
    Started(String),
    /// Validation or a missing runtime refused before any row: the sentence the Stage shows.
    Refused(String),
}

/// The one follow-up send (story 19.18 `AC7`, `M21`): a 19.17 delivery with N = 1 and the
/// reply-to carrier, human-written. The typed `/team followup` arm and the sent frame's
/// follow-up field both start it here, so the block, the rows, the settle handler and the
/// outcome words are one path. `peer` and `turn_id` are carried whole, never reparsed.
pub async fn start_followup(
    state: &mut TuiState,
    conversation_id: &str,
    app_state: &AppState,
    peer: String,
    turn_id: String,
    text: String,
) -> FollowupStart {
    match start_team_send(
        state,
        conversation_id,
        app_state,
        TeamSendPayload::Typed {
            recipients: vec![peer],
            text,
        },
        None,
        Some(turn_id),
        None,
        None,
        None,
        crate::domain::models::Authorship::HumanWritten,
    )
    .await
    {
        Ok(block) => FollowupStart::Started(block),
        Err(sentence) => FollowupStart::Refused(sentence),
    }
}

/// The sentence a follow-up gets when the frame it was written in is no longer that thread.
pub const FOLLOW_UP_CHANGED: &str =
    "this thread changed since you opened the field — nothing was sent";

/// Story `agents-thread` AC8 — the local host's effect of `Enter` in a sent frame's follow-up
/// field (`InputAction::ThreadFollowUp`). The field is a convenience over the existing send
/// entitlement: nothing is derived from the Agents row or the roster here, and authority is
/// re-checked at the moment of sending (D8): a read-only tab refuses with the tab warning and
/// keeps the text in the field; a frame that is no longer this loaded sent thread with this
/// target refuses with its own sentence and retains the text under the frame's key. Otherwise
/// the field closes and [`start_followup`] sends, with the receipt landing in the frame's
/// outcome log (settled by [`team_send_settled`]).
#[allow(clippy::too_many_arguments)]
pub async fn follow_up_sent(
    state: &mut TuiState,
    conversation_id: &str,
    peer: &str,
    item: &str,
    turn: &str,
    text: String,
    read_only: bool,
    app_state: &AppState,
) {
    use crate::adapters::tui::handlers::recipient_actions::show_outcome;
    use crate::adapters::tui::handlers::team_command::render_team_send_summary;
    use crate::adapters::tui::notifications::{self, NoticeSource};
    use crate::adapters::tui::state::{FollowUpReceipt, sent_outcome_key};
    use crate::adapters::tui::thread_inspector::{follow_up_plan, painted_peer};

    if read_only {
        notifications::warning(state, NoticeSource::Tabs, super::mission_bridge::READ_ONLY);
        return;
    }
    let key = sent_outcome_key(peer, item);
    let still_this_thread =
        follow_up_plan(state).is_some_and(|(p, i, t)| p == peer && i == item && t == turn);
    if !still_this_thread {
        state.thread_outcomes.retain_reply(&key, text);
        show_outcome(state, &key, FOLLOW_UP_CHANGED.to_owned());
        return;
    }
    if let Some(inspector) = state.thread_inspector.as_mut() {
        inspector.reply = None;
        inspector.invalidate();
    }
    let painted = painted_peer(turn);
    match start_followup(
        state,
        conversation_id,
        app_state,
        peer.to_owned(),
        turn.to_owned(),
        text.clone(),
    )
    .await
    {
        FollowupStart::Started(block) => {
            let summary = state.team_send_blocks.get(&block).map_or_else(
                || "sending…".to_owned(),
                |rows| render_team_send_summary(rows),
            );
            let draft = state.thread_outcomes.stamp_send(&key);
            state.thread_follow_ups.insert(
                block,
                FollowUpReceipt {
                    peer: peer.to_owned(),
                    key: key.clone(),
                    turn: turn.to_owned(),
                    text,
                    draft,
                },
            );
            show_outcome(
                state,
                &key,
                format!("follow-up answering {painted} · {summary}"),
            );
        }
        FollowupStart::Refused(sentence) => {
            state.thread_outcomes.retain_reply(&key, text);
            show_outcome(
                state,
                &key,
                format!("follow-up answering {painted} · {sentence}"),
            );
        }
    }
}

/// The rail-3 addressed send (Story 19.17), shared by `/team send` and Story
/// 19.18's `/team followup` (N = 1, `reply_to` set): ⛔ one send path, one
/// block, one settle handler, one journal discipline (`A9`, `M21`). Story
/// 19.21: that one path is [`coordinate_send`], which journals the operator's
/// send action before any recipient I/O and each recipient's typed settlement
/// before its row settles; a follow-up records no action.
#[allow(clippy::too_many_arguments)]
async fn start_team_send(
    state: &mut TuiState,
    conversation_id: &str,
    app_state: &AppState,
    payload: TeamSendPayload,
    message_type: Option<crate::domain::models::SemanticMessageType>,
    reply_to: Option<String>,
    subject: Option<String>,
    stories: Option<crate::domain::models::StoryManifest>,
    holders_of: Option<crate::domain::models::StorySelector>,
    authorship: crate::domain::models::Authorship,
) -> Result<String, String> {
    #[cfg(not(feature = "a2a"))]
    use crate::adapters::tui::handlers::team_command as handler;
    use crate::adapters::tui::handlers::team_command::show_team_send;

    state.team_send_next_id += 1;
    let block_id = format!("team-send-{}", state.team_send_next_id);
    #[cfg(feature = "a2a")]
    {
        use crate::adapters::a2a::send::{
            SendRequest, coordinate_send, validate_send_request, validate_story_holders,
        };
        use crate::adapters::tui::handlers::team_command::render_team_send_summary;
        use crate::domain::models::team_send::TeamSendRow;
        let Some(runtime) = app_state.a2a_send.clone() else {
            let sentence = "· A2A send runtime is not configured for this session.".to_owned();
            show_team_send(state, &block_id, sentence.clone());
            return Err(sentence);
        };
        // Story 19.23: a holder selector resolves before validation, any row,
        // journal write or I/O; a refusal leaves no trace.
        let selection = match holders_of {
            Some(selector) => {
                match crate::adapters::a2a::story_selection::resolve(&runtime, &selector).await {
                    Ok(selection) => Some(selection),
                    Err(refusal) => {
                        let sentence = refusal.to_string();
                        show_team_send(state, &block_id, sentence.clone());
                        return Err(sentence);
                    }
                }
            }
            None => None,
        };
        let mut payload = payload;
        if let (Some(selection), TeamSendPayload::Typed { recipients, .. }) =
            (&selection, &mut payload)
        {
            *recipients = selection
                .recipients
                .iter()
                .map(|recipient| recipient.alias.clone())
                .collect();
        }
        let (recipients, text) = payload.parts();
        // Whole-action validation before any row is painted, journal write or
        // I/O (19.17 `G4`): a refused action leaves no trace.
        let request = SendRequest {
            recipients,
            text,
            message_type,
            reply_to: reply_to.as_deref(),
            subject: subject.as_deref(),
            stories: stories.as_ref(),
            selection: selection.as_ref(),
            authorship,
            send_authorization: crate::domain::models::SendAuthorization::HumanDecided,
        };
        let refusal = match validate_send_request(&runtime, &request) {
            Ok(()) => validate_story_holders(&runtime, &request).await,
            Err(error) => Err(error),
        };
        if let Err(refusal) = refusal {
            let sentence = refusal.to_string();
            show_team_send(state, &block_id, sentence.clone());
            return Err(sentence);
        }
        let row_type = message_type.unwrap_or_default();
        let rows: Vec<_> = recipients
            .iter()
            .map(|alias| TeamSendRow {
                alias: alias.clone(),
                outcome: None,
                message_type: row_type,
            })
            .collect();
        show_team_send(state, &block_id, render_team_send_summary(&rows));
        state.team_send_blocks.insert(block_id.clone(), rows);
        let event_bus = app_state.event_bus.clone();
        let conversation_id = conversation_id.to_owned();
        let cancel = app_state.session_cancel.child_token();
        let settled_block = block_id.clone();
        tokio::spawn(async move {
            let (recipients, text) = payload.parts();
            let _ = coordinate_send(
                &runtime,
                SendRequest {
                    recipients,
                    text,
                    message_type,
                    reply_to: reply_to.as_deref(),
                    subject: subject.as_deref(),
                    stories: stories.as_ref(),
                    selection: selection.as_ref(),
                    authorship,
                    send_authorization: crate::domain::models::SendAuthorization::HumanDecided,
                },
                cancel.clone(),
                |_| {},
                |index, outcome| {
                    if !cancel.is_cancelled() {
                        let _ = event_bus.emit_domain(
                            crate::domain::events::AppEvent::TeamSendSettled {
                                conversation_id: conversation_id.clone(),
                                block_id: settled_block.clone(),
                                index,
                                outcome,
                            },
                        );
                    }
                },
            )
            .await;
        });
        Ok(block_id)
    }
    #[cfg(not(feature = "a2a"))]
    {
        let _ = (
            payload.parts(),
            message_type,
            reply_to,
            subject,
            stories,
            holders_of,
            authorship,
            conversation_id,
            app_state,
        );
        show_team_send(
            state,
            &block_id,
            handler::team_send_unavailable().to_owned(),
        );
        Err(handler::team_send_unavailable().to_owned())
    }
}

/// A sent thread as the local frame needs it (story `agents-thread` D6): the rendered
/// sender-side projection and the follow-up target decided from the **structured** read.
#[cfg(feature = "a2a")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentThreadPage {
    pub message: String,
    pub follow_up: Option<String>,
}

/// Story 19.18 `AC6` — the thread spawn's body: read, settle against the
/// ledger (journaling each peer turn once), render. The follow-up target comes
/// from the same read, never from the rendered text.
#[cfg(feature = "a2a")]
pub async fn team_thread_page(
    runtime: &crate::adapters::a2a::driver::A2aDelegationRuntime,
    peer: &str,
    item_id: &str,
) -> SentThreadPage {
    use crate::adapters::tui::handlers::team_command::{follow_up_target, render_team_thread};

    let credentialed = runtime
        .peer_binding(peer)
        .is_some_and(|(spec, _)| spec.auth.is_some());
    let read = crate::adapters::a2a::send::read_thread(runtime, peer, item_id).await;
    SentThreadPage {
        follow_up: follow_up_target(&read, item_id),
        message: render_team_thread(peer, item_id, &read, credentialed),
    }
}

/// The rendered text of [`team_thread_page`]: the daemon's `/team thread` parity and the
/// front-door keystones await exactly what the operator's spawn awaits.
#[cfg(feature = "a2a")]
pub async fn team_thread_message(
    runtime: &crate::adapters::a2a::driver::A2aDelegationRuntime,
    peer: &str,
    item_id: &str,
) -> String {
    team_thread_page(runtime, peer, item_id).await.message
}

/// Story 19.18 `AC6(a)` — the rail-3 thread spawn: session-scoped, and a
/// cancelled session publishes nothing further (`K11`). The answer carries the issuing
/// conversation and the read generation. Returns the handle so the in-crate keystone can
/// await it instead of waiting on a timer.
#[cfg(feature = "a2a")]
fn spawn_team_thread(
    runtime: std::sync::Arc<crate::adapters::a2a::driver::A2aDelegationRuntime>,
    event_bus: std::sync::Arc<crate::infrastructure::runtime::event_bus::EventBus>,
    conversation_id: String,
    generation: u64,
    peer: String,
    item_id: String,
    cancel: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let page = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            page = team_thread_page(&runtime, &peer, &item_id) => page,
        };
        if cancel.is_cancelled() {
            return;
        }
        let _ = event_bus.emit_domain(crate::domain::events::AppEvent::TeamThreadReady {
            conversation_id,
            generation,
            message: page.message,
            follow_up: page.follow_up,
        });
    })
}

/// Story 19.18 `AC6(a)` — the `TeamThreadReady` arm: fill the sent-thread window that issued
/// the read (21-8 A12) and, for the same frame, record its follow-up target (story
/// `agents-thread` AC6, `offer_follow_up`, guarded exactly like the fill). Only a window open
/// on that read applies it: a closed, retargeted, other-origin or newer-generation frame drops
/// the completion, which never reopens a window and never paints a Stage row in any tab.
pub fn team_thread_ready(
    state: &mut TuiState,
    conversation_id: &str,
    generation: u64,
    message: &str,
    follow_up: Option<&str>,
) {
    if super::thread_open::fill_sent(state, conversation_id, generation, message) {
        super::thread_open::offer_follow_up(state, conversation_id, generation, follow_up);
    }
}

/// Apply the asynchronous board answer to its issuing conversation.
pub fn team_board_ready(
    active_conversation_id: &str,
    state: &mut TuiState,
    tab_manager: &mut crate::domain::models::tab::TabManager,
    conversation_id: &str,
    message: String,
) {
    if conversation_id == active_conversation_id {
        crate::adapters::tui::handlers::team_command::show_team_board(state, message);
    } else if tab_manager.find_by_conversation(conversation_id).is_some() {
        notify_team_background(state, conversation_id, message);
    }
}

/// A background tab's team answer is a Warning notice attributed to its
/// conversation: visible as a toast and reviewable in the Notification Log,
/// never moving focus.
fn notify_team_background(state: &mut TuiState, conversation_id: &str, message: String) {
    use crate::adapters::tui::notifications::{
        NoticeDraft, NoticeSeverity, NoticeSource, notify_draft,
    };

    notify_draft(
        state,
        NoticeDraft::new(NoticeSource::Team, NoticeSeverity::Warning, message)
            .conversation(conversation_id),
    );
}

/// [`team_board_message`] for a wire request: the daemon's `TeamBoard` handler
/// calls this so it never names a TUI type, and the two rails render one board
/// through one function (`AC4(b)`).
#[cfg(feature = "a2a")]
pub async fn team_board_message_for_request(
    runtime: &crate::adapters::a2a::driver::A2aDelegationRuntime,
    request: crate::adapters::daemon::protocol::TeamBoardRequest,
) -> String {
    team_board_message_for_request_at(runtime, request, std::time::Instant::now()).await
}

/// [`team_board_message_for_request`] at an injected monotonic `now` — the
/// 500 ms refresh floor's input, so a keystone proves the floor with a
/// deterministic step instead of a sleep.
#[cfg(feature = "a2a")]
pub async fn team_board_message_for_request_at(
    runtime: &crate::adapters::a2a::driver::A2aDelegationRuntime,
    request: crate::adapters::daemon::protocol::TeamBoardRequest,
    now: std::time::Instant,
) -> String {
    team_board_message_at(
        runtime,
        &crate::adapters::tui::handlers::team_command::TeamBoardSelector::from(request),
        now,
    )
    .await
}

/// The board's spawn body (Story 19.16f `AC9`; Story 19.21 `AC3`): the peer
/// inventory — every roster peer, or one named peer uncapped — or one recorded
/// send action's board, or the list of recorded actions. `pub`: the front-door
/// keystones await exactly what the operator's spawn awaits.
#[cfg(feature = "a2a")]
pub async fn team_board_message(
    runtime: &crate::adapters::a2a::driver::A2aDelegationRuntime,
    selector: &crate::adapters::tui::handlers::team_command::TeamBoardSelector,
) -> String {
    team_board_message_at(runtime, selector, std::time::Instant::now()).await
}

/// [`team_board_message`] at an injected monotonic `now`.
#[cfg(feature = "a2a")]
pub async fn team_board_message_at(
    runtime: &crate::adapters::a2a::driver::A2aDelegationRuntime,
    selector: &crate::adapters::tui::handlers::team_command::TeamBoardSelector,
    now: std::time::Instant,
) -> String {
    team_board_result_at(runtime, selector, now, false).await.0
}

#[cfg(feature = "a2a")]
async fn team_board_result_at(
    runtime: &crate::adapters::a2a::driver::A2aDelegationRuntime,
    selector: &crate::adapters::tui::handlers::team_command::TeamBoardSelector,
    now: std::time::Instant,
    observe: bool,
) -> (String, Vec<(String, String, String, u64)>) {
    use crate::adapters::a2a::board::{self, ActionSelector};
    use crate::adapters::tui::handlers::team_command::TeamBoardSelector;

    let wall = runtime.wall_now_unix_secs();
    let render_inventory = |view: board::BoardView| {
        let observations = if observe {
            board::reply_observations(&view, |alias| {
                runtime
                    .peer_binding(alias)
                    .map(|(spec, _)| spec.resolved_identity().to_string())
            })
        } else {
            Vec::new()
        };
        (board::render_board(&view), observations)
    };
    match selector {
        TeamBoardSelector::Inventory => match board::collect_board(runtime, now).await {
            Ok(view) => render_inventory(view),
            Err(refusal) => (board::render_refresh_refusal(refusal), Vec::new()),
        },
        TeamBoardSelector::Peer(peer) => {
            match board::collect_peer_board(runtime, peer, now).await {
                Ok(view) => render_inventory(view),
                Err(refusal) => (board::render_peer_board_refusal(&refusal), Vec::new()),
            }
        }
        TeamBoardSelector::Last => {
            action_board_message(runtime, &ActionSelector::Last, now, wall, observe).await
        }
        TeamBoardSelector::Action(id) => {
            action_board_message(runtime, &ActionSelector::Id(id.clone()), now, wall, observe).await
        }
        TeamBoardSelector::Actions => (
            match board::collect_action_list(runtime).await {
                Ok(actions) => board::render_action_list(&actions, wall),
                Err(refusal) => board::render_action_board_refusal(&refusal),
            },
            Vec::new(),
        ),
    }
}

#[cfg(feature = "a2a")]
async fn action_board_message(
    runtime: &crate::adapters::a2a::driver::A2aDelegationRuntime,
    selector: &crate::adapters::a2a::board::ActionSelector,
    now: std::time::Instant,
    wall: i64,
    observe: bool,
) -> (String, Vec<(String, String, String, u64)>) {
    use crate::adapters::a2a::board;

    match board::collect_action_board(runtime, selector, now).await {
        Ok(view) => {
            let observations = if observe {
                board::action_reply_observations(&view, |alias| {
                    runtime
                        .peer_binding(alias)
                        .map(|(spec, _)| spec.resolved_identity().to_string())
                })
            } else {
                Vec::new()
            };
            (board::render_action_board(&view, wall), observations)
        }
        Err(refusal) => (board::render_action_board_refusal(&refusal), Vec::new()),
    }
}

// ── Story 19.16f · `/team retract` on rail 3 ────────────────────────────────

/// The roster alias as rendered in every retract sentence: operator text,
/// bounded and single-line like every other echoed field.
#[cfg(feature = "a2a")]
fn retract_alias(peer: &str) -> String {
    crate::domain::services::transparency::sanitize_disclosable(
        peer,
        crate::domain::services::transparency::MAX_PEER_ID_BYTES,
    )
}

/// The sentence for a retract that sent nothing (`AC10`, gate item 5).
#[cfg(feature = "a2a")]
fn retract_not_sent_sentence(
    alias: &str,
    peer: &str,
    not_sent: &crate::adapters::a2a::send::RetractNotSent,
) -> String {
    use crate::adapters::a2a::send::RetractNotSent;

    match not_sent {
        // `SendError::UnknownPeer`'s shape, in the board's narrowing words.
        RetractNotSent::UnknownPeer { known } => {
            crate::adapters::a2a::board::render_peer_board_refusal(
                &crate::adapters::a2a::board::PeerBoardRefusal::UnknownPeer {
                    peer: peer.to_owned(),
                    known: known.clone(),
                },
            )
        }
        // The ratified anchor sentence, bare (`AD-1823`).
        RetractNotSent::AnchorRefused(error) => error.to_string(),
        // Story 19.21 `A15` — a LOCAL fact: this host could not record the
        // attempt, so nothing was sent. ⛔ Attributes nothing to the peer and
        // ⛔ is neither the unknown-mark nor the unreachable-peer sentence.
        RetractNotSent::JournalDispatch => {
            crate::domain::models::team_send::TEAM_SEND_NOT_SENT_LABEL.to_owned()
        }
        _ => format!("Could not reach {alias}'s host. Nothing was marked."),
    }
}

/// The confirm-time read the rail-3 spawn awaits (Story 19.16f `AC4(c)`),
/// rendered into a card or the one sentence that replaces it. `pub`: the
/// front-door keystone awaits exactly this.
#[cfg(feature = "a2a")]
pub async fn team_retract_preview(
    runtime: &crate::adapters::a2a::driver::A2aDelegationRuntime,
    peer: &str,
    item: &str,
) -> crate::domain::events::TeamRetractPreview {
    use crate::adapters::a2a::board::{BoardItemState, mark_clock};
    use crate::adapters::a2a::send::{RetractPreview, preview_item_retract};
    use crate::domain::events::{TeamRetractCard, TeamRetractPreview};
    use crate::domain::services::transparency::{MAX_PEER_ID_BYTES, sanitize_disclosable};

    let alias = retract_alias(peer);
    let shown_item = sanitize_disclosable(item, MAX_PEER_ID_BYTES);
    // Story 19.18d `A13` — the co-holder sentence is omitted only when the
    // host's list answered `principalBound: true`; an unverified read keeps it.
    let (rows, armed, key_line, task, principal_bound) = match preview_item_retract(
        runtime, peer, item,
    )
    .await
    {
        RetractPreview::Found(found) => {
            let principal_bound = found.principal_bound;
            let mark = match (found.state, found.retracted_at_ms) {
                (BoardItemState::Removed, _) => "removed there — nothing to mark".to_owned(),
                (_, Some(ms)) => format!("already retracted {}", mark_clock(ms)),
                (_, None) => "none — not yet retracted".to_owned(),
            };
            let sent_as = found.task.as_deref().map_or_else(
                || "—".to_owned(),
                |task| sanitize_disclosable(task, MAX_PEER_ID_BYTES),
            );
            let rows = format!(
                "item         {shown_item}\ntheir state  {}\nsent as      {sent_as}\nmark         {mark}",
                found.state.word()
            );
            // `F9` (owner-confirmed): `Retract × Removed` is a deterministic
            // refusal, so the card stops the knowable error — `[y]` disarmed.
            if found.state == BoardItemState::Removed {
                (
                    rows,
                    false,
                    format!("Already removed on {alias}'s host — nothing to mark."),
                    found.task,
                    principal_bound,
                )
            } else {
                (
                    rows,
                    true,
                    "Awaiting your decision.".to_owned(),
                    found.task,
                    principal_bound,
                )
            }
        }
        RetractPreview::NotFound => {
            return TeamRetractPreview::Answer(format!(
                "{}'s host has no item {} this host can address. Nothing was marked.",
                retract_alias(peer),
                sanitize_disclosable(item, MAX_PEER_ID_BYTES)
            ));
        }
        RetractPreview::NotSent(not_sent) => {
            return TeamRetractPreview::Answer(retract_not_sent_sentence(
                &retract_alias(peer),
                peer,
                &not_sent,
            ));
        }
        // Owner ruling: an unverified state DISARMS `[y]`. The card still
        // renders and names the cause in its own words; ⛔ no retry key, ⛔ no
        // override — the remedy is retyping the command.
        RetractPreview::Unverified(refusal) => (
            format!(
                "item         {shown_item}\ntheir state  not verified — {}",
                retract_read_failure_cause(&alias, &refusal)
            ),
            false,
            format!("Cannot verify on {alias}'s host."),
            None,
            false,
        ),
    };
    let credential = if principal_bound {
        String::new()
    } else {
        format!(
            "{}\n\n",
            crate::adapters::tui::handlers::team_command::one_credential_sentence(&alias)
        )
    };
    TeamRetractPreview::Card(TeamRetractCard {
        peer: peer.to_owned(),
        principal: runtime
            .peer_binding(peer)
            .map(|(spec, _)| spec.resolved_identity().to_string()),
        item_id: item.to_owned(),
        task,
        body: format!(
            "Retract on {alias}'s host\n\n{rows}\n\n{credential}\
             This marks the item on their host. It does not delete it, and there is no \
             un-retract. What they already read, they already read.\n\n\
             {key_line}"
        ),
        armed,
    })
}

/// Why a confirm-time read did not verify, in the failure's own words:
/// could not reach · refused · old build · unknown.
#[cfg(feature = "a2a")]
fn retract_read_failure_cause(
    alias: &str,
    refusal: &crate::adapters::a2a::send::RetractRefusal,
) -> String {
    use crate::adapters::a2a::send::RetractRefusal;

    match refusal {
        RetractRefusal::CouldNotReach => format!("could not reach {alias}'s host"),
        RetractRefusal::RefusedByPolicy | RetractRefusal::Malformed => {
            format!("refused by {alias}'s host")
        }
        RetractRefusal::Credential(sentence) => sentence.clone(),
        RetractRefusal::OldBuild => {
            format!("old build — {alias} runs a build without the item verbs")
        }
        _ => format!("unknown — no usable answer from {alias}'s host"),
    }
}

/// One accepted retract's answer, rendered (Story 19.16f `AC10`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamRetractAnswer {
    /// The one outcome sentence for the stable `team-retract` block.
    pub message: String,
    /// After a landed retract: the remembered board with the mark applied.
    pub board: Option<String>,
}

/// The dispatch the accepted card's spawn awaits (Story 19.16f `AC10`) —
/// the served verb's first production caller. `pub`: the front-door keystone
/// awaits exactly this, after the real key path resolved the card.
#[cfg(feature = "a2a")]
pub async fn team_retract_dispatch(
    runtime: &crate::adapters::a2a::driver::A2aDelegationRuntime,
    peer: &str,
    item_id: &str,
    task: Option<String>,
) -> TeamRetractAnswer {
    use crate::adapters::a2a::board::{mark_clock, render_board};
    use crate::adapters::a2a::send::{RetractOutcome, RetractRefusal, retract_item_on_peer};
    use crate::domain::services::transparency::{MAX_PEER_ID_BYTES, sanitize_disclosable};

    let alias = retract_alias(peer);
    let outcome = retract_item_on_peer(runtime, peer, item_id, task).await;
    let mut board = None;
    let message = match outcome {
        RetractOutcome::Landed { retracted_at_ms } => {
            if let Some(ms) = retracted_at_ms {
                board = runtime
                    .mark_board_item_retracted(peer, item_id, ms, runtime.wall_now_unix_secs())
                    .await;
            }
            format!(
                "Retracted on {alias}'s host. Marked there — never deleted.\n\
                 What they already read, they already read."
            )
        }
        RetractOutcome::AlreadyRetracted { retracted_at_ms } => match retracted_at_ms {
            Some(ms) => format!("already retracted {} — nothing changed", mark_clock(ms)),
            None => "already retracted — nothing changed".to_owned(),
        },
        RetractOutcome::NotSent(not_sent) => retract_not_sent_sentence(&alias, peer, &not_sent),
        RetractOutcome::Refused(refusal) => match refusal {
            RetractRefusal::Tombstone => format!(
                "{alias}'s host already removed that item — its content is no longer shown \
                 there.\nNothing was marked."
            ),
            RetractRefusal::RefusedByPolicy => {
                format!("{alias}'s host refused the retract. Nothing was marked.")
            }
            RetractRefusal::NotFound => format!(
                "{alias}'s host has no item {} this host can address. Nothing was marked.",
                sanitize_disclosable(item_id, MAX_PEER_ID_BYTES)
            ),
            RetractRefusal::OldBuild => {
                format!("{alias} runs a build without the retract verb. Nothing was marked.")
            }
            RetractRefusal::Malformed => {
                format!("{alias}'s host refused the request as malformed. Nothing was marked.")
            }
            RetractRefusal::CouldNotReach => {
                format!("Could not reach {alias}'s host. Nothing was marked.")
            }
            RetractRefusal::Credential(sentence) => sentence,
            _ => format!(
                "No usable answer from {alias}'s host — whether the item was marked is \
                 unknown. '/team board' shows its current mark."
            ),
        },
    };
    TeamRetractAnswer { message, board }
}

/// Resolve the captured retract payload; declining or a disarmed card sends nothing.
pub async fn resolve_team_retract(
    state: &mut TuiState,
    payload: Option<crate::adapters::tui::decision_queue::TeamRetractPayload>,
    accept: bool,
    app_state: &AppState,
) {
    use crate::adapters::tui::handlers::team_command as handler;

    let Some(pending) = payload.filter(|pending| accept && pending.armed) else {
        return;
    };
    #[cfg(feature = "a2a")]
    {
        let crate::adapters::tui::decision_queue::RetractTarget::Item { peer, item } =
            pending.target
        else {
            return;
        };
        let Some(runtime) = app_state.a2a_send.clone() else {
            return handler::show_team_retract(
                state,
                "· no A2A send runtime is configured for this session, so there is no peer to \
                 retract on. Nothing was marked."
                    .to_owned(),
            );
        };
        handler::show_team_retract(state, handler::TEAM_RETRACT_SENDING.to_owned());
        let event_bus = app_state.event_bus.clone();
        let cancel = app_state.session_cancel.child_token();
        tokio::spawn(async move {
            let answer = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                answer = team_retract_dispatch(&runtime, &peer, &item, pending.task) => answer,
            };
            let _ = event_bus.emit_domain(crate::domain::events::AppEvent::TeamRetractAnswered {
                conversation_id: pending.conversation_id,
                message: answer.message,
                board: answer.board,
            });
        });
    }
    #[cfg(not(feature = "a2a"))]
    let _ = (pending, app_state, state);
}

/// Story 19.17: settle only the addressed action's row on its issuing tab. The row's line is
/// rewritten in place; its cause and the retrospective note are ambient notices, posted once
/// when the row first settles.
pub fn team_send_settled(
    active_conversation_id: &str,
    state: &mut TuiState,
    tab_manager: &mut crate::domain::models::tab::TabManager,
    conversation_id: &str,
    block_id: &str,
    index: usize,
    outcome: crate::domain::models::RecipientOutcome,
) {
    // A frame follow-up (story `agents-thread` AC9) also reports to its thread's outcome log.
    let receipt_outcome = state
        .thread_follow_ups
        .contains_key(block_id)
        .then(|| outcome.clone());
    let settled = if conversation_id == active_conversation_id {
        settle_team_send_row(
            &mut state.team_send_blocks,
            &mut state.feedback_blocks,
            block_id,
            index,
            outcome,
        )
    } else if let Some(tab) = tab_manager.find_by_conversation_mut(conversation_id) {
        settle_team_send_row(
            &mut tab.team_send_blocks,
            &mut tab.feedback_blocks,
            block_id,
            index,
            outcome,
        )
    } else {
        None
    };
    if let Some(settled) = settled {
        if settled.redraw {
            state.needs_redraw = true;
        }
        post_send_notices(state, settled.notices);
    }
    if let Some(outcome) = receipt_outcome
        && let Some(receipt) = state.thread_follow_ups.remove(block_id)
    {
        follow_up_settled(state, receipt, &outcome);
    }
}

/// The settled receipt of a frame follow-up (story `agents-thread` AC9, D9): the line of its
/// send row in the existing peer outcome words, filed under the thread's outcome key (and also
/// an Info notice when that thread is not on top). The typed text stays retained for the next
/// field when nothing proves the peer took it (`declined`, `unreachable`, a question this verb
/// cannot answer, `no usable answer`, `not sent`) and is cleared for `delivered`,
/// `accepted — this peer keeps no item id` and `awaiting their approval`. A failed send keeps
/// its text only while it is still that thread's newest draft: a late or out-of-order
/// settlement never replaces a non-empty field open on that thread, text retained after it or
/// a follow-up sent after it (which retires any older retained text when it leaves). Nothing
/// here sends: a lost answer is never redelivered.
fn follow_up_settled(
    state: &mut TuiState,
    receipt: crate::adapters::tui::state::FollowUpReceipt,
    outcome: &crate::domain::models::RecipientOutcome,
) {
    use crate::adapters::tui::handlers::recipient_actions::show_outcome;
    use crate::adapters::tui::handlers::team_command::render_team_send_summary;
    use crate::domain::models::team_send::TeamSendRow;
    use crate::domain::models::{RecipientOutcome, SemanticMessageType};

    let summary = render_team_send_summary(&[TeamSendRow {
        alias: receipt.peer.clone(),
        outcome: Some(outcome.clone()),
        message_type: SemanticMessageType::Unknown,
    }]);
    let painted = crate::adapters::tui::thread_inspector::painted_peer(&receipt.turn);
    show_outcome(
        state,
        &receipt.key,
        format!("follow-up answering {painted} · {summary}"),
    );
    let keep = match outcome {
        RecipientOutcome::Delivered
        | RecipientOutcome::AcceptedWithoutItem
        | RecipientOutcome::AwaitingApproval => false,
        RecipientOutcome::Declined
        | RecipientOutcome::Unreachable { .. }
        | RecipientOutcome::AskedQuestion { .. }
        | RecipientOutcome::NoUsableAnswer
        | RecipientOutcome::NotSent => true,
    };
    if keep {
        crate::adapters::tui::thread_inspector::restore_failed_follow_up(
            state,
            &receipt.key,
            receipt.draft,
            receipt.text,
        );
    }
}

/// What settling one row did: whether its block was rewritten, and the ambient notices the
/// row's first settlement adds.
pub(crate) struct SettledRow {
    pub redraw: bool,
    pub notices: Vec<(bool, String)>,
}

/// Post the notices of a settled send row: a Warning (`true`) or an Info, keyless, reviewable
/// in S-LOG.
pub(crate) fn post_send_notices(state: &mut TuiState, notices: Vec<(bool, String)>) {
    use crate::adapters::tui::notifications::{self, NoticeSource};
    for (warning, text) in notices {
        if warning {
            notifications::warning(state, NoticeSource::Team, text);
        } else {
            notifications::info(state, NoticeSource::Team, text);
        }
    }
}

/// Replace one row and rewrite the one-line summary of its block in place. Once every row has
/// settled the block text is final, so its typed rows are dropped rather than carried (and
/// cloned on every tab switch) for the rest of the session. `None`: no such row.
pub(crate) fn settle_team_send_row(
    blocks: &mut std::collections::BTreeMap<
        String,
        Vec<crate::domain::models::team_send::TeamSendRow>,
    >,
    feedback_blocks: &mut std::collections::BTreeMap<String, crate::domain::models::FeedbackBlock>,
    block_id: &str,
    index: usize,
    outcome: crate::domain::models::RecipientOutcome,
) -> Option<SettledRow> {
    use crate::adapters::tui::handlers::team_command::{render_team_send_summary, send_notices};

    let rows = blocks.get_mut(block_id)?;
    let first_settled = rows.iter().all(|row| row.outcome.is_none());
    let row = rows.get_mut(index)?;
    let newly = row.outcome.is_none();
    row.outcome = Some(outcome);
    let notices = if newly {
        send_notices(row, first_settled)
    } else {
        Vec::new()
    };
    let redraw = if let Some(block) = feedback_blocks.get_mut(block_id) {
        block.message = render_team_send_summary(rows);
        true
    } else {
        false
    };
    if rows.iter().all(|row| row.outcome.is_some()) {
        blocks.remove(block_id);
    }
    Some(SettledRow { redraw, notices })
}

/// Route a retract preview to its originating conversation.
pub(crate) fn team_retract_preview_ready(
    active_conversation_id: String,
    state: &mut TuiState,
    tab_manager: &mut crate::domain::models::tab::TabManager,
    conversation_id: String,
    preview: crate::domain::events::TeamRetractPreview,
) {
    use crate::adapters::tui::handlers::team_command::open_team_retract_card;
    use crate::domain::events::TeamRetractPreview;

    match preview {
        TeamRetractPreview::Answer(message) if conversation_id != active_conversation_id => {
            store_team_retract_in_background(state, tab_manager, &conversation_id, message);
        }
        TeamRetractPreview::Card(card) => {
            open_team_retract_card(state, &conversation_id, TeamRetractPreview::Card(card))
        }
        preview => open_team_retract_card(state, &conversation_id, preview),
    }
}

/// The `TeamRetractAnswered` arm: replace the `team-retract` block — and,
/// after a landed retract, the `team-board` block — on the issuing tab.
pub(crate) fn team_retract_answered(
    active_conversation_id: String,
    state: &mut TuiState,
    tab_manager: &mut crate::domain::models::tab::TabManager,
    conversation_id: String,
    message: String,
    board: Option<String>,
) {
    use crate::adapters::tui::handlers::team_command::{show_team_board, show_team_retract};

    if conversation_id == active_conversation_id {
        if let Some(board) = board {
            show_team_board(state, board);
        }
        show_team_retract(state, message);
    } else {
        store_team_retract_in_background(state, tab_manager, &conversation_id, message);
    }
}

/// A background tab's retract answer must survive the switch — the board's
/// own routing (`TeamBoardReady`).
fn store_team_retract_in_background(
    state: &mut TuiState,
    tab_manager: &crate::domain::models::tab::TabManager,
    conversation_id: &str,
    message: String,
) {
    if tab_manager.find_by_conversation(conversation_id).is_some() {
        notify_team_background(state, conversation_id, message);
    }
}

fn emit_team_warning(
    state: &mut TuiState,
    conversation_id: &str,
    app_state: &AppState,
    message: String,
) {
    state.needs_redraw = true;
    let _ = app_state
        .event_bus
        .emit_domain(crate::domain::events::AppEvent::SystemNotice {
            conversation_id: Some(conversation_id.to_owned()),
            level: crate::domain::models::NoticeLevel::Warning,
            message,
        });
}

async fn revoke_sender_consent(app_state: &AppState, target: &str) -> Result<String, String> {
    let workspace = &app_state.compose_snapshot.workspace_path;
    let peers = &app_state.compose_snapshot.a2a_peers;
    let (message, event) = revoke_sender_consent_at(
        workspace,
        peers,
        target,
        chrono::Utc::now().timestamp_millis(),
    )
    .await?;
    if let Some(event) = event {
        let _ = app_state
            .event_bus
            .emit_domain(crate::domain::events::AppEvent::DomainEvent(event.into()));
    }
    Ok(message)
}

pub(crate) async fn revoke_sender_consent_at(
    workspace: &std::path::Path,
    peers: &[crate::domain::models::A2aPeerSpec],
    target: &str,
    now: i64,
) -> Result<(String, Option<crate::domain::models::RoomEvent>), String> {
    persist_sender_consent(workspace, peers, target, false, now).await
}

async fn persist_sender_consent(
    workspace: &std::path::Path,
    peers: &[crate::domain::models::A2aPeerSpec],
    target: &str,
    trust: bool,
    now: i64,
) -> Result<(String, Option<crate::domain::models::RoomEvent>), String> {
    use crate::domain::ports::peer_consent_state;

    let sender = crate::adapters::tui::handlers::team_command::resolve_untrust_target(
        target, peers, workspace,
    )?;
    if !trust {
        return untrust_sender(workspace, peers, target, &sender, now).await;
    }
    let projection = crate::adapters::policy::JournalConsentProjection::load_workspace(workspace)
        .await
        .map_err(|error| error.to_string())?;
    if peer_consent_state(&projection, &sender) == crate::domain::ports::ConsentState::Trusted {
        return Ok((
            format!("{target} ({sender}) is already trusted; no new grant was recorded."),
            None,
        ));
    }
    let event = crate::domain::models::RoomEvent::ConsentGranted {
        sender: Some(sender.clone()),
        granted_at: now,
        principal: None,
    };
    let journal =
        crate::infrastructure::subagent::node_journal::NodeJournal::open_workspace(workspace)
            .await
            .map_err(|error| error.to_string())?;
    journal
        .append_room(event.clone())
        .await
        .map_err(|error| error.to_string())?;
    Ok((
        format!("Trusted {target} ({sender}). Future tasks from this sender may proceed."),
        Some(event),
    ))
}

/// `team untrust`: the journaled trust and the conversation consent given at pairing are
/// independent. Each is tried whatever the other did and each outcome is reported.
async fn untrust_sender(
    workspace: &std::path::Path,
    peers: &[crate::domain::models::A2aPeerSpec],
    target: &str,
    sender: &crate::domain::models::PeerId,
    now: i64,
) -> Result<(String, Option<crate::domain::models::RoomEvent>), String> {
    use crate::domain::ports::peer_consent_state;

    let mut outcome = crate::adapters::peer_authority::UntrustOutcome::default();
    match crate::adapters::peer_authority::withdraw_talk_standard(workspace, sender) {
        Ok(withdrawn) => outcome.withdrawn = withdrawn,
        Err(error) => outcome.failures.push(format!(
            "the conversation consent given at pairing was not withdrawn ({error})"
        )),
    }
    let mut event = None;
    match crate::adapters::policy::JournalConsentProjection::load_workspace(workspace).await {
        Err(error) => outcome.failures.push(format!(
            "the room journal cannot be read ({error}); journaled trust was not changed"
        )),
        Ok(projection) => {
            if peer_consent_state(&projection, sender)
                == crate::domain::ports::ConsentState::Trusted
            {
                let revoked = crate::domain::models::RoomEvent::ConsentRevoked {
                    sender: Some(sender.clone()),
                    revoked_at: now,
                };
                let appended = async {
                    let journal =
                        crate::infrastructure::subagent::node_journal::NodeJournal::open_workspace(
                            workspace,
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    journal
                        .append_room(revoked.clone())
                        .await
                        .map_err(|error| error.to_string())
                }
                .await;
                match appended {
                    Ok(_) => {
                        outcome.revoked = true;
                        event = Some(revoked);
                    }
                    Err(error) => outcome
                        .failures
                        .push(format!("journaled trust was not revoked ({error})")),
                }
            }
            outcome.override_remains =
                crate::adapters::policy::resolve_workspace_policy(workspace, peers, &projection)
                    .is_ok_and(|(policy, _)| {
                        crate::domain::services::team_policy::sender_policy_for(
                            &policy,
                            &crate::domain::models::PolicyPrincipal::rap(sender.clone()),
                            crate::domain::models::SemanticMessageType::Unknown,
                        )
                        .is_some()
                    });
        }
    }
    crate::adapters::peer_authority::untrust_report(target, sender, &outcome)
        .map(|text| (text, event))
}

async fn load_team_status(app_state: &AppState) -> Result<String, String> {
    load_team_status_at(
        &app_state.compose_snapshot.workspace_path,
        &app_state.compose_snapshot.a2a_peers,
    )
    .await
}

pub(crate) async fn load_team_status_at(
    workspace: &std::path::Path,
    peers: &[crate::domain::models::A2aPeerSpec],
) -> Result<String, String> {
    let projection = crate::adapters::policy::JournalConsentProjection::load_workspace(workspace)
        .await
        .map_err(|error| error.to_string())?;
    let (policy, _) =
        crate::adapters::policy::resolve_workspace_policy(workspace, peers, &projection)
            .map_err(|error| error.to_string())?;
    Ok(
        crate::adapters::tui::handlers::team_command::render_team_status(
            &policy,
            &projection,
            peers,
            &crate::adapters::peer_authority::talk_peers_standard(workspace),
        ),
    )
}
/// One-call shell for the shipped `/memory consolidate|forget` dispatch paths.
///
/// Returns `false` for `/memory` adapter overrides so the event loop can keep
/// routing those through `port_dimension_from_command_name`.
pub(crate) async fn memory_command(
    state: &mut TuiState,
    conversation_id: &str,
    cmd_name: &str,
    cmd_arg: Option<&str>,
    is_streaming: bool,
    config: &AppConfig,
    app_state: &AppState,
    provider: &std::sync::Arc<dyn crate::domain::ports::StreamingProvider>,
    domain_tx: &tokio::sync::mpsc::UnboundedSender<crate::domain::events::AppEvent>,
) -> bool {
    use crate::adapters::tui::handlers;
    use crate::domain::events::AppEvent;
    use crate::domain::models::NoticeLevel;

    let consolidate = cmd_name == "memory" && cmd_arg.map(str::trim) == Some("consolidate");
    let forget_query = handlers::forget_command::parse_forget_query(cmd_name, cmd_arg);
    if !consolidate && forget_query.is_none() {
        return false;
    }

    if is_streaming {
        let message = if consolidate {
            "Consolidation unavailable while a turn is in progress — try again after it finishes."
        } else {
            "Memory forget unavailable while a turn is in progress — try again after it finishes."
        };
        let _ = app_state.event_bus.emit_domain(AppEvent::SystemNotice {
            conversation_id: Some(conversation_id.to_owned()),
            level: NoticeLevel::Info,
            message: message.to_string(),
        });
        state.needs_redraw = true;
        return true;
    }

    if consolidate {
        let memory = app_state.agent_core.memory.load_full();
        match memory.recent(30).await {
            Ok(entries) if entries.is_empty() => {
                let _ = app_state.event_bus.emit_domain(AppEvent::SystemNotice {
                    conversation_id: Some(conversation_id.to_owned()),
                    level: NoticeLevel::Info,
                    message: "Nothing to consolidate yet — no recent activity recorded."
                        .to_string(),
                });
                state.needs_redraw = true;
            }
            Ok(entries) => {
                let prompt_body =
                    crate::domain::services::consolidation::build_proposal_prompt(&entries);
                let payload = handlers::consolidation::ConsolidationPayload {
                    provider: std::sync::Arc::clone(provider),
                    model: config.model.clone(),
                    prompt_body,
                    conversation_id: conversation_id.to_owned(),
                    domain_tx: domain_tx.clone(),
                };
                tokio::spawn(handlers::consolidation::run_consolidation(payload));
                let _ = app_state.event_bus.emit_domain(AppEvent::SystemNotice {
                    conversation_id: Some(conversation_id.to_owned()),
                    level: NoticeLevel::Info,
                    message: "Reviewing recent activity for durable facts…".to_string(),
                });
                state.needs_redraw = true;
            }
            Err(e) => {
                let _ = app_state.event_bus.emit_domain(AppEvent::SystemNotice {
                    conversation_id: Some(conversation_id.to_owned()),
                    level: NoticeLevel::Warning,
                    message: format!("Consolidation failed: {e}"),
                });
                state.needs_redraw = true;
            }
        }
    } else if let Some(query) = forget_query {
        let result = if query.is_empty() {
            None
        } else {
            Some(
                app_state
                    .agent_core
                    .memory
                    .load_full()
                    .forget_candidates(&query, handlers::forget_command::FORGET_CANDIDATE_LIMIT)
                    .await,
            )
        };
        for event in handlers::forget_command::handle_forget_command(
            state,
            &conversation_id.to_owned(),
            &query,
            result,
        ) {
            let _ = app_state.event_bus.emit_domain(event);
        }
    }

    true
}

#[cfg(test)]
pub(super) use tests::bridge_app_state;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ports::{ConsentProjectionQuery, ConsentState, RoomJournalReader};

    #[tokio::test]
    async fn workspace_consent_core_shares_status_and_revokes_without_app_state() {
        let workspace = tempfile::tempdir().unwrap();
        let sender = crate::domain::models::PeerId::from_public_key(&[41u8; 32]).unwrap();
        let target = sender.as_str();
        let empty = load_team_status_at(workspace.path(), &[]).await.unwrap();
        assert!(empty.ends_with("Peers: no known peers."));
        assert!(!workspace.path().join(".rustain").exists());

        let journal = crate::infrastructure::subagent::node_journal::NodeJournal::open_workspace(
            workspace.path(),
        )
        .await
        .unwrap();
        journal
            .append_room(crate::domain::models::RoomEvent::ConsentGranted {
                sender: Some(sender.clone()),
                granted_at: 10,
                principal: Some(crate::domain::models::PrincipalKind::Pinned),
            })
            .await
            .unwrap();
        let (app_state, _rx) = bridge_app_state(workspace.path());
        assert_eq!(
            load_team_status_at(workspace.path(), &[]).await.unwrap(),
            load_team_status(&app_state).await.unwrap()
        );
        let (message, event) = revoke_sender_consent_at(workspace.path(), &[], target, 20)
            .await
            .unwrap();
        assert_eq!(
            message,
            format!("Revoked trust for {target} ({sender}). Future tasks require consent.")
        );
        assert!(matches!(
            &event,
            Some(crate::domain::models::RoomEvent::ConsentRevoked {
                sender: Some(peer),
                revoked_at: 20,
            }) if peer == &sender
        ));
        assert!(
            load_team_status_at(workspace.path(), &[])
                .await
                .unwrap()
                .ends_with(": revoked")
        );
        let (_, event) = revoke_sender_consent_at(workspace.path(), &[], target, 21)
            .await
            .unwrap();
        assert!(event.is_none());
    }

    #[tokio::test]
    async fn trust_and_untrust_are_durable_idempotent_and_visible_in_team_log() {
        let workspace = tempfile::TempDir::new().unwrap();
        let sender = crate::domain::models::PeerId::from_public_key(&[11u8; 32]).unwrap();
        let target = sender.as_str();

        let (_, grant) = persist_sender_consent(workspace.path(), &[], target, true, 10)
            .await
            .unwrap();
        assert!(matches!(
            grant,
            Some(crate::domain::models::RoomEvent::ConsentGranted { .. })
        ));
        let projection =
            crate::adapters::policy::JournalConsentProjection::load_workspace(workspace.path())
                .await
                .unwrap();
        assert_eq!(
            projection.consent_for(&crate::domain::models::PolicyPrincipal::rap(sender.clone())),
            ConsentState::Trusted
        );

        let (_, duplicate) = persist_sender_consent(workspace.path(), &[], target, true, 11)
            .await
            .unwrap();
        assert!(duplicate.is_none());

        let (_, revoke) = persist_sender_consent(workspace.path(), &[], target, false, 12)
            .await
            .unwrap();
        assert!(matches!(
            revoke,
            Some(crate::domain::models::RoomEvent::ConsentRevoked { .. })
        ));
        let (_, duplicate_revoke) =
            persist_sender_consent(workspace.path(), &[], target, false, 13)
                .await
                .unwrap();
        assert!(duplicate_revoke.is_none());

        let projection =
            crate::adapters::policy::JournalConsentProjection::load_workspace(workspace.path())
                .await
                .unwrap();
        assert_eq!(
            projection.consent_for(&crate::domain::models::PolicyPrincipal::rap(sender)),
            ConsentState::Revoked
        );
        let reader =
            crate::infrastructure::subagent::node_journal::WorkspaceJournalReader::open_workspace(
                workspace.path(),
            );
        let entries = reader.load_entries().await.unwrap();
        assert_eq!(entries.len(), 2);
        let rows = crate::domain::services::transparency::fold_transparency(&entries);
        assert!(matches!(
            rows.as_slice(),
            [
                crate::domain::services::transparency::TransparencyRow {
                    kind: crate::domain::services::transparency::TransparencyKind::ConsentGranted,
                    ..
                },
                crate::domain::services::transparency::TransparencyRow {
                    kind: crate::domain::services::transparency::TransparencyKind::ConsentRevoked,
                    ..
                }
            ]
        ));
    }

    /// Task 0 goldens (rustain HEAD e70db869; Story 19.18d0 Debug Log References):
    /// `G1` is the `ConsentGranted` line, `G3` the bare `ConsentRevoked` line that
    /// `persist_sender_consent(trust=false, now=1_700_000_000_000)` wrote. Both come
    /// from production writers; the stamps below are the repro run's own.
    const G1_SENDER: &str = "1220fd4baad8bbc21b3d13fcc22ab21561129ab39d9c335fd4f7509cf26ba15f7569";
    const G1_CONSENT_GRANTED: &str = r##"{"schema_version":1,"seq":1,"recorded_at_ms":1790974662796,"record":{"kind":"room","payload":{"event":"consent_granted","sender":"1220fd4baad8bbc21b3d13fcc22ab21561129ab39d9c335fd4f7509cf26ba15f7569","granted_at":1790974662796}}}"##;
    const G3_CONSENT_REVOKED: &str = r##"{"schema_version":1,"seq":2,"recorded_at_ms":1790974663108,"record":{"kind":"room","payload":{"event":"consent_revoked","sender":"1220fd4baad8bbc21b3d13fcc22ab21561129ab39d9c335fd4f7509cf26ba15f7569","revoked_at":1700000000000}}}"##;

    fn golden_line(
        seq: u64,
        recorded_at_ms: i64,
        event: crate::domain::models::RoomEvent,
    ) -> String {
        serde_json::to_string(&crate::domain::models::JournalEntry::new(
            seq,
            crate::domain::models::JournalRecord::Room(event),
            recorded_at_ms,
        ))
        .unwrap()
    }

    /// K03b (untrust): any `Trusted` slot is revocable by `PeerId` — including a
    /// pseudonym-only or legacy-only grant that `consent_for(rap(..))` cannot see —
    /// with the bare `G3` event, every slot ends `Revoked`, a second untrust is a
    /// no-op, and a later typed `Pinned` re-grant re-trusts `rap` only.
    #[tokio::test]
    async fn k03b_sender_revocation_and_legacy_trust_bytes() {
        use crate::domain::models::{PolicyPrincipal, PrincipalKind, RoomEvent};
        use crate::domain::ports::{ConsentSlot, peer_consent_state};

        let sender = crate::domain::models::PeerId::parse(G1_SENDER).unwrap();
        let target = sender.as_str();
        let scenarios: [(&str, Vec<Option<PrincipalKind>>); 3] = [
            ("pseudonym-only", vec![Some(PrincipalKind::Pseudonymous)]),
            ("legacy-only", vec![None]),
            (
                "all-slots",
                vec![
                    Some(PrincipalKind::Pinned),
                    Some(PrincipalKind::Pseudonymous),
                    None,
                ],
            ),
        ];

        for (name, grants) in scenarios {
            let workspace = tempfile::TempDir::new().unwrap();
            let journal =
                crate::infrastructure::subagent::node_journal::NodeJournal::open_workspace(
                    workspace.path(),
                )
                .await
                .unwrap();
            for principal in &grants {
                journal
                    .append_room(RoomEvent::ConsentGranted {
                        sender: Some(sender.clone()),
                        granted_at: 5,
                        principal: *principal,
                    })
                    .await
                    .unwrap();
            }
            let load = || async {
                crate::adapters::policy::JournalConsentProjection::load_workspace(workspace.path())
                    .await
                    .unwrap()
            };
            let before = load().await;
            assert_eq!(
                peer_consent_state(&before, &sender),
                ConsentState::Trusted,
                "{name}"
            );
            assert_eq!(before.known_senders().len(), grants.len(), "{name}");
            // The reason untrust must not ask `consent_for(rap(..))`.
            let rap_view = before.consent_for(&PolicyPrincipal::rap(sender.clone()));
            match name {
                "pseudonym-only" => assert_eq!(rap_view, ConsentState::None),
                _ => assert_eq!(rap_view, ConsentState::Trusted),
            }

            let (message, revoke) =
                persist_sender_consent(workspace.path(), &[], target, false, 1_700_000_000_000)
                    .await
                    .unwrap();
            assert_eq!(
                message,
                format!("Revoked trust for {target} ({sender}). Future tasks require consent."),
                "{name}"
            );
            let revoke = revoke.unwrap_or_else(|| panic!("{name}: untrust must revoke"));
            assert_eq!(
                golden_line(2, 1790974663108, revoke),
                G3_CONSENT_REVOKED,
                "{name}"
            );

            let after = load().await;
            let cells = after.known_senders();
            assert_eq!(cells.len(), grants.len(), "{name}: revoke adds no cells");
            for (slot, peer) in &cells {
                assert_eq!(
                    after.slot_state(*slot, peer),
                    ConsentState::Revoked,
                    "{name}: {slot:?}"
                );
            }
            assert_eq!(
                peer_consent_state(&after, &sender),
                ConsentState::Revoked,
                "{name}"
            );

            let (message, again) =
                persist_sender_consent(workspace.path(), &[], target, false, 1_700_000_000_001)
                    .await
                    .unwrap();
            assert!(again.is_none(), "{name}");
            assert_eq!(
                message,
                format!("No active grant for {target} ({sender}); nothing changed."),
                "{name}"
            );

            // A later typed `Pinned` grant re-trusts the RAP principal only.
            journal
                .append_room(RoomEvent::ConsentGranted {
                    sender: Some(sender.clone()),
                    granted_at: 20,
                    principal: Some(PrincipalKind::Pinned),
                })
                .await
                .unwrap();
            let regranted = load().await;
            assert_eq!(
                regranted.consent_for(&PolicyPrincipal::rap(sender.clone())),
                ConsentState::Trusted,
                "{name}"
            );
            assert_eq!(
                regranted.consent_for(&PolicyPrincipal::Pseudonymous(sender.clone())),
                ConsentState::Revoked,
                "{name}: a pinned re-grant must not re-trust the pseudonym"
            );
            assert_eq!(
                regranted.slot_state(ConsentSlot::Pseudonymous, &sender) == ConsentState::Revoked,
                grants.contains(&Some(PrincipalKind::Pseudonymous)),
                "{name}"
            );
        }
        check_legacy_trust_bytes().await;
    }

    /// K03b (unchanged `trust` branch, D2): no production caller, no provenance
    /// invented — the emitted bytes are `G1` (`principal` absent) for a raw hex
    /// target and for a roster alias.
    async fn check_legacy_trust_bytes() {
        use base64::Engine as _;
        use sha2::{Digest, Sha256};

        let raw = tempfile::TempDir::new().unwrap();
        let (_, event) = persist_sender_consent(raw.path(), &[], G1_SENDER, true, 1790974662796)
            .await
            .unwrap();
        assert_eq!(
            golden_line(1, 1790974662796, event.unwrap()),
            G1_CONSENT_GRANTED
        );

        let handle = format!(
            "apikey:{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(Sha256::digest(b"rustain-19-18d0-r1"))
        );
        let key = Sha256::digest(handle.as_bytes());
        let pinned_peer = crate::domain::models::PeerId::from_public_key(&key).unwrap();
        assert_eq!(pinned_peer.as_str(), G1_SENDER);
        let roster = [crate::domain::models::A2aPeerSpec::new(
            "alice",
            crate::domain::models::RedactedUrl::new("https://alice.example/a2a".to_owned()),
            crate::domain::models::A2aPeerSource::Workspace,
        )
        .with_pinned_key(Some(crate::domain::models::PinnedKey::new(
            crate::domain::models::PinnedKeyAlgorithm::EdDsa,
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key),
            None,
        )))];
        let aliased = tempfile::TempDir::new().unwrap();
        let (_, event) =
            persist_sender_consent(aliased.path(), &roster, "alice", true, 1790974662796)
                .await
                .unwrap();
        let line = golden_line(1, 1790974662796, event.unwrap());
        assert_eq!(line, G1_CONSENT_GRANTED);
        assert!(!line.contains("principal"), "{line}");
    }

    /// A real `AppState` over `workspace`, composed exactly as the startup
    /// root composes it, minus the slots this test does not read. Returns the
    /// domain receiver the event bus feeds.
    pub(in crate::infrastructure::runtime) fn bridge_app_state(
        workspace: &std::path::Path,
    ) -> (
        AppState,
        tokio::sync::mpsc::UnboundedReceiver<crate::domain::events::AppEvent>,
    ) {
        use std::sync::Arc;

        use arc_swap::ArcSwap;
        use clap::Parser;

        use crate::infrastructure::runtime::event_bus::EventBus;

        let (event_bus, domain_rx) = EventBus::new(16);
        // `AppState::new` hands the receiver straight back; the bridge's
        // warnings arrive on it, exactly as the event loop sees them.
        let compose_snapshot = Arc::new(crate::infrastructure::composition::ComposeContext {
            workspace_path: workspace.to_path_buf(),
            config_dir: std::path::PathBuf::new(),
            project_context: crate::domain::models::project_context::ProjectContext::empty(),
            storage: Arc::new(crate::adapters::noop::NoOpStorage)
                as Arc<dyn crate::domain::ports::StoragePort>,
            skill_activator: Arc::new(crate::adapters::skill_activation::SkillActivator::new()),
            mcp_servers: Vec::new(),
            include_builtin_tools: true,
            domain_tx: None,
            channel_turn_tx: None,
            tool_exposure: "static-full".into(),
            assembler: "passthrough".into(),
            skill_exposure: "l1-metadata".into(),
            skill_cache: Arc::new(crate::infrastructure::skill_cache::SkillCache::new_in_memory()),
            sandbox: crate::domain::models::sandbox::SandboxSession::off(),
            sandbox_slot: Arc::new(ArcSwap::from_pointee(Arc::new(
                crate::adapters::sandbox::NoOpSandbox,
            )
                as Arc<dyn crate::domain::ports::SandboxManager>)),
            memory_slot: Arc::new(ArcSwap::from_pointee(
                Arc::new(crate::adapters::noop::NoOpMemory)
                    as Arc<dyn crate::domain::ports::MemoryPort>,
            )),
            sandbox_policy: Arc::new(tokio::sync::RwLock::new(
                crate::domain::models::sandbox::SandboxPolicy::Permissive,
            )),
            memory_write_gate: Arc::new(tokio::sync::RwLock::new(())),
            peer_topic_store: Arc::new(crate::adapters::rap::PeerTopicStore::new()),
            #[cfg(feature = "meta-search")]
            search_config: crate::domain::models::SearchConfig::default(),
            #[cfg(feature = "meta-search")]
            meta_search_engine: None,
            a2a_peers: Vec::new(),
        });
        let (app_state, domain_rx) = AppState::new(
            Arc::new(event_bus),
            domain_rx,
            crate::domain::services::approval_runtime::ApprovalRuntime::new(
                16,
                Arc::new(crate::adapters::noop::NoOpApprovalPersistence),
            ),
            Arc::new(tokio::sync::RwLock::new(
                crate::domain::models::SandboxPolicy::Permissive,
            )),
            Arc::new(crate::adapters::plan_manager::PlanManager::new(
                workspace.to_path_buf(),
            )),
            Arc::new(crate::domain::services::plan_mode_injector::DefaultPlanInjector::new()),
            Arc::new(ArcSwap::from_pointee(
                Arc::new(crate::adapters::noop::NoOpProvider)
                    as Arc<dyn crate::domain::ports::StreamingProvider>,
            )),
            Arc::new(crate::adapters::provider::ProviderRegistry::new()),
            Arc::new(crate::adapters::noop::NoOpUsageLedger),
            Arc::new(crate::adapters::budget::BudgetStateStore::new()),
            Arc::new(ArcSwap::from_pointee(
                crate::domain::models::AppConfig::default(),
            )),
            Arc::new(crate::infrastructure::runtime::agent_core::AgentCore::test_noop()),
            None,
            compose_snapshot,
            Arc::new(ArcSwap::from_pointee(Arc::new(
                crate::adapters::profile_resolver::noop::NoopProfileResolver,
            )
                as Arc<dyn crate::domain::ports::ProfileResolver>)),
            crate::adapters::cli::commands::Cli::try_parse_from(["rustain"]).expect("bare cli"),
            None,
            crate::infrastructure::telemetry::ActiveRatioWindow::new_in_memory(),
            #[cfg(feature = "meta-search")]
            None,
        );
        (app_state, domain_rx)
    }

    #[tokio::test]
    async fn untrust_unknown_sender_is_a_noop_without_creating_a_journal() {
        let workspace = tempfile::TempDir::new().unwrap();
        let sender = crate::domain::models::PeerId::from_public_key(&[12u8; 32]).unwrap();

        let (message, event) =
            persist_sender_consent(workspace.path(), &[], sender.as_str(), false, 20)
                .await
                .unwrap();

        assert!(event.is_none());
        assert!(message.contains("nothing changed"));
        assert!(!workspace.path().join(".rustain").exists());
    }

    #[test]
    fn cross_tab_retract_outcome_stays_with_the_originating_conversation() {
        use crate::adapters::tui::handlers::team_command::{
            TEAM_RETRACT_BLOCK_ID, TEAM_RETRACT_SENDING, show_team_retract,
        };
        use crate::domain::events::{TeamRetractCard, TeamRetractPreview};

        let mut tabs = crate::domain::models::tab::TabManager::default();
        let origin = tabs.active_tab().conversation.id.clone();
        tabs.create_tab();
        let card_host = tabs.active_tab().conversation.id.clone();
        let mut state = crate::adapters::tui::state::TuiState::new(120, 40);

        super::team_retract_preview_ready(
            card_host.clone(),
            &mut state,
            &mut tabs,
            origin.clone(),
            TeamRetractPreview::Card(TeamRetractCard {
                peer: "jun-dev".to_owned(),
                principal: None,
                item_id: "ri_x".to_owned(),
                task: Some("task-x".to_owned()),
                body: "card".to_owned(),
                armed: true,
            }),
        );
        let outcome_owner = state
            .decisions
            .items()
            .find_map(|item| match &item.subject {
                crate::adapters::tui::decision_queue::DecisionSubject::TeamRetract(payload) => {
                    Some(payload.conversation_id.clone())
                }
                _ => None,
            })
            .expect("the originating tab owns the decision");
        assert_eq!(outcome_owner, origin);

        show_team_retract(&mut state, TEAM_RETRACT_SENDING.to_owned());
        super::team_retract_answered(
            origin,
            &mut state,
            &mut tabs,
            outcome_owner,
            "landed".to_owned(),
            None,
        );
        assert_eq!(
            state.feedback_blocks[TEAM_RETRACT_BLOCK_ID].message,
            "landed"
        );
    }

    /// A background completion cannot write a transcript block in either tab.
    #[test]
    fn story21_8_background_thread_answer_is_dropped() {
        use crate::adapters::tui::state::ThreadAccess;
        let mut tabs = crate::domain::models::tab::TabManager::default();
        let issuing = tabs.active_tab().conversation.id.clone();
        let mut conversation = tabs.active_tab().conversation.clone();
        let mut state = TuiState::new(120, 40);
        let generation_a = super::super::thread_open::open_sent(
            &mut state,
            ThreadAccess::Writer,
            "peer",
            "ri_a",
            &issuing,
        );
        tabs.create_tab();
        let active = tabs.active_tab().conversation.id.clone();
        assert_ne!(issuing, active);
        super::super::event_loop::replace_stage_conversation(
            &mut conversation,
            &mut state,
            tabs.active_tab().conversation.clone(),
        );
        assert!(
            state.thread_inspector.is_some(),
            "the thread window is global: a tab switch does not close it"
        );
        // A's own read completes while another tab is active: it fills A's window (origin and
        // generation match) and still writes no transcript row anywhere.
        let rows_before = state.feedback_blocks.clone();
        team_thread_ready(&mut state, &issuing, generation_a, "late A", None);
        assert_eq!(state.feedback_blocks, rows_before);
        assert_eq!(state.thread_inspector.as_ref().unwrap().content, "late A");
        let generation_b = super::super::thread_open::open_sent(
            &mut state,
            ThreadAccess::Writer,
            "peer",
            "ri_b",
            &active,
        );
        assert_ne!(generation_a, generation_b);
        let before = state.feedback_blocks.clone();
        let parked = tabs
            .find_by_conversation(&issuing)
            .unwrap()
            .feedback_blocks
            .clone();
        team_thread_ready(&mut state, &issuing, generation_a, "stale A", None);
        team_thread_ready(&mut state, &issuing, generation_b, "foreign origin", None);
        team_thread_ready(&mut state, &active, generation_a, "stale generation", None);
        assert_eq!(
            state.thread_inspector.as_ref().unwrap().content,
            "  reading…"
        );
        assert_eq!(state.feedback_blocks, before);
        let tab = tabs.find_by_conversation(&issuing).unwrap();
        assert_eq!(tab.feedback_blocks, parked);
        assert!(
            !state
                .feedback_blocks
                .keys()
                .any(|id| id.starts_with("team-thread"))
        );
        assert!(
            !tab.feedback_blocks
                .keys()
                .any(|id| id.starts_with("team-thread"))
        );
        team_thread_ready(&mut state, &active, generation_b, "right tab", None);
        assert_eq!(
            state.thread_inspector.as_ref().unwrap().content,
            "right tab"
        );
    }

    #[test]
    fn story21_8_thread_completion_respects_generation_origin_and_close() {
        use super::super::thread_open::open_sent;
        use crate::adapters::tui::{presentation::reducer, state::ThreadAccess};
        let mut state = TuiState::new(120, 40);
        let old = open_sent(&mut state, ThreadAccess::Writer, "peer", "ri_x", "origin");
        let new = open_sent(&mut state, ThreadAccess::Writer, "peer", "ri_x", "origin");
        team_thread_ready(&mut state, "origin", old, "stale", None);
        team_thread_ready(&mut state, "other", new, "other origin", None);
        assert_eq!(
            state.thread_inspector.as_ref().unwrap().content,
            "  reading…"
        );
        team_thread_ready(&mut state, "origin", new, "accepted", None);
        assert_eq!(state.thread_inspector.as_ref().unwrap().content, "accepted");
        reducer::back(&mut state);
        team_thread_ready(&mut state, "origin", new, "closed", None);
        assert!(state.thread_inspector.is_none());
        assert!(state.modal_stack.top().is_none());
        assert!(!state.feedback_blocks.contains_key("team-thread"));
    }

    #[cfg(feature = "a2a")]
    #[test]
    fn story21_8_thread_refusal_fills_open_frame() {
        use crate::adapters::a2a::send::ThreadRead;
        use crate::adapters::tui::{
            handlers::team_command::render_team_thread, state::ThreadAccess,
        };
        let mut state = TuiState::new(120, 40);
        let generation = super::super::thread_open::open_sent(
            &mut state,
            ThreadAccess::Writer,
            "peer",
            "ri_x",
            "origin",
        );
        let message = render_team_thread("peer", "ri_x", &ThreadRead::NotFound, false);
        team_thread_ready(&mut state, "origin", generation, &message, None);
        assert_eq!(
            state.thread_inspector.as_ref().unwrap().content,
            "thread not found on peer's host"
        );
        assert!(!state.feedback_blocks.contains_key("team-thread"));
    }

    #[test]
    fn story21_8_sent_page_escapes_and_keeps_root_and_opened_turn() {
        use crate::adapters::tui::{state::ThreadAccess, thread_body};
        let mut state = TuiState::new(120, 40);
        let generation = super::super::thread_open::open_sent(
            &mut state,
            ThreadAccess::Writer,
            "peer",
            "ri_open",
            "origin",
        );
        let message = "thread · a\u{1b}\u{202e} · ri_root\n  another sender  ri_root\n      root\n  a\u{1b}\u{202e}  ri_mid\u{1b}\u{202e}\n      body\u{1b}\u{202e}\n  you  ri_open  [retracted 12:34]\n      opened";
        team_thread_ready(&mut state, "origin", generation, message, None);
        let page = state.thread_inspector.as_mut().unwrap();
        let expected = message
            .replace('\u{1b}', "\\u{1b}")
            .replace('\u{202e}', "\\u{202e}");
        assert_eq!(page.content, expected);
        let joined = page
            .segments
            .iter()
            .map(|s| s.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(joined.matches("\\u{1b}").count(), 4);
        assert_eq!(joined.matches("\\u{202e}").count(), 4);
        assert!(!joined.contains('\u{1b}') && !joined.contains('\u{202e}'));
        let facts = page.sent.as_ref().unwrap();
        assert!(facts.mine && facts.retracted);
        page.search.query = "no such turn".into();
        assert_eq!(thread_body::shown_turns(page), vec![true, false, true]);
        let other = thread_body::sent_page(
            "thread · peer · ri_root\n  you  ri_other  [retracted 12:34]\n      body\n  another sender  ri_open\n      body",
            "ri_open",
        );
        assert!(!other.mine && !other.retracted);
        let mine = thread_body::sent_page(
            "thread · peer · ri_root\n  you  ri_open\n      body",
            "ri_open",
        );
        assert!(mine.mine && !mine.retracted);
        let retracted_other = thread_body::sent_page(
            "thread · peer · ri_root\n  another sender  ri_open  [retracted 12:34]\n      body",
            "ri_open",
        );
        assert!(!retracted_other.mine && retracted_other.retracted);
    }

    #[tokio::test]
    async fn story21_8_unavailable_thread_read_posts_one_warning_without_frame() {
        use crate::adapters::tui::notifications::{NoticeSeverity, NoticeSource};
        let workspace = tempfile::tempdir().unwrap();
        let (app, _rx) = bridge_app_state(workspace.path());
        let mut state = TuiState::new(120, 40);
        read_team_thread(&mut state, "conv", "peer".into(), "ri_x".into(), &app);
        assert!(state.thread_inspector.is_none());
        assert!(state.modal_stack.top().is_none());
        let notices: Vec<_> = state.notifications.visible().collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].severity, NoticeSeverity::Warning);
        assert_eq!(notices[0].source, NoticeSource::Team);
        #[cfg(feature = "a2a")]
        assert!(notices[0].message.contains("no A2A send runtime"));
        #[cfg(not(feature = "a2a"))]
        assert_eq!(
            notices[0].message,
            "· `/team thread` needs the `a2a` feature; this build was compiled without it. Use a build that includes it."
        );
    }

    /// Without the `a2a` feature the board, retract and send commands each say so and what to
    /// use instead; runs only in the default (feature-off) configuration, like their producers.
    #[cfg(not(feature = "a2a"))]
    #[tokio::test]
    async fn without_a2a_board_retract_and_send_say_which_build_to_use() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _rx) = bridge_app_state(workspace.path());
        let mut state = TuiState::new(120, 40);
        team_command(&mut state, "conv", Some("board"), &app).await;
        assert_eq!(
            state.feedback_blocks["team-board"].message,
            "· `/team board` needs the `a2a` feature; this build was compiled without it. Use a build that includes it."
        );
        team_command(&mut state, "conv", Some("retract peer ri_x"), &app).await;
        assert_eq!(
            state.feedback_blocks["team-retract"].message,
            "· `/team retract` needs the `a2a` feature; this build was compiled without it. Nothing was marked. Use a build that includes it."
        );
        assert_eq!(
            crate::adapters::tui::handlers::team_command::team_send_unavailable(),
            "`/team send` needs the `a2a` feature; this build was compiled without it. Use a build that includes it."
        );
    }

    /// Story 21.1 AC4 — the board's background path is an attributed Warning
    /// notice in the store, not a hidden advisory.
    #[test]
    fn story21_1_a_background_board_answer_is_an_attributed_warning_notice() {
        use crate::adapters::tui::notifications::{NoticeSeverity, NoticeSource};

        let mut tabs = crate::domain::models::tab::TabManager::default();
        let issuing = tabs.active_tab().conversation.id.clone();
        tabs.create_tab();
        let active = tabs.active_tab().conversation.id.clone();
        let mut state = TuiState::new(120, 40);
        team_board_ready(&active, &mut state, &mut tabs, &issuing, "board".to_owned());
        let record = state
            .notifications
            .visible()
            .next()
            .expect("a visible background notice");
        assert_eq!(record.severity, NoticeSeverity::Warning);
        assert_eq!(record.source, NoticeSource::Team);
        assert_eq!(record.message, "board");
        assert_eq!(record.conversation_id.as_deref(), Some(issuing.as_str()));
        assert!(state.needs_redraw);
    }

    /// Story 19.18 `K11` (cancel half) — a cancelled session publishes
    /// nothing further. The test awaits the spawned task's handle, then
    /// `try_recv`s: ⛔ no timing wait. Positive control: an uncancelled spawn
    /// publishes exactly one `TeamThreadReady`.
    #[cfg(feature = "a2a")]
    #[tokio::test]
    async fn a_cancelled_thread_read_publishes_nothing() {
        use crate::infrastructure::runtime::event_bus::EventBus;

        struct Accepting;
        #[async_trait::async_trait]
        impl crate::domain::ports::RoomJournal for Accepting {
            async fn record_event(
                &self,
                _event: crate::domain::models::RoomEvent,
            ) -> Result<(), crate::domain::ports::RoomJournalError> {
                Ok(())
            }
        }
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = std::sync::Arc::new(crate::adapters::a2a::driver::A2aDelegationRuntime::new(
            crate::infrastructure::subagent::NodeTree::new(),
            std::sync::Arc::new(Accepting),
            tx,
        ));
        let (event_bus, mut domain_rx) = EventBus::new(16);
        let event_bus = std::sync::Arc::new(event_bus);
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        spawn_team_thread(
            runtime.clone(),
            event_bus.clone(),
            "conv".to_owned(),
            17,
            "nobody".to_owned(),
            "ri_q".to_owned(),
            cancel,
        )
        .await
        .expect("spawned read");
        assert!(
            domain_rx.try_recv().is_err(),
            "a cancelled read publishes nothing"
        );
        spawn_team_thread(
            runtime,
            event_bus,
            "conv".to_owned(),
            18,
            "nobody".to_owned(),
            "ri_q".to_owned(),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("spawned read");
        assert!(matches!(
            domain_rx.try_recv(),
            Ok(crate::domain::events::AppEvent::TeamThreadReady { generation: 18, .. })
        ));
    }

    #[test]
    fn a_background_team_send_settlement_updates_only_its_issuing_tab() {
        use crate::adapters::tui::handlers::team_command::render_team_send_summary;
        use crate::domain::models::RecipientOutcome;
        use crate::domain::models::team_send::TeamSendRow;
        use crate::domain::models::{FeedbackBlock, FeedbackLevel};

        const BLOCK_ID: &str = "team-send-12";
        let mut tabs = crate::domain::models::tab::TabManager::default();
        let issuing_conversation_id = tabs.active_tab().conversation.id.clone();
        tabs.create_tab();
        let active_conversation_id = tabs.active_tab().conversation.id.clone();
        let mut state = TuiState::new(120, 40);

        let sending_row = TeamSendRow {
            alias: "jun-dev".to_owned(),
            outcome: None,
            message_type: crate::domain::models::SemanticMessageType::Unknown,
        };
        let sending_block = FeedbackBlock {
            id: BLOCK_ID.to_owned(),
            level: FeedbackLevel::Info,
            message: render_team_send_summary(std::slice::from_ref(&sending_row)),
            seq: 0,
        };
        let issuing_tab = tabs
            .find_by_conversation_mut(&issuing_conversation_id)
            .expect("the issuing tab remains open in the background");
        issuing_tab
            .team_send_blocks
            .insert(BLOCK_ID.to_owned(), vec![sending_row.clone()]);
        issuing_tab
            .feedback_blocks
            .insert(BLOCK_ID.to_owned(), sending_block.clone());
        state
            .team_send_blocks
            .insert(BLOCK_ID.to_owned(), vec![sending_row]);
        state
            .feedback_blocks
            .insert(BLOCK_ID.to_owned(), sending_block);

        team_send_settled(
            &active_conversation_id,
            &mut state,
            &mut tabs,
            &issuing_conversation_id,
            BLOCK_ID,
            0,
            RecipientOutcome::Delivered,
        );

        assert_eq!(
            state.team_send_blocks[BLOCK_ID][0].outcome, None,
            "a settlement for a background tab must not overwrite the visible tab's row"
        );
        assert_eq!(
            state.feedback_blocks[BLOCK_ID].message, "Send · jun-dev sending…",
            "the visible Info block remains its own in-progress action"
        );
        let issuing_tab = tabs
            .find_by_conversation(&issuing_conversation_id)
            .expect("the issuing tab is retained");
        assert!(
            !issuing_tab.team_send_blocks.contains_key(BLOCK_ID),
            "a fully settled action keeps only its final block text, not its typed rows"
        );
        assert_eq!(
            issuing_tab.feedback_blocks[BLOCK_ID].level,
            FeedbackLevel::Info
        );
        assert_eq!(
            issuing_tab.feedback_blocks[BLOCK_ID].message, "Send · ● jun-dev delivered",
            "the background tab's visible Info block is updated in place"
        );
        assert!(
            state.notifications.is_empty(),
            "Focus retains the Info block; no notice (hidden or visible) is raised for it"
        );
        assert!(state.needs_redraw);
    }

    /// Story 19.25 D7 — the stored rows keep the action's type, so each
    /// settlement redraw of a `retro_request` block masks a decline as `sent`
    /// and keeps the one note, while a consultation decline stays `✗`.
    #[test]
    fn story19_25_settlement_redraw_keeps_the_retro_type_of_stored_rows() {
        use crate::adapters::tui::handlers::team_command::{
            TEAM_SEND_RETRO_NOTE, render_team_send_summary,
        };
        use crate::domain::models::team_send::TeamSendRow;
        use crate::domain::models::{
            FeedbackBlock, FeedbackLevel, RecipientOutcome, SemanticMessageType,
        };

        const BLOCK_ID: &str = "team-send-1";
        let settle = |message_type| {
            let rows: Vec<_> = ["a", "bb"]
                .into_iter()
                .map(|alias| TeamSendRow {
                    alias: alias.to_owned(),
                    outcome: None,
                    message_type,
                })
                .collect();
            let mut feedback = std::collections::BTreeMap::new();
            feedback.insert(
                BLOCK_ID.to_owned(),
                FeedbackBlock {
                    id: BLOCK_ID.to_owned(),
                    level: FeedbackLevel::Info,
                    message: render_team_send_summary(&rows),
                    seq: 0,
                },
            );
            let mut blocks = std::collections::BTreeMap::new();
            blocks.insert(BLOCK_ID.to_owned(), rows);
            let settled = settle_team_send_row(
                &mut blocks,
                &mut feedback,
                BLOCK_ID,
                1,
                RecipientOutcome::Declined,
            )
            .unwrap();
            assert!(settled.redraw);
            let first_notices = settled.notices;
            let first = feedback[BLOCK_ID].message.clone();
            let settled = settle_team_send_row(
                &mut blocks,
                &mut feedback,
                BLOCK_ID,
                0,
                RecipientOutcome::AwaitingApproval,
            )
            .unwrap();
            assert!(settled.redraw);
            assert!(settled.notices.is_empty());
            assert!(!blocks.contains_key(BLOCK_ID));
            (first, feedback[BLOCK_ID].message.clone(), first_notices)
        };
        assert_eq!(
            settle(SemanticMessageType::RetroRequest),
            (
                "Send · retro_request · a sending… · ● bb sent".to_owned(),
                "Send · retro_request · ● a sent · ● bb sent".to_owned(),
                vec![(false, TEAM_SEND_RETRO_NOTE.to_owned())],
            )
        );
        assert_eq!(
            settle(SemanticMessageType::Consultation),
            (
                "Send · consultation · a sending… · ✗ bb declined".to_owned(),
                "Send · consultation · a awaiting their approval · ✗ bb declined".to_owned(),
                vec![],
            )
        );
    }

    /// Story 19.22 review (`AC2`) — rail 3 refuses a displaced-holder send
    /// through its typed front door BEFORE any row is painted, any journal row
    /// is written or any byte is sent; the refusal names the holder.
    #[cfg(feature = "a2a")]
    #[tokio::test]
    async fn story19_22_standalone_holder_refusal_paints_no_rows() {
        use std::sync::Arc;

        use crate::adapters::a2a::client::A2aClientAdapter;
        use crate::adapters::a2a::driver::A2aDelegationRuntime;
        use crate::domain::models::{
            A2aPeerSource, A2aPeerSpec, ContentHash, JournalEntry, JournalRecord, RecordedStory,
            RedactedUrl, RoomEvent, SemanticMessageType, SendActionId, SendActionRecipient,
            StoryKey,
        };
        use crate::domain::ports::{RoomJournal, RoomJournalError};

        struct Journal {
            rows: tokio::sync::Mutex<Vec<RoomEvent>>,
            history: Vec<JournalEntry>,
        }
        #[async_trait::async_trait]
        impl RoomJournal for Journal {
            async fn record_event(&self, event: RoomEvent) -> Result<(), RoomJournalError> {
                self.rows.lock().await.push(event);
                Ok(())
            }
        }
        #[async_trait::async_trait]
        impl RoomJournalReader for Journal {
            async fn load_entries(&self) -> Result<Vec<JournalEntry>, RoomJournalError> {
                Ok(self.history.clone())
            }
        }

        // One origin per peer: an unpinned record matches any binding at the
        // same origin (19.18c `PQ2`).
        let spec = |alias: &str, origin: &str| {
            A2aPeerSpec::new(alias, RedactedUrl::from(origin), A2aPeerSource::Workspace)
        };
        let (b, c) = (
            spec("b", "http://127.0.0.2:9"),
            spec("c", "http://127.0.0.3:9"),
        );
        let (b_client, c_client) = (
            Arc::new(A2aClientAdapter::new(&b, None).unwrap()),
            Arc::new(A2aClientAdapter::new(&c, None).unwrap()),
        );
        // An earlier unpinned `story_assignment S7-07=b`, frozen exactly as
        // `record_send_action` records it.
        let journal = Arc::new(Journal {
            rows: tokio::sync::Mutex::new(Vec::new()),
            history: vec![JournalEntry::new(
                1,
                JournalRecord::Room(RoomEvent::TeamSendActionRecorded {
                    action: SendActionId::from_replay("sa-holder"),
                    recipients: vec![SendActionRecipient {
                        alias: "b".into(),
                        peer: b.alias_pseudonym(),
                        endpoint: Some(b_client.origin_digest()),
                    }],
                    message_type: SemanticMessageType::StoryAssignment,
                    subject: None,
                    body_hash: ContentHash::from_bytes([0; 32]),
                    body_bytes: 4,
                    stories: vec![RecordedStory {
                        key: StoryKey::parse("S7-07").unwrap(),
                        to: Some(0),
                    }],
                }),
                1,
            )],
        });
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = A2aDelegationRuntime::new(
            crate::infrastructure::subagent::NodeTree::new(),
            journal.clone(),
            event_tx,
        )
        .with_peer_bindings(vec![(b, b_client), (c, c_client)].into())
        .with_journal_reader(journal.clone());
        let workspace = tempfile::tempdir().unwrap();
        let (mut app_state, _domain_rx) = bridge_app_state(workspace.path());
        app_state.a2a_send = Some(Arc::new(runtime));

        let mut state = crate::adapters::tui::state::TuiState::new(120, 40);
        super::team_command(
            &mut state,
            "conv",
            Some("send --type scope_change --stories S7-07 c S7-07 deferred to Sprint 8"),
            &app_state,
        )
        .await;
        assert_eq!(
            state.feedback_blocks["team-send-1"].message,
            "story 'S7-07' was assigned to 'b' by your earlier send; address 'b' too, so the \
             change is not silent"
        );
        assert!(state.team_send_blocks.is_empty(), "no row was painted");
        assert!(
            journal.rows.lock().await.is_empty(),
            "nothing was journaled"
        );
    }

    /// Story 19.23 — an unresolvable `--holders-of` selector is refused
    /// synchronously by the resolver: no row painted, nothing journaled.
    #[cfg(feature = "a2a")]
    #[tokio::test]
    async fn story19_23_standalone_unresolvable_selector_paints_no_rows() {
        use std::sync::Arc;

        use crate::adapters::a2a::client::A2aClientAdapter;
        use crate::adapters::a2a::driver::A2aDelegationRuntime;
        use crate::domain::models::{
            A2aPeerSource, A2aPeerSpec, JournalEntry, RedactedUrl, RoomEvent,
        };
        use crate::domain::ports::{RoomJournal, RoomJournalError};

        struct Journal {
            rows: tokio::sync::Mutex<Vec<RoomEvent>>,
        }
        #[async_trait::async_trait]
        impl RoomJournal for Journal {
            async fn record_event(&self, event: RoomEvent) -> Result<(), RoomJournalError> {
                self.rows.lock().await.push(event);
                Ok(())
            }
        }
        #[async_trait::async_trait]
        impl RoomJournalReader for Journal {
            async fn load_entries(&self) -> Result<Vec<JournalEntry>, RoomJournalError> {
                Ok(Vec::new())
            }
        }

        let b = A2aPeerSpec::new(
            "b",
            RedactedUrl::from("http://127.0.0.2:9"),
            A2aPeerSource::Workspace,
        );
        let b_client = Arc::new(A2aClientAdapter::new(&b, None).unwrap());
        let journal = Arc::new(Journal {
            rows: tokio::sync::Mutex::new(Vec::new()),
        });
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = A2aDelegationRuntime::new(
            crate::infrastructure::subagent::NodeTree::new(),
            journal.clone(),
            event_tx,
        )
        .with_peer_bindings(vec![(b, b_client)].into())
        .with_journal_reader(journal.clone());
        let workspace = tempfile::tempdir().unwrap();
        let (mut app_state, _domain_rx) = bridge_app_state(workspace.path());
        app_state.a2a_send = Some(Arc::new(runtime));

        let mut state = crate::adapters::tui::state::TuiState::new(120, 40);
        super::team_command(
            &mut state,
            "conv",
            Some("send --holders-of S9-99 nobody holds this"),
            &app_state,
        )
        .await;
        assert!(
            state.feedback_blocks.contains_key("team-send-1"),
            "the refusal is shown"
        );
        assert!(state.team_send_blocks.is_empty(), "no row was painted");
        assert!(
            journal.rows.lock().await.is_empty(),
            "nothing was journaled"
        );
    }
    #[cfg(feature = "a2a")]
    #[tokio::test]
    async fn story21_8_local_sent_retract_effect_opens_item_decision_before_any_mark() {
        use crate::adapters::a2a::{egress::A2aEgress, test_fixtures::PeerFixture};
        use crate::adapters::tui::decision_queue::{DecisionSubject, RetractTarget};
        use crate::adapters::tui::presentation::{self, Surface};
        use crate::adapters::tui::state::ThreadAccess;
        use crate::domain::events::AppEvent;
        use crate::domain::models::{A2aPeerSource, A2aPeerSpec, RedactedUrl};
        use crate::domain::ports::{RoomJournal, RoomJournalReader};
        use crate::infrastructure::subagent::{NodeJournal, NodeRoomJournal, NodeTree};
        use std::sync::Arc;

        let peer = PeerFixture::plaintext().await;
        peer.answer_method(
            crate::adapters::a2a::ITEMS_LIST_METHOD,
            serde_json::json!({"items":[{"itemId":"ri_sent","state":"received"}]}),
        )
        .await;
        let workspace = tempfile::tempdir().unwrap();
        let node = Arc::new(NodeJournal::open_workspace(workspace.path()).await.unwrap());
        let room: Arc<dyn RoomJournal> = Arc::new(NodeRoomJournal::new(node.clone(), None));
        let (tx, _catalog_events) = tokio::sync::mpsc::unbounded_channel();
        let keys = tempfile::tempdir().unwrap();
        let egress = A2aEgress::compose(
            vec![A2aPeerSpec::new(
                "ada",
                RedactedUrl::from(peer.origin.as_str()),
                A2aPeerSource::Workspace,
            )],
            NodeTree::new(),
            room,
            node.clone(),
            tx,
            crate::adapters::a2a::item_capability::load_item_capability_key(Ok(keys
                .path()
                .to_path_buf())),
        )
        .unwrap();
        for (_, client) in egress.provider().peer_bindings().iter() {
            tokio::time::timeout(std::time::Duration::from_secs(20), client.await_settled())
                .await
                .expect("peer discovery settled");
        }
        let (mut app, mut events) = bridge_app_state(workspace.path());
        app.a2a_send = Some(egress.runtime().clone());
        let mut tabs = crate::domain::models::tab::TabManager::default();
        let origin = tabs.active_tab().conversation.id.clone();
        let mut state = TuiState::new(120, 40);
        let generation = crate::infrastructure::runtime::thread_open::open_sent(
            &mut state,
            ThreadAccess::Writer,
            "ada",
            "ri_sent",
            &origin,
        );
        assert!(crate::infrastructure::runtime::thread_open::fill_sent(
            &mut state,
            &origin,
            generation,
            "  you  ri_sent\n      body"
        ));
        let before = node.load_entries().await.unwrap().len();
        super::retract_sent(&mut state, &origin, "ada", "ri_sent", false, &app).await;
        let (conversation_id, preview) =
            tokio::time::timeout(std::time::Duration::from_secs(20), async {
                loop {
                    match events.recv().await {
                        Some(AppEvent::TeamRetractPreviewReady {
                            conversation_id,
                            preview,
                        }) => break (conversation_id, preview),
                        Some(_) => {}
                        None => panic!("preview event channel closed"),
                    }
                }
            })
            .await
            .expect("preview arrived");
        assert_eq!(conversation_id, origin);
        super::team_retract_preview_ready(
            origin.clone(),
            &mut state,
            &mut tabs,
            conversation_id,
            preview,
        );
        let decisions: Vec<_> = state.decisions.items().collect();
        assert_eq!(decisions.len(), 1);
        assert!(matches!(&decisions[0].subject,
            DecisionSubject::TeamRetract(payload) if matches!(&payload.target,
                RetractTarget::Item { peer, item } if peer == "ada" && item == "ri_sent")));
        assert_eq!(state.modal_stack.top().unwrap().surface, Surface::Decision);
        assert!(presentation::is_open(&state, Surface::ThreadInspector));
        assert_eq!(
            peer.calls(crate::adapters::a2a::ITEMS_LIST_METHOD)
                .await
                .len(),
            1
        );
        assert!(
            peer.calls(crate::adapters::a2a::ITEMS_RETRACT_METHOD)
                .await
                .is_empty()
        );
        assert_eq!(node.load_entries().await.unwrap().len(), before);
    }

    /// The outcome-log key of the sent thread [`sent_follow_up_frame`] opens.
    const SENT_KEY: &str = "sent:ada:ri_sent";

    /// Story `agents-thread` — a loaded local sent frame on `ada`'s `ri_sent` whose read offered
    /// `ri_turn` as the follow-up target: the frame `f` acts on.
    fn sent_follow_up_frame(state: &mut TuiState) {
        use super::super::thread_open::{fill_sent, offer_follow_up, open_sent};
        use crate::adapters::tui::state::ThreadAccess;
        let generation = open_sent(state, ThreadAccess::Writer, "ada", "ri_sent", "conv");
        assert!(fill_sent(
            state,
            "conv",
            generation,
            "thread · ada · ri_sent"
        ));
        assert!(offer_follow_up(state, "conv", generation, Some("ri_turn")));
        assert_eq!(
            crate::adapters::tui::thread_inspector::follow_up_plan(state),
            Some(("ada", "ri_sent", "ri_turn"))
        );
    }

    /// The frame's open follow-up field, holding `text`.
    fn open_follow_up_field(state: &mut TuiState, text: &str) {
        let inspector = state.thread_inspector.as_mut().expect("a sent frame");
        inspector.reply = Some(crate::adapters::tui::state::ThreadReplyField {
            field: text.into(),
            follow_up: Some("ri_turn".to_owned()),
            ..Default::default()
        });
    }

    /// The Info notices of `state`, oldest first.
    fn info_notices(state: &TuiState) -> Vec<&str> {
        use crate::adapters::tui::notifications::NoticeSeverity;
        state
            .notifications
            .records()
            .filter(|notice| notice.severity == NoticeSeverity::Info)
            .map(|notice| notice.message.as_str())
            .collect()
    }

    /// AC8/AC9 — a follow-up refused before any row (this session has no send runtime) closes
    /// the field, keeps its text under the frame's own key and logs the refusal in the receipt
    /// shape. Nothing is in flight, and with the frame on top no notice is posted.
    #[tokio::test]
    async fn agents_thread_refused_follow_up_retains_text_under_its_thread() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _rx) = bridge_app_state(workspace.path());
        let mut state = TuiState::new(120, 40);
        sent_follow_up_frame(&mut state);
        open_follow_up_field(&mut state, "please confirm");
        follow_up_sent(
            &mut state,
            "conv",
            "ada",
            "ri_sent",
            "ri_turn",
            "please confirm".to_owned(),
            false,
            &app,
        )
        .await;
        #[cfg(feature = "a2a")]
        let sentence = "· A2A send runtime is not configured for this session.";
        #[cfg(not(feature = "a2a"))]
        let sentence = crate::adapters::tui::handlers::team_command::team_send_unavailable();
        assert!(state.thread_inspector.as_ref().unwrap().reply.is_none());
        assert_eq!(
            state.thread_outcomes.retained(SENT_KEY),
            Some("please confirm")
        );
        let receipt = format!("follow-up answering ri_turn · {sentence}");
        let lines: Vec<&str> = state.thread_outcomes.lines(SENT_KEY).collect();
        assert_eq!(lines, [receipt.as_str()]);
        assert_eq!(state.feedback_blocks["team-send-1"].message, sentence);
        assert!(state.team_send_blocks.is_empty());
        assert!(state.thread_follow_ups.is_empty());
        assert!(state.notifications.is_empty());
    }

    /// AC8 (D8) — a read-only tab refuses at the moment of sending: the tab warning, nothing
    /// started, and the field keeps its text exactly as typed.
    #[tokio::test]
    async fn agents_thread_read_only_follow_up_sends_nothing_and_keeps_the_field() {
        use crate::adapters::tui::notifications::{NoticeSeverity, NoticeSource};
        let workspace = tempfile::tempdir().unwrap();
        let (app, _rx) = bridge_app_state(workspace.path());
        let mut state = TuiState::new(120, 40);
        sent_follow_up_frame(&mut state);
        open_follow_up_field(&mut state, "keep me");
        follow_up_sent(
            &mut state,
            "conv",
            "ada",
            "ri_sent",
            "ri_turn",
            "keep me".to_owned(),
            true,
            &app,
        )
        .await;
        let inspector = state.thread_inspector.as_ref().unwrap();
        let reply = inspector.reply.as_ref().expect("the field stays open");
        assert_eq!(reply.field.as_str(), "keep me");
        assert_eq!(reply.follow_up.as_deref(), Some("ri_turn"));
        let notices: Vec<_> = state.notifications.records().collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].severity, NoticeSeverity::Warning);
        assert_eq!(notices[0].source, NoticeSource::Tabs);
        assert_eq!(notices[0].message, super::super::mission_bridge::READ_ONLY);
        assert_eq!(state.team_send_next_id, 0, "no send was started");
        assert!(state.thread_follow_ups.is_empty());
        assert!(state.thread_outcomes.lines(SENT_KEY).next().is_none());
        assert_eq!(state.thread_outcomes.retained(SENT_KEY), None);
    }

    /// AC8 (D8) — a field whose frame is no longer its thread (retargeted to another sent item
    /// offering the same turn id, then closed) sends nothing: the text and the changed-thread
    /// sentence land under the original thread's key, never under the new one.
    #[tokio::test]
    async fn agents_thread_follow_up_from_a_changed_thread_sends_nothing() {
        use super::super::thread_open::{fill_sent, offer_follow_up, open_sent};
        use crate::adapters::tui::{presentation::reducer, state::ThreadAccess};
        const OTHER_KEY: &str = "sent:ada:ri_other";
        let workspace = tempfile::tempdir().unwrap();
        let (app, _rx) = bridge_app_state(workspace.path());
        let mut state = TuiState::new(120, 40);
        sent_follow_up_frame(&mut state);
        let other = open_sent(&mut state, ThreadAccess::Writer, "ada", "ri_other", "conv");
        assert!(fill_sent(
            &mut state,
            "conv",
            other,
            "thread · ada · ri_other"
        ));
        assert!(offer_follow_up(&mut state, "conv", other, Some("ri_turn")));
        follow_up_sent(
            &mut state,
            "conv",
            "ada",
            "ri_sent",
            "ri_turn",
            "first".to_owned(),
            false,
            &app,
        )
        .await;
        assert_eq!(state.thread_outcomes.retained(SENT_KEY), Some("first"));
        let lines: Vec<&str> = state.thread_outcomes.lines(SENT_KEY).collect();
        assert_eq!(lines, [FOLLOW_UP_CHANGED]);
        assert!(state.thread_outcomes.lines(OTHER_KEY).next().is_none());
        assert_eq!(state.thread_outcomes.retained(OTHER_KEY), None);
        assert_eq!(info_notices(&state), [FOLLOW_UP_CHANGED]);

        reducer::back(&mut state);
        assert!(state.thread_inspector.is_none());
        follow_up_sent(
            &mut state,
            "conv",
            "ada",
            "ri_sent",
            "ri_turn",
            "second".to_owned(),
            false,
            &app,
        )
        .await;
        assert_eq!(state.thread_outcomes.retained(SENT_KEY), Some("second"));
        let lines: Vec<&str> = state.thread_outcomes.lines(SENT_KEY).collect();
        assert_eq!(lines, [FOLLOW_UP_CHANGED, FOLLOW_UP_CHANGED]);
        assert_eq!(state.team_send_next_id, 0, "no send was started");
        assert!(state.thread_follow_ups.is_empty());
        assert!(
            !state
                .feedback_blocks
                .keys()
                .any(|id| id.starts_with("team-send"))
        );
    }

    /// AC9 (D9) — a frame follow-up's settled row is reported to its thread's outcome log in the
    /// row's own words; the typed text is retained exactly when nothing proves the peer took it;
    /// the receipt is consumed; and an Info notice is posted exactly when that thread is not the
    /// frame on top (closed, or another thread opened over it).
    #[test]
    fn agents_thread_follow_up_receipt_settles_by_outcome() {
        use super::super::thread_open::open_sent;
        use crate::adapters::tui::handlers::team_command::render_team_send_summary;
        use crate::adapters::tui::presentation::reducer;
        use crate::adapters::tui::state::{FollowUpReceipt, ThreadAccess};
        use crate::domain::models::team_send::TeamSendRow;
        use crate::domain::models::{
            FeedbackBlock, FeedbackLevel, RecipientOutcome, SemanticMessageType,
        };

        const BLOCK_ID: &str = "team-send-7";
        #[derive(Clone, Copy)]
        enum Top {
            Frame,
            Closed,
            Other,
        }
        let settle = |outcome: RecipientOutcome, top: Top| {
            let mut tabs = crate::domain::models::tab::TabManager::default();
            let conversation = tabs.active_tab().conversation.id.clone();
            let mut state = TuiState::new(120, 40);
            sent_follow_up_frame(&mut state);
            let row = TeamSendRow {
                alias: "ada".to_owned(),
                outcome: None,
                message_type: SemanticMessageType::Unknown,
            };
            state.feedback_blocks.insert(
                BLOCK_ID.to_owned(),
                FeedbackBlock {
                    id: BLOCK_ID.to_owned(),
                    level: FeedbackLevel::Info,
                    message: render_team_send_summary(std::slice::from_ref(&row)),
                    seq: 0,
                },
            );
            state
                .team_send_blocks
                .insert(BLOCK_ID.to_owned(), vec![row]);
            let draft = state.thread_outcomes.stamp_send(SENT_KEY);
            state.thread_follow_ups.insert(
                BLOCK_ID.to_owned(),
                FollowUpReceipt {
                    peer: "ada".to_owned(),
                    key: SENT_KEY.to_owned(),
                    turn: "ri_turn".to_owned(),
                    text: "typed text".to_owned(),
                    draft,
                },
            );
            match top {
                Top::Frame => {}
                Top::Closed => {
                    reducer::back(&mut state);
                }
                Top::Other => {
                    open_sent(
                        &mut state,
                        ThreadAccess::Writer,
                        "ada",
                        "ri_other",
                        &conversation,
                    );
                }
            }
            team_send_settled(
                &conversation,
                &mut state,
                &mut tabs,
                &conversation,
                BLOCK_ID,
                0,
                outcome,
            );
            state
        };
        let cases = [
            (RecipientOutcome::Delivered, false),
            (RecipientOutcome::Declined, true),
            (RecipientOutcome::AwaitingApproval, false),
            (RecipientOutcome::AcceptedWithoutItem, false),
            (RecipientOutcome::Unreachable { cause: None }, true),
            (RecipientOutcome::NoUsableAnswer, true),
            (RecipientOutcome::NotSent, true),
            (
                RecipientOutcome::AskedQuestion {
                    task_id: "task-q".to_owned(),
                },
                true,
            ),
        ];
        for (outcome, keeps) in cases {
            let summary = render_team_send_summary(&[TeamSendRow {
                alias: "ada".to_owned(),
                outcome: Some(outcome.clone()),
                message_type: SemanticMessageType::Unknown,
            }]);
            assert!(summary.starts_with("Send · ") && summary.contains("ada"));
            let line = format!("follow-up answering ri_turn · {summary}");
            for top in [Top::Frame, Top::Closed, Top::Other] {
                let state = settle(outcome.clone(), top);
                assert_eq!(
                    state.feedback_blocks[BLOCK_ID].message, summary,
                    "the receipt speaks the settled row's own words: {outcome:?}"
                );
                let lines: Vec<&str> = state.thread_outcomes.lines(SENT_KEY).collect();
                assert_eq!(lines, [line.as_str()], "{outcome:?}");
                assert_eq!(
                    state.thread_outcomes.retained(SENT_KEY),
                    keeps.then_some("typed text"),
                    "{outcome:?}"
                );
                assert!(state.thread_follow_ups.is_empty(), "{outcome:?}");
                assert!(!state.team_send_blocks.contains_key(BLOCK_ID));
                let expected: Vec<&str> = match top {
                    Top::Frame => Vec::new(),
                    Top::Closed | Top::Other => vec![line.as_str()],
                };
                assert_eq!(info_notices(&state), expected, "{outcome:?}");
            }
        }
    }

    /// A frame follow-up of `text` on [`sent_follow_up_frame`]'s thread whose `block` row is in
    /// flight, recorded exactly as [`follow_up_sent`] records a started one.
    fn follow_up_in_flight(state: &mut TuiState, block: &str, text: &str) {
        use crate::adapters::tui::handlers::team_command::render_team_send_summary;
        use crate::adapters::tui::state::FollowUpReceipt;
        use crate::domain::models::team_send::TeamSendRow;
        use crate::domain::models::{FeedbackBlock, FeedbackLevel, SemanticMessageType};
        let row = TeamSendRow {
            alias: "ada".to_owned(),
            outcome: None,
            message_type: SemanticMessageType::Unknown,
        };
        state.feedback_blocks.insert(
            block.to_owned(),
            FeedbackBlock {
                id: block.to_owned(),
                level: FeedbackLevel::Info,
                message: render_team_send_summary(std::slice::from_ref(&row)),
                seq: 0,
            },
        );
        state.team_send_blocks.insert(block.to_owned(), vec![row]);
        let draft = state.thread_outcomes.stamp_send(SENT_KEY);
        state.thread_follow_ups.insert(
            block.to_owned(),
            FollowUpReceipt {
                peer: "ada".to_owned(),
                key: SENT_KEY.to_owned(),
                turn: "ri_turn".to_owned(),
                text: text.to_owned(),
                draft,
            },
        );
    }

    /// AC9 (D9) — a failed follow-up's text is restored only while it is still its thread's
    /// newest draft: a late failure never destroys text retained after it, and two follow-ups
    /// settling out of order keep the newer one. The simple failure still restores.
    #[test]
    fn agents_thread_a_late_failed_receipt_never_replaces_a_newer_draft() {
        use crate::adapters::tui::presentation::reducer;
        use crate::domain::models::RecipientOutcome;
        let mut tabs = crate::domain::models::tab::TabManager::default();
        let conversation = tabs.active_tab().conversation.id.clone();
        let mut settle = |state: &mut TuiState, block: &str, outcome: RecipientOutcome| {
            team_send_settled(
                &conversation,
                state,
                &mut tabs,
                &conversation,
                block,
                0,
                outcome,
            );
            assert!(!state.thread_follow_ups.contains_key(block), "consumed");
        };

        // A is sent; the operator writes B and releases the frame (B is retained); A then
        // settles `declined`: B stays for the next field.
        let mut state = TuiState::new(120, 40);
        sent_follow_up_frame(&mut state);
        follow_up_in_flight(&mut state, "team-send-1", "A");
        open_follow_up_field(&mut state, "B");
        reducer::back(&mut state);
        assert_eq!(state.thread_outcomes.retained(SENT_KEY), Some("B"));
        settle(&mut state, "team-send-1", RecipientOutcome::Declined);
        assert_eq!(state.thread_outcomes.retained(SENT_KEY), Some("B"));
        assert_eq!(state.thread_outcomes.lines(SENT_KEY).count(), 1, "receipt");

        // Two follow-ups in flight settle out of order: B fails first, A after it.
        let mut state = TuiState::new(120, 40);
        sent_follow_up_frame(&mut state);
        follow_up_in_flight(&mut state, "team-send-1", "A");
        follow_up_in_flight(&mut state, "team-send-2", "B");
        settle(
            &mut state,
            "team-send-2",
            RecipientOutcome::Unreachable { cause: None },
        );
        assert_eq!(state.thread_outcomes.retained(SENT_KEY), Some("B"));
        settle(&mut state, "team-send-1", RecipientOutcome::NoUsableAnswer);
        assert_eq!(state.thread_outcomes.retained(SENT_KEY), Some("B"));
        // B delivered, A fails after it: no stale A waits for the next field.
        let mut state = TuiState::new(120, 40);
        sent_follow_up_frame(&mut state);
        follow_up_in_flight(&mut state, "team-send-1", "A");
        follow_up_in_flight(&mut state, "team-send-2", "B");
        settle(&mut state, "team-send-2", RecipientOutcome::Delivered);
        settle(&mut state, "team-send-1", RecipientOutcome::Declined);
        assert_eq!(state.thread_outcomes.retained(SENT_KEY), None);
        assert_eq!(state.thread_outcomes.lines(SENT_KEY).count(), 2, "receipts");

        // Unchanged: in order, each failure restores; the newer text is the one kept.
        let mut state = TuiState::new(120, 40);
        sent_follow_up_frame(&mut state);
        follow_up_in_flight(&mut state, "team-send-1", "A");
        settle(&mut state, "team-send-1", RecipientOutcome::Declined);
        assert_eq!(state.thread_outcomes.retained(SENT_KEY), Some("A"));
        follow_up_in_flight(&mut state, "team-send-2", "B");
        settle(&mut state, "team-send-2", RecipientOutcome::NotSent);
        assert_eq!(state.thread_outcomes.retained(SENT_KEY), Some("B"));
    }

    /// AC9/AC10 (NT-01) — a failure of an older follow-up never resurfaces behind or after a
    /// newer one: it is dropped while a newer non-empty field is open on its thread, a newer
    /// send retires whatever it left retained, and the next `f` pre-fills only the newest text
    /// the peer did not take. Another thread's field or send never shields or retires it.
    #[test]
    fn agents_thread_an_older_failure_never_prefills_after_a_newer_follow_up() {
        use super::super::thread_open::{fill_sent, offer_follow_up, open_sent};
        use crate::adapters::tui::keymap::{Host, Key};
        use crate::adapters::tui::state::ThreadAccess;
        use crate::adapters::tui::thread_inspector::on_key;
        use crate::domain::models::RecipientOutcome;
        let mut tabs = crate::domain::models::tab::TabManager::default();
        let conversation = tabs.active_tab().conversation.id.clone();
        let mut settle = |state: &mut TuiState, block: &str, outcome: RecipientOutcome| {
            team_send_settled(
                &conversation,
                state,
                &mut tabs,
                &conversation,
                block,
                0,
                outcome,
            );
        };
        // `Enter` on the open field as `follow_up_sent` starts it: the field closes and the
        // send is stamped.
        let submit = |state: &mut TuiState, block: &str| {
            let inspector = state.thread_inspector.as_mut().expect("a sent frame");
            let reply = inspector.reply.take().expect("an open field");
            follow_up_in_flight(state, block, reply.field.as_str());
        };
        // The text the next `f` pre-fills (the field is closed again afterwards).
        let next_f = |state: &mut TuiState| {
            on_key(state, Key::Char('f'), Host::Local, None);
            let inspector = state.thread_inspector.as_mut().expect("a sent frame");
            let reply = inspector.reply.take().expect("`f` opened the field");
            reply.field.as_str().to_owned()
        };
        let fresh = || {
            let mut state = TuiState::new(120, 40);
            sent_follow_up_frame(&mut state);
            state
        };

        for cleared in [
            RecipientOutcome::Delivered,
            RecipientOutcome::AcceptedWithoutItem,
            RecipientOutcome::AwaitingApproval,
        ] {
            // A in flight; B typed in a new field; A fails behind it; B is sent and taken.
            let mut state = fresh();
            follow_up_in_flight(&mut state, "team-send-1", "A");
            open_follow_up_field(&mut state, "B");
            settle(&mut state, "team-send-1", RecipientOutcome::Declined);
            assert_eq!(
                state.thread_outcomes.retained(SENT_KEY),
                None,
                "{cleared:?}"
            );
            submit(&mut state, "team-send-2");
            settle(&mut state, "team-send-2", cleared.clone());
            assert_eq!(next_f(&mut state), "", "{cleared:?}");
            // The newer field still empty when A fails: A waits behind it, and B's send
            // retires it.
            let mut state = fresh();
            follow_up_in_flight(&mut state, "team-send-1", "A");
            open_follow_up_field(&mut state, "");
            settle(&mut state, "team-send-1", RecipientOutcome::NoUsableAnswer);
            assert_eq!(state.thread_outcomes.retained(SENT_KEY), Some("A"));
            open_follow_up_field(&mut state, "B");
            submit(&mut state, "team-send-2");
            assert_eq!(
                state.thread_outcomes.retained(SENT_KEY),
                None,
                "{cleared:?}"
            );
            settle(&mut state, "team-send-2", cleared.clone());
            assert_eq!(next_f(&mut state), "", "{cleared:?}");
            // B sent and taken first, A fails after it.
            let mut state = fresh();
            follow_up_in_flight(&mut state, "team-send-1", "A");
            open_follow_up_field(&mut state, "B");
            submit(&mut state, "team-send-2");
            settle(&mut state, "team-send-2", cleared.clone());
            settle(&mut state, "team-send-1", RecipientOutcome::Declined);
            assert_eq!(next_f(&mut state), "", "{cleared:?}");
        }

        // Control: A fails behind the open B, then B fails too: B is what `f` offers.
        let mut state = fresh();
        follow_up_in_flight(&mut state, "team-send-1", "A");
        open_follow_up_field(&mut state, "B");
        settle(&mut state, "team-send-1", RecipientOutcome::NoUsableAnswer);
        submit(&mut state, "team-send-2");
        settle(&mut state, "team-send-2", RecipientOutcome::Declined);
        assert_eq!(next_f(&mut state), "B");
        // B sent, then A fails, then B fails: B wins.
        let mut state = fresh();
        follow_up_in_flight(&mut state, "team-send-1", "A");
        open_follow_up_field(&mut state, "B");
        submit(&mut state, "team-send-2");
        settle(&mut state, "team-send-1", RecipientOutcome::Declined);
        assert_eq!(state.thread_outcomes.retained(SENT_KEY), None);
        settle(
            &mut state,
            "team-send-2",
            RecipientOutcome::Unreachable { cause: None },
        );
        assert_eq!(next_f(&mut state), "B");

        // Two threads are independent: a field open on, and a follow-up sent from, another
        // thread neither drops nor retires this thread's failed text.
        let mut state = fresh();
        follow_up_in_flight(&mut state, "team-send-1", "A");
        let other = open_sent(&mut state, ThreadAccess::Writer, "ada", "ri_other", "conv");
        assert!(fill_sent(
            &mut state,
            "conv",
            other,
            "thread · ada · ri_other"
        ));
        assert!(offer_follow_up(&mut state, "conv", other, Some("ri_turn")));
        let other_key = state.thread_inspector.as_ref().unwrap().outcome_key();
        open_follow_up_field(&mut state, "other draft");
        settle(&mut state, "team-send-1", RecipientOutcome::Declined);
        assert_eq!(state.thread_outcomes.retained(SENT_KEY), Some("A"));
        state.thread_outcomes.stamp_send(&other_key);
        assert_eq!(state.thread_outcomes.retained(SENT_KEY), Some("A"));
        assert_eq!(state.thread_outcomes.retained(&other_key), None);
        let field = state.thread_inspector.as_ref().unwrap().reply.as_ref();
        assert_eq!(field.map(|reply| reply.field.as_str()), Some("other draft"));
    }

    /// AC7/AC9 — a follow-up refused in the thread of `(p, q:r)` files its text and receipt under
    /// that thread alone, never under `(p:q, r)` (which a plain `sent:{peer}:{item}` key named
    /// identically): the other thread's field opens empty and its log stays empty.
    #[tokio::test]
    async fn agents_thread_follow_up_retention_and_receipts_never_cross_colliding_threads() {
        use super::super::thread_open::{fill_sent, offer_follow_up, open_sent};
        use crate::adapters::tui::state::ThreadAccess;
        let workspace = tempfile::tempdir().unwrap();
        let (app, _rx) = bridge_app_state(workspace.path());
        let mut state = TuiState::new(120, 40);
        let open = |state: &mut TuiState, peer: &str, item: &str| {
            let generation = open_sent(state, ThreadAccess::Writer, peer, item, "conv");
            assert!(fill_sent(state, "conv", generation, "thread"));
            assert!(offer_follow_up(state, "conv", generation, Some("ri_turn")));
            state.thread_inspector.as_ref().unwrap().outcome_key()
        };
        let first = open(&mut state, "p", "q:r");
        open_follow_up_field(&mut state, "only for p's q:r");
        follow_up_sent(
            &mut state,
            "conv",
            "p",
            "q:r",
            "ri_turn",
            "only for p's q:r".to_owned(),
            false,
            &app,
        )
        .await;
        assert_eq!(
            state.thread_outcomes.retained(&first),
            Some("only for p's q:r")
        );
        assert_eq!(state.thread_outcomes.lines(&first).count(), 1);
        let second = open(&mut state, "p:q", "r");
        assert_ne!(first, second);
        assert_eq!(state.thread_outcomes.retained(&second), None);
        assert!(state.thread_outcomes.lines(&second).next().is_none());
    }

    /// AC8 `M19` — the frame's follow-up and the typed `/team followup` arm are one send path:
    /// refused the same way (no send runtime), they paint the same `team-send-N` block text and
    /// start no rows.
    #[tokio::test]
    async fn agents_thread_frame_and_typed_followup_share_one_send_path() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _rx) = bridge_app_state(workspace.path());
        let mut state = TuiState::new(120, 40);
        let started = start_followup(
            &mut state,
            "conv",
            &app,
            "ada".to_owned(),
            "ri_turn".to_owned(),
            "hello there".to_owned(),
        )
        .await;
        team_command(
            &mut state,
            "conv",
            Some("followup ada ri_turn hello there"),
            &app,
        )
        .await;
        #[cfg(feature = "a2a")]
        let sentence = "· A2A send runtime is not configured for this session.";
        #[cfg(not(feature = "a2a"))]
        let sentence = crate::adapters::tui::handlers::team_command::team_send_unavailable();
        assert_eq!(started, FollowupStart::Refused(sentence.to_owned()));
        let frame = &state.feedback_blocks["team-send-1"];
        let typed = &state.feedback_blocks["team-send-2"];
        assert_eq!(frame.message, sentence);
        assert_eq!((&typed.message, typed.level), (&frame.message, frame.level));
        assert!(state.team_send_blocks.is_empty());
        assert!(state.thread_follow_ups.is_empty());
    }
}

/// Story 19.14 `AC2`/`AC4`/`AC5` — the credential, the typed refusals, and the
/// secret's absence, through the `/team send` front door.
///
/// Front door: `A2aEgress::compose` → `egress.runtime()` →
/// `send::deliver_text` → `render_team_send_summary` — the calls `team_command`'s
/// send arm makes, minus its `TuiState`/`AppState` shell (the nearest
/// test-visible production seam).
///
/// ⛔ Forbidden bypasses, none used here: a hand-built
/// `A2aDelegationRuntime::with_peer_bindings` around a hand-constructed adapter,
/// any fake `A2aTaskTransport`, or calling `post_jsonrpc`/`TaskClient` directly.
#[cfg(all(test, feature = "a2a"))]
mod credential_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use serial_test::serial;
    use tokio::sync::Mutex;
    use tokio_util::sync::CancellationToken;
    use tracing_test::traced_test;

    use crate::adapters::a2a::egress::A2aEgress;
    use crate::adapters::a2a::send::deliver_text;
    use crate::adapters::a2a::test_fixtures::{
        PeerFixture, RpcAnswer, TestLeaf, Validity, leaf_issued_by, self_signed_leaf, test_ca,
        write_pem,
    };
    use crate::adapters::tui::handlers::team_command::{render_team_send_summary, send_notices};
    use crate::domain::events::AppEvent;
    use crate::domain::models::team_send::TeamSendRow;
    use crate::domain::models::{
        A2aPeerSource, A2aPeerSpec, CapabilityId, RecipientOutcome, RedactedUrl, RejectReason,
        RoomEvent,
    };
    use crate::domain::ports::{CapabilityProvider, RoomJournal, RoomJournalError};
    use crate::infrastructure::subagent::NodeTree;

    const SETTLE: Duration = Duration::from_secs(20);

    /// Records every row the send path makes durable.
    ///
    /// `tokio::sync::Mutex`, not `std::sync`: the journal port is async.
    #[derive(Default)]
    struct RecordingJournal(Mutex<Vec<RoomEvent>>);

    impl RecordingJournal {
        async fn rows(&self) -> Vec<RoomEvent> {
            self.0.lock().await.clone()
        }
    }

    #[async_trait]
    impl RoomJournal for RecordingJournal {
        async fn record_event(&self, event: RoomEvent) -> Result<(), RoomJournalError> {
            self.0.lock().await.push(event);
            Ok(())
        }
    }

    #[async_trait]
    impl crate::domain::ports::RoomJournalReader for RecordingJournal {
        async fn load_entries(
            &self,
        ) -> Result<Vec<crate::domain::models::JournalEntry>, RoomJournalError> {
            Ok(Vec::new())
        }

        async fn latest_seq(&self) -> Result<u64, RoomJournalError> {
            Ok(0)
        }
    }

    /// ⚠ Edition 2024 makes `set_var` `unsafe` and it is process-global, so every
    /// test here owns a UNIQUE variable name and runs `#[serial]`.
    fn export(name: &str, value: &str) {
        // SAFETY: `#[serial]` serializes these tests, and each owns a variable
        // name no other test touches.
        unsafe { std::env::set_var(name, value) };
    }

    fn unexport(name: &str) {
        // SAFETY: as above.
        unsafe { std::env::remove_var(name) };
    }

    struct Harness {
        egress: A2aEgress,
        journal: Arc<RecordingJournal>,
    }

    impl Harness {
        async fn compose(peers: Vec<A2aPeerSpec>) -> Self {
            let journal = Arc::new(RecordingJournal::default());
            let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
            // Story 19.18c: a production-shaped `Ready` key from a throwaway
            // store — these keystones are about credentials, not capabilities.
            let keys = tempfile::tempdir().expect("item capability key dir");
            let egress = A2aEgress::compose(
                peers,
                NodeTree::new(),
                journal.clone() as Arc<dyn RoomJournal>,
                journal.clone(),
                event_tx,
                crate::adapters::a2a::item_capability::load_item_capability_key(Ok(keys
                    .path()
                    .to_path_buf())),
            )
            .expect("compose must survive an unset variable and an unloadable anchor");
            for (_, client) in egress.provider().peer_bindings().iter() {
                tokio::time::timeout(SETTLE, client.await_settled())
                    .await
                    .expect("boot card fetch settled");
            }
            Self { egress, journal }
        }

        /// The delivery seam production settles independently for each recipient.
        async fn send(&self, alias: &str, text: &str) -> RecipientOutcome {
            deliver_text(self.egress.runtime(), alias, text, None, None).await
        }

        async fn rejected_rows(&self) -> Vec<String> {
            self.journal
                .rows()
                .await
                .into_iter()
                .filter_map(|row| match row {
                    RoomEvent::RemoteEnvelopeRejected {
                        reason: RejectReason::Policy { detail },
                        ..
                    } => Some(detail),
                    _ => None,
                })
                .collect()
        }

        async fn dispatched_rows(&self) -> usize {
            self.journal
                .rows()
                .await
                .into_iter()
                .filter(|row| matches!(row, RoomEvent::RemoteEnvelopeDispatched { .. }))
                .count()
        }
    }

    fn unreachable_cause(alias: &str, outcome: RecipientOutcome) -> String {
        let RecipientOutcome::Unreachable { cause: Some(cause) } = outcome.clone() else {
            panic!("a refusal must retain its typed, operator-safe cause: {outcome:?}");
        };
        let row = TeamSendRow {
            alias: alias.to_owned(),
            outcome: Some(outcome),
            message_type: crate::domain::models::SemanticMessageType::Unknown,
        };
        assert_eq!(
            render_team_send_summary(std::slice::from_ref(&row)),
            format!("Send · ⚠ {alias} unreachable")
        );
        assert_eq!(
            send_notices(&row, true),
            vec![(true, format!("{alias} unreachable: {}", cause.as_str()))]
        );
        cause.as_str().to_owned()
    }

    fn peer(alias: &str, origin: &str) -> A2aPeerSpec {
        A2aPeerSpec::new(alias, RedactedUrl::from(origin), A2aPeerSource::Workspace)
    }

    /// `AC2(a)(d)(e)` and the "read the credential in `new`" mutant, in one
    /// fixture: the variable is exported **after** `compose` and its value
    /// **changes between two sends**, and a recording server compares.
    #[tokio::test]
    #[serial]
    async fn the_credential_is_read_per_rpc_so_a_rotated_key_takes_effect_on_the_next_send() {
        const VAR: &str = "RUSTAIN_19_14_PER_RPC_KEY";
        unexport(VAR);
        let fixture = PeerFixture::plaintext().await;
        let harness = Harness::compose(vec![
            peer("rotator", &fixture.origin).with_auth(Some(VAR.to_owned())),
        ])
        .await;

        // (e) A peer whose variable is unexported still composes AND still
        // discovers its card: the boot GET is unauthenticated.
        assert_eq!(
            harness
                .egress
                .provider()
                .discover()
                .await
                .expect("discover")
                .len(),
            1,
            "an unexported credential must not remove the peer from the catalogue"
        );

        export(VAR, "first-value");
        assert_eq!(
            harness.send("rotator", "one").await,
            RecipientOutcome::AcceptedWithoutItem,
            "the fixture's first answer accepts without an item id"
        );
        export(VAR, "second-value");
        let _ = harness.send("rotator", "two").await;
        unexport(VAR);

        assert_eq!(
            fixture.api_keys_seen().await,
            vec!["first-value".to_owned(), "second-value".to_owned()],
            "the value is read on EVERY call; a constructor read or any cache \
             would send `first-value` twice"
        );
        assert_eq!(harness.dispatched_rows().await, 2);
    }

    /// `AC2(b)` + `AC2(c)`: the card GET carries no credential, and the order
    /// anchor → card producer → credential is asserted **as an order** — a pinned
    /// peer with a bad JWS never reaches the POST, so the credential is never
    /// presented to a card rustain refused to trust.
    #[tokio::test]
    #[serial]
    async fn the_card_get_is_unauthenticated_and_a_failed_card_pin_stops_the_credential() {
        const VAR: &str = "RUSTAIN_19_14_CARD_ORDER_KEY";
        export(VAR, "never-sent");
        let fixture = PeerFixture::plaintext().await;
        // A pin whose key cannot have signed the fixture's unsigned card.
        let pinned = crate::domain::models::PinnedKey::new(
            crate::domain::models::PinnedKeyAlgorithm::EdDsa,
            base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, [3u8; 32]),
            None,
        );
        let harness = Harness::compose(vec![
            peer("pinned", &fixture.origin)
                .with_auth(Some(VAR.to_owned()))
                .with_pinned_key(Some(pinned)),
        ])
        .await;

        let message = unreachable_cause("pinned", harness.send("pinned", "hello").await);
        unexport(VAR);

        let requests = fixture.requests().await;
        assert!(
            requests
                .iter()
                .any(|request| request.path == "/.well-known/agent-card.json"),
            "the boot card GET must have happened for this order to mean anything"
        );
        assert!(
            requests.iter().all(|request| request.api_key.is_none()),
            "⛔ the unauthenticated card GET must carry no credential"
        );
        assert!(
            fixture.posts().await.is_empty(),
            "⛔ zero POSTs: an unverified card producer stops the send before the \
             credential could be presented"
        );
        assert!(
            message.contains("is configured but its AgentCard is not cached"),
            "a JWS pin failure is not an anchor failure and keeps CardNotCached: {message}"
        );
        assert_eq!(harness.rejected_rows().await.len(), 1);
        assert_eq!(harness.dispatched_rows().await, 0);
    }

    /// `AC2(f)` / `AC4(a′)`: a credentialed peer whose card names **another
    /// origin** — here the same host on a different port — gets no request at
    /// all. This is the leak `A29` closes: without origin binding the key
    /// follows the card.
    #[tokio::test]
    #[serial]
    async fn a_card_naming_another_origin_receives_no_request_and_refuses_by_name() {
        const VAR: &str = "RUSTAIN_19_14_OUT_OF_SCOPE_KEY";
        export(VAR, "must-not-travel");
        let roster = PeerFixture::plaintext().await;
        let elsewhere = PeerFixture::plaintext().await;
        roster
            .serve_endpoint(&format!("{}/", elsewhere.origin))
            .await;
        let harness = Harness::compose(vec![
            peer("wanderer", &roster.origin).with_auth(Some(VAR.to_owned())),
        ])
        .await;

        let message = unreachable_cause("wanderer", harness.send("wanderer", "hello").await);
        unexport(VAR);

        assert_eq!(
            message,
            format!(
                "wanderer's card sends requests to another host; its credential is only \
                 sent to {}",
                roster.origin
            )
        );
        assert_eq!(
            elsewhere.accepted_connections(),
            0,
            "⛔ the other origin must receive NOTHING — not even a connection"
        );
        assert_eq!(
            harness.rejected_rows().await.len(),
            1,
            "exactly one durable rejection row for the failed send"
        );
    }

    /// `AC2(f)` on the **model rail**: the origin check lives in `post_jsonrpc`,
    /// so `A2aProvider::invoke` inherits it. Placing the check in the
    /// JSON-RPC transport would leave this rail leaking.
    #[tokio::test]
    #[serial]
    async fn the_model_rail_also_refuses_a_card_that_names_another_origin() {
        const VAR: &str = "RUSTAIN_19_14_PROVIDER_SCOPE_KEY";
        export(VAR, "must-not-travel");
        let roster = PeerFixture::plaintext().await;
        let elsewhere = PeerFixture::plaintext().await;
        roster
            .serve_endpoint(&format!("{}/", elsewhere.origin))
            .await;
        let harness = Harness::compose(vec![
            peer("modelpeer", &roster.origin).with_auth(Some(VAR.to_owned())),
        ])
        .await;

        let error = harness
            .egress
            .provider()
            .invoke(
                &CapabilityId {
                    protocol: "a2a".to_owned(),
                    server: "modelpeer".to_owned(),
                    tool: "scan".to_owned(),
                },
                serde_json::json!({ "message": "hello" }),
                CancellationToken::new(),
            )
            .await
            .expect_err("an out-of-scope endpoint must refuse on the model rail too")
            .to_string();
        unexport(VAR);

        assert!(
            error.contains("modelpeer's card sends requests to another host"),
            "the provider rail surfaces the same typed refusal: {error}"
        );
        assert_eq!(
            elsewhere.accepted_connections(),
            0,
            "⛔ zero requests on the other origin, on this rail too"
        );
    }

    /// `AC4(a)` form 1, `AC4(e)`, and `AC4(g)`: a peer whose variable is absent
    /// refuses locally with no I/O and leaves exactly one rejection row.
    #[tokio::test]
    #[serial]
    async fn a_missing_variable_refuses_by_name_without_any_request() {
        const VAR: &str = "RUSTAIN_19_14_MISSING_KEY";
        unexport(VAR);
        let fixture = PeerFixture::plaintext().await;
        let harness = Harness::compose(vec![
            peer("keyless", &fixture.origin).with_auth(Some(VAR.to_owned())),
        ])
        .await;

        let message = unreachable_cause("keyless", harness.send("keyless", "hello").await);

        assert_eq!(
            message,
            "no credential for keyless: set the env var named in its auth field"
        );
        assert!(
            !message.contains("401") && !message.contains(VAR),
            "⛔ no bare status, and ⛔ never the variable's name: {message}"
        );
        assert!(
            fixture.posts().await.is_empty(),
            "the refusal is local: ⛔ no connection is opened to discover it"
        );
        assert_eq!(harness.rejected_rows().await.len(), 1);
    }

    /// `AC4(a)` form 2: an **auth-less** peer answered 401 gets the form that
    /// tells the operator to add the field. ⛔ Never `A2A peer returned HTTP 401`
    /// — the exact symptom `DF-18-8-A2A-CLIENT-CREDENTIAL` recorded.
    #[tokio::test]
    #[serial]
    async fn an_auth_less_peer_answered_401_is_told_to_add_an_auth_field() {
        let fixture = PeerFixture::plaintext().await;
        let harness = Harness::compose(vec![peer("unconfigured", &fixture.origin)]).await;
        fixture.answer_with(RpcAnswer::Status(401)).await;

        let message =
            unreachable_cause("unconfigured", harness.send("unconfigured", "hello").await);

        assert_eq!(
            message,
            "no credential configured for unconfigured: add an auth field naming the \
             env var that holds its key"
        );
        assert!(
            !message.contains("401") && !message.contains("FIXTURE-SERVER-TEXT"),
            "⛔ no bare status and ⛔ no server-supplied text: {message}"
        );
        assert_eq!(harness.rejected_rows().await.len(), 1);
        assert_eq!(harness.dispatched_rows().await, 1);
    }

    /// `AC4(b)` form 3 + `AC4(f)`: a present credential the server rejects. The
    /// discarded 401 body carries a sentinel that must not appear anywhere.
    #[tokio::test]
    #[serial]
    async fn a_rejected_credential_says_so_without_the_status_or_the_server_text() {
        const VAR: &str = "RUSTAIN_19_14_REJECTED_KEY";
        export(VAR, "wrong-secret");
        let fixture = PeerFixture::plaintext().await;
        let harness = Harness::compose(vec![
            peer("picky", &fixture.origin).with_auth(Some(VAR.to_owned())),
        ])
        .await;
        fixture.answer_with(RpcAnswer::Status(403)).await;

        let message = unreachable_cause("picky", harness.send("picky", "hello").await);
        unexport(VAR);

        assert_eq!(message, "picky rejected this credential");
        assert!(
            !message.contains("403") && !message.contains("FIXTURE-SERVER-TEXT"),
            "⛔ never the status, ⛔ never the peer's own words: {message}"
        );
        assert!(
            harness
                .rejected_rows()
                .await
                .iter()
                .all(|row| !row.contains("FIXTURE-SERVER-TEXT")),
            "the journal detail must not carry server text either"
        );
        assert_eq!(harness.rejected_rows().await.len(), 1);
        assert_eq!(harness.dispatched_rows().await, 1);
    }

    /// `AC4(d)` precedence, fixture (i): an anchor failure **and** an unset
    /// variable are both present; the anchor is reported. Reversing the order —
    /// checking the variable before the retained boot cause — renders form 1
    /// instead. `AC4(g)`: the retained-cause path writes exactly one row and
    /// ⛔ no `Dispatched`.
    #[tokio::test]
    #[serial]
    async fn an_anchor_failure_outranks_a_missing_credential_and_writes_one_row() {
        const VAR: &str = "RUSTAIN_19_14_PRECEDENCE_KEY";
        unexport(VAR);
        let ca = test_ca("19-14 precedence CA", Validity::Current);
        let other = test_ca("19-14 precedence other CA", Validity::Current);
        let leaf = leaf_issued_by(
            &other,
            "19-14 precedence leaf",
            "localhost",
            Validity::Current,
        );
        let fixture = PeerFixture::tls(&leaf).await;
        let dir = tempfile::tempdir().expect("anchor dir");
        let anchor = write_pem(dir.path(), "ca.pem", &ca.anchor_pem);
        let harness = Harness::compose(vec![
            peer("both", &fixture.origin)
                .with_auth(Some(VAR.to_owned()))
                .with_ca_cert(Some(anchor)),
        ])
        .await;

        let message = unreachable_cause("both", harness.send("both", "hello").await);

        assert_eq!(
            message, "both's certificate does not match the pinned anchor",
            "the FIRST observed cause wins — the anchor, not the credential"
        );
        assert_eq!(
            harness.rejected_rows().await.len(),
            1,
            "exactly one RemoteEnvelopeRejected row for the failed send"
        );
        assert_eq!(
            harness.dispatched_rows().await,
            0,
            "⛔ the retained-boot-cause path writes NO Dispatched row: nothing was \
             dispatched"
        );
        assert!(
            harness.rejected_rows().await[0].contains("both's certificate does not match"),
            "the journal detail carries the typed refusal, sanitized and byte-capped: {:?}",
            harness.rejected_rows().await
        );
    }

    /// `AC4(c)` form 6 through the real surface (code review 2026-09-15): the
    /// retained boot cause renders as a typed outcome's cause line and writes
    /// exactly one rejection row with no Dispatched. `egress.rs`'s
    /// characterization module proves the slot and the variant; THIS harness
    /// proves the operator surface and the journal cardinality.
    #[tokio::test]
    #[serial]
    async fn an_expired_leaf_refuses_by_name_with_a_typed_cause_and_one_row() {
        let ca = test_ca("19-14 surface expired CA", Validity::Current);
        let leaf = leaf_issued_by(
            &ca,
            "19-14 surface expired leaf",
            "localhost",
            Validity::Expired,
        );
        let fixture = PeerFixture::tls(&leaf).await;
        let dir = tempfile::tempdir().expect("anchor dir");
        let anchor = write_pem(dir.path(), "ca.pem", &ca.anchor_pem);
        let harness = Harness::compose(vec![
            peer("stale", &fixture.origin).with_ca_cert(Some(anchor)),
        ])
        .await;

        let message = unreachable_cause("stale", harness.send("stale", "hello").await);

        assert_eq!(
            message,
            "stale's certificate has expired or is not yet valid"
        );
        assert_eq!(
            harness.rejected_rows().await.len(),
            1,
            "exactly one rejection row"
        );
        assert_eq!(
            harness.dispatched_rows().await,
            0,
            "⛔ the retained-boot-cause path writes NO Dispatched row"
        );
    }

    /// `AC4(c)` form 7 through the real surface.
    #[tokio::test]
    #[serial]
    async fn a_wrong_name_leaf_refuses_by_name_with_a_typed_cause_and_one_row() {
        let ca = test_ca("19-14 surface wrong-name CA", Validity::Current);
        let leaf = leaf_issued_by(
            &ca,
            "19-14 surface wrong-name leaf",
            "elsewhere.invalid",
            Validity::Current,
        );
        let fixture = PeerFixture::tls(&leaf).await;
        let dir = tempfile::tempdir().expect("anchor dir");
        let anchor = write_pem(dir.path(), "ca.pem", &ca.anchor_pem);
        let harness = Harness::compose(vec![
            peer("misnamed", &fixture.origin).with_ca_cert(Some(anchor)),
        ])
        .await;

        let message = unreachable_cause("misnamed", harness.send("misnamed", "hello").await);

        assert_eq!(
            message,
            "misnamed's certificate is not valid for its roster address"
        );
        assert_eq!(
            harness.rejected_rows().await.len(),
            1,
            "exactly one rejection row"
        );
        assert_eq!(harness.dispatched_rows().await, 0);
    }

    /// `AC4(c)` form 8 through the real surface — the `CA:TRUE` self-signed
    /// certificate `openssl req -x509` produces by default.
    #[tokio::test]
    #[serial]
    async fn a_ca_true_anchor_refuses_by_name_with_a_typed_cause_and_one_row() {
        let leaf = self_signed_leaf(
            "19-14 surface ca-true leaf",
            "localhost",
            rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained),
        );
        let fixture = PeerFixture::tls(&leaf).await;
        let dir = tempfile::tempdir().expect("anchor dir");
        let anchor = write_pem(dir.path(), "ca.pem", &leaf.cert_pem);
        let harness = Harness::compose(vec![
            peer("ca-true", &fixture.origin).with_ca_cert(Some(anchor)),
        ])
        .await;

        let message = unreachable_cause("ca-true", harness.send("ca-true", "hello").await);

        assert_eq!(
            message,
            "ca-true presents a CA certificate as its server certificate"
        );
        assert_eq!(
            harness.rejected_rows().await.len(),
            1,
            "exactly one rejection row"
        );
        assert_eq!(harness.dispatched_rows().await, 0);
    }

    /// `AC4(c′)` form 9 through the real surface: an unloadable anchor names
    /// `pem_tls`'s reason on the typed outcome's cause line, writes one rejection
    /// row, and the HTTPS fixture's accepted-connection count stays ZERO — no
    /// fallback client is ever built.
    #[tokio::test]
    #[serial]
    async fn an_unloadable_anchor_refuses_by_name_with_a_typed_cause_without_a_socket() {
        let ca = test_ca("19-14 surface unloadable CA", Validity::Current);
        let leaf = leaf_issued_by(
            &ca,
            "19-14 surface unloadable leaf",
            "localhost",
            Validity::Current,
        );
        let fixture = PeerFixture::tls(&leaf).await;
        let dir = tempfile::tempdir().expect("anchor dir");
        let anchor = write_pem(dir.path(), "key-only.pem", &leaf.key_pem);
        let harness = Harness::compose(vec![
            peer("unloadable", &fixture.origin).with_ca_cert(Some(anchor)),
        ])
        .await;

        let message = unreachable_cause("unloadable", harness.send("unloadable", "hello").await);

        assert!(
            message.starts_with("unloadable's pinned anchor could not be loaded: ")
                && message.contains("contains no CERTIFICATE block"),
            "form 9 with pem_tls's own reason: {message}"
        );
        assert_eq!(
            harness.rejected_rows().await.len(),
            1,
            "exactly one rejection row"
        );
        assert_eq!(harness.dispatched_rows().await, 0);
        assert_eq!(
            fixture.accepted_connections(),
            0,
            "⛔ no client is built when the anchor cannot load"
        );
    }

    /// `AC4(c)`'s rotated-certificate half through the real surface: the boot
    /// GET validates, the fixture swaps to a leaf under a different CA, and the
    /// RPC's own handshake is classified — the refusal arrives through
    /// `DelegationError::Transport` and STILL loses its wrapper prefix. The
    /// journal keeps the driver's existing shape: one Dispatched, one Rejected
    /// (`A28` item 4 — the attempt is real).
    #[tokio::test]
    #[serial]
    async fn a_rotated_certificate_refuses_by_name_on_the_rpc_through_the_front_door() {
        let ca = test_ca("19-14 surface rotation CA", Validity::Current);
        let leaf = leaf_issued_by(
            &ca,
            "19-14 surface rotation leaf",
            "localhost",
            Validity::Current,
        );
        let fixture = PeerFixture::tls(&leaf).await;
        let dir = tempfile::tempdir().expect("anchor dir");
        let anchor = write_pem(dir.path(), "ca.pem", &ca.anchor_pem);
        let harness = Harness::compose(vec![
            peer("rotated", &fixture.origin).with_ca_cert(Some(anchor)),
        ])
        .await;

        let rogue = test_ca("19-14 surface rotation rogue CA", Validity::Current);
        let rotated: TestLeaf = leaf_issued_by(
            &rogue,
            "19-14 surface rotation rogue leaf",
            "localhost",
            Validity::Current,
        );
        fixture.rotate(&rotated).await;
        fixture.answer_with(RpcAnswer::Completed).await;

        let message = unreachable_cause("rotated", harness.send("rotated", "hello").await);

        assert_eq!(
            message, "rotated's certificate does not match the pinned anchor",
            "the RPC handshake is classified and rendered without the transport prefix"
        );
        assert_eq!(
            harness.rejected_rows().await.len(),
            1,
            "exactly one rejection row"
        );
        assert_eq!(
            harness.dispatched_rows().await,
            1,
            "the RPC was genuinely dispatched — the handshake failed mid-flight"
        );
    }

    /// Code review 2026-09-15: an `auth` value that is not a legal variable name
    /// (`=` / NUL — the `KEY=value` paste) must refuse as form 1 instead of
    /// panicking inside the spawned delegation task.
    #[tokio::test]
    #[serial]
    async fn an_auth_value_that_is_not_a_variable_name_refuses_as_form_1() {
        let fixture = PeerFixture::plaintext().await;
        let harness = Harness::compose(vec![
            peer("badname", &fixture.origin).with_auth(Some("KEY=value".to_owned())),
        ])
        .await;

        let message = unreachable_cause("badname", harness.send("badname", "hello").await);

        assert_eq!(
            message,
            "no credential for badname: set the env var named in its auth field"
        );
        assert!(
            fixture.posts().await.is_empty(),
            "the refusal is local: ⛔ no connection is opened"
        );
        assert_eq!(harness.rejected_rows().await.len(), 1);
        assert_eq!(harness.dispatched_rows().await, 0);
    }

    /// `AC4(d)` precedence, fixture (ii): an out-of-scope endpoint **and** an
    /// unset variable; form 4 outranks form 1. Checking credential presence
    /// before the origin renders form 1 instead.
    #[tokio::test]
    #[serial]
    async fn an_out_of_scope_origin_outranks_a_missing_credential() {
        const VAR: &str = "RUSTAIN_19_14_SCOPE_PRECEDENCE_KEY";
        unexport(VAR);
        let roster = PeerFixture::plaintext().await;
        let elsewhere = PeerFixture::plaintext().await;
        roster
            .serve_endpoint(&format!("{}/", elsewhere.origin))
            .await;
        let harness = Harness::compose(vec![
            peer("scoped", &roster.origin).with_auth(Some(VAR.to_owned())),
        ])
        .await;

        let message = unreachable_cause("scoped", harness.send("scoped", "hello").await);
        assert_eq!(
            message,
            format!(
                "scoped's card sends requests to another host; its credential is only \
                 sent to {}",
                roster.origin
            ),
            "the origin is checked before the variable is read"
        );
        assert_eq!(harness.rejected_rows().await.len(), 1);
        assert_eq!(harness.dispatched_rows().await, 0);
    }

    /// `AC2` positive control: an auth-less loopback peer sends no `x-api-key`
    /// and still succeeds — the shipped behaviour is untouched.
    #[tokio::test]
    #[serial]
    async fn an_auth_less_peer_sends_no_credential_and_still_succeeds() {
        let fixture = PeerFixture::plaintext().await;
        let harness = Harness::compose(vec![peer("plain", &fixture.origin)]).await;

        let outcome = harness.send("plain", "hello").await;
        assert_eq!(outcome, RecipientOutcome::AcceptedWithoutItem);
        assert_eq!(
            render_team_send_summary(&[TeamSendRow {
                alias: "plain".to_owned(),
                outcome: Some(outcome),
                message_type: crate::domain::models::SemanticMessageType::Unknown,
            }]),
            "Send · plain accepted — this peer keeps no item id"
        );
        assert!(
            fixture.api_keys_seen().await.is_empty(),
            "⛔ an auth-less peer sends no credential"
        );
        assert_eq!(harness.dispatched_rows().await, 1);
    }

    /// `AC2` positive control: a credentialed peer whose card names an endpoint
    /// **on** the credential origin receives the header and succeeds.
    #[tokio::test]
    #[serial]
    async fn a_credentialed_send_to_the_roster_origin_carries_the_header_and_succeeds() {
        const VAR: &str = "RUSTAIN_19_14_HAPPY_KEY";
        export(VAR, "accepted-secret");
        let fixture = PeerFixture::plaintext().await;
        let harness = Harness::compose(vec![
            peer("welcome", &fixture.origin).with_auth(Some(VAR.to_owned())),
        ])
        .await;

        let outcome = harness.send("welcome", "hello").await;
        unexport(VAR);
        assert_eq!(outcome, RecipientOutcome::AcceptedWithoutItem);
        assert_eq!(
            render_team_send_summary(&[TeamSendRow {
                alias: "welcome".to_owned(),
                outcome: Some(outcome),
                message_type: crate::domain::models::SemanticMessageType::Unknown,
            }]),
            "Send · welcome accepted — this peer keeps no item id"
        );
        assert_eq!(fixture.api_keys_seen().await, vec!["accepted-secret"]);
        assert_eq!(harness.dispatched_rows().await, 1);
    }

    /// `AC5`: with the secret set to a distinctive sentinel, **every** string
    /// the delivery path emits is scanned for its exact bytes — rendered rows,
    /// journal rows, and the **unfiltered** global log buffer.
    ///
    /// ⚠ The scan must read the buffer unfiltered: `tracing-test`'s
    /// `logs_contain` keeps only lines tagged with the test's own span, and the
    /// credential path runs in spawned tasks. The positive control below proves
    /// the scan can see the thread a mutant would write from.
    #[tokio::test]
    #[serial]
    #[traced_test]
    async fn the_secret_never_reaches_a_delivery_row_a_journal_row_or_a_log_line() {
        const VAR: &str = "RUSTAIN_19_14_SENTINEL_KEY";
        const SENTINEL: &str = "SENTINEL-4d5f6a7b-19-14";
        const ALIAS: &str = "sentinel-peer-19-14";
        export(VAR, SENTINEL);
        let fixture = PeerFixture::plaintext().await;
        let harness = Harness::compose(vec![
            peer(ALIAS, &fixture.origin).with_auth(Some(VAR.to_owned())),
        ])
        .await;
        // Drive both a success and a rejection: the secret is on the wire for
        // one and the refusal path runs for the other.
        let success = harness.send(ALIAS, "hello").await;
        fixture.answer_with(RpcAnswer::Status(401)).await;
        let refused = unreachable_cause(ALIAS, harness.send(ALIAS, "hello").await);
        unexport(VAR);

        assert_eq!(success, RecipientOutcome::AcceptedWithoutItem);
        let succeeded = render_team_send_summary(&[TeamSendRow {
            alias: ALIAS.to_owned(),
            outcome: Some(success),
            message_type: crate::domain::models::SemanticMessageType::Unknown,
        }]);
        assert_eq!(refused, format!("{ALIAS} rejected this credential"));
        tokio::spawn(async move {
            tracing::info!(peer = ALIAS, "fanout secret scan control");
        })
        .await
        .expect("control logging task");

        let logs = {
            let buffer = tracing_test::internal::global_buf()
                .lock()
                .expect("log buffer");
            String::from_utf8_lossy(&buffer).into_owned()
        };

        // The global log scan must observe a spawned task before checking
        // that no production path logged the credential.
        assert!(
            logs.lines()
                .any(|line| line.contains("fanout secret scan control") && line.contains(ALIAS)),
            "the unfiltered buffer must include a spawned task's log"
        );

        for surface in [succeeded.as_str(), refused.as_str(), logs.as_str()] {
            assert!(
                !surface.contains(SENTINEL),
                "⛔ the secret must not appear on any operator- or file-visible surface"
            );
        }
        // ⛔ EVERY journaled row, not only rejections: `rejected_rows()` filters
        // to `RemoteEnvelopeRejected`/`Policy` details, and a secret in a
        // Dispatched or terminal row would pass that scan (code review
        // 2026-09-15).
        for row in harness.journal.rows().await {
            let rendered = format!("{row:?}");
            assert!(
                !rendered.contains(SENTINEL),
                "⛔ the secret must not reach ANY journal row: {rendered}"
            );
        }
        assert!(
            !refused.contains(&SENTINEL.len().to_string()),
            "⛔ not the secret's length either"
        );
    }

    // ── Story 19.16f · the retract's outcome block, on scripted answers ─────
    //
    // The real axum server cannot be driven to answer `-32601` or `-32602`
    // for the verb it serves, nor a bare 502/401; those answers come from the
    // loopback fixture. Every other outcome is proven against the REAL server
    // in `tests/conformance_19_16f_retract_surface.rs`.

    fn retract_card(
        peer: &str,
        armed: bool,
    ) -> crate::adapters::tui::decision_queue::TeamRetractPayload {
        crate::adapters::tui::decision_queue::TeamRetractPayload {
            conversation_id: "conv".to_owned(),
            target: crate::adapters::tui::decision_queue::RetractTarget::Item {
                peer: peer.to_owned(),
                item: "ri_x".to_owned(),
            },
            principal: None,
            task: Some("task-x".to_owned()),
            card: "Retract on scripted's host".to_owned(),
            armed,
            request: None,
        }
    }

    async fn scripted_retract(answer: RpcAnswer) -> (super::TeamRetractAnswer, Vec<String>, usize) {
        let fixture = PeerFixture::plaintext().await;
        fixture.answer_with(answer).await;
        let harness = Harness::compose(vec![peer("scripted", &fixture.origin)]).await;
        let answer = super::team_retract_dispatch(
            harness.egress.runtime(),
            "scripted",
            "ri_x",
            retract_card("scripted", true).task,
        )
        .await;
        (
            answer,
            harness.rejected_rows().await,
            harness.dispatched_rows().await,
        )
    }

    /// Story 19.16f `AC10(c)` — every failure keeps its own cause: an old
    /// build is not "unreachable", and a malformed refusal is not "unknown".
    ///
    /// Mutant `M08` → RED: collapse every failure to one cause — the
    /// `-32601` answer stops rendering the old-build sentence.
    #[tokio::test]
    async fn an_old_build_and_a_malformed_refusal_each_render_their_own_sentence() {
        let (old_build, rejected, dispatched) = scripted_retract(RpcAnswer::JsonRpcError(
            crate::adapters::a2a::jsonrpc::CODE_METHOD_NOT_FOUND,
        ))
        .await;
        assert_eq!(
            old_build.message,
            "scripted runs a build without the retract verb. Nothing was marked."
        );
        assert_eq!(dispatched, 1, "the dispatch row is durable before the POST");
        assert_eq!(
            rejected,
            vec!["item retract refused: the peer runs a build without the retract verb"],
            "a -32601 proves nothing was marked, so it is journaled as refused"
        );

        let (malformed, rejected, _) = scripted_retract(RpcAnswer::JsonRpcError(
            crate::adapters::a2a::jsonrpc::CODE_INVALID_PARAMS,
        ))
        .await;
        assert_eq!(
            malformed.message,
            "scripted's host refused the request as malformed. Nothing was marked."
        );
        assert_eq!(rejected.len(), 1);
    }

    /// Story 19.16f `AC5(a)` — ⛔ any non-2xx other than 401/403 is UNKNOWN: a
    /// reverse proxy's 502 can arrive after the peer journaled the mark, so
    /// it renders the unknown sentence and journals NO rejection row. The
    /// auth layer's 401 answers before `dispatch` runs: proven unmarked.
    #[tokio::test]
    async fn a_proxy_502_is_unknown_and_an_auth_layer_401_is_a_proven_refusal() {
        let (bad_gateway, rejected, dispatched) = scripted_retract(RpcAnswer::Status(502)).await;
        assert_eq!(
            bad_gateway.message,
            "No usable answer from scripted's host — whether the item was marked is unknown. \
             '/team board' shows its current mark."
        );
        assert_eq!(dispatched, 1);
        assert!(
            rejected.is_empty(),
            "a rejection for a write that may have landed is a false claim: {rejected:?}"
        );

        let (unauthorized, rejected, _) = scripted_retract(RpcAnswer::Status(401)).await;
        assert_eq!(
            unauthorized.message,
            "no credential configured for scripted: add an auth field naming the env var that \
             holds its key",
            "the ratified credential sentence, bare"
        );
        assert_eq!(rejected.len(), 1, "{rejected:?}");
    }

    /// Story 19.16f `F5` — a connect failure is an unreachable first answer
    /// without a trusted cause line; it still journals the attempted dispatch.
    #[tokio::test]
    async fn a_send_to_a_closed_port_settles_unreachable_without_a_cause_line() {
        let fixture = PeerFixture::plaintext().await;
        // Keep discovery live while the advertised POST port stays exclusively
        // bound but non-listening; cancelling a server is not a closed-port fence.
        let reserved = tokio::net::TcpSocket::new_v4().unwrap();
        reserved.bind(([127, 0, 0, 1], 0).into()).unwrap();
        fixture
            .serve_endpoint(&format!("http://{}/", reserved.local_addr().unwrap()))
            .await;
        let harness = Harness::compose(vec![peer("gone", &fixture.origin)]).await;

        let outcome = harness.send("gone", "hello").await;
        assert_eq!(outcome, RecipientOutcome::Unreachable { cause: None });
        assert_eq!(
            render_team_send_summary(&[TeamSendRow {
                alias: "gone".to_owned(),
                outcome: Some(outcome),
                message_type: crate::domain::models::SemanticMessageType::Unknown,
            }]),
            "Send · ⚠ gone unreachable"
        );
        assert_eq!(harness.dispatched_rows().await, 1);
        assert_eq!(harness.rejected_rows().await.len(), 1);
    }

    /// Story 19.16f `AC10(b)` (`F8`) — accepting the card takes the slot and
    /// shows `  sending…` BEFORE the dispatch spawn; the answer then arrives
    /// as `TeamRetractAnswered`, which replaces the same stable block.
    #[tokio::test]
    async fn accepting_the_card_shows_sending_then_the_answer_replaces_it() {
        use crate::adapters::tui::handlers::team_command::{
            TEAM_RETRACT_BLOCK_ID, TEAM_RETRACT_SENDING,
        };

        let fixture = PeerFixture::plaintext().await;
        fixture
            .answer_with(RpcAnswer::JsonRpcError(
                crate::adapters::a2a::jsonrpc::CODE_METHOD_NOT_FOUND,
            ))
            .await;
        let harness = Harness::compose(vec![peer("scripted", &fixture.origin)]).await;
        let workspace = tempfile::tempdir().expect("workspace");
        let (mut app_state, mut domain_rx) = super::tests::bridge_app_state(workspace.path());
        app_state.a2a_send = Some(harness.egress.runtime().clone());

        let mut state = crate::adapters::tui::state::TuiState::new(120, 40);
        super::resolve_team_retract(
            &mut state,
            Some(retract_card("scripted", true)),
            true,
            &app_state,
        )
        .await;
        assert_eq!(
            state.feedback_blocks[TEAM_RETRACT_BLOCK_ID].message,
            TEAM_RETRACT_SENDING
        );

        let answered = tokio::time::timeout(SETTLE, async {
            loop {
                if let Some(AppEvent::TeamRetractAnswered { message, .. }) = domain_rx.recv().await
                {
                    break message;
                }
            }
        })
        .await
        .expect("the dispatch spawn publishes its answer");
        assert_eq!(
            answered,
            "scripted runs a build without the retract verb. Nothing was marked."
        );
    }

    /// Story 19.16f `AC10(c)` — `M17`'s positive control at the answer the
    /// real server cannot be driven to give for a listed item: `-32001` is the
    /// not-found sentence (≡ not yours), ⛔ never the tombstone's, and it is a
    /// proven refusal.
    #[tokio::test]
    async fn a_task_not_found_answer_renders_not_found_never_the_tombstone() {
        let (answer, rejected, _) = scripted_retract(RpcAnswer::JsonRpcError(
            crate::adapters::a2a::jsonrpc::CODE_TASK_NOT_FOUND,
        ))
        .await;
        assert_eq!(
            answer.message,
            "scripted's host has no item ri_x this host can address. Nothing was marked."
        );
        assert_eq!(
            rejected,
            vec!["item retract refused: the peer has no item this host can address"]
        );
    }
}

/// Story 19.16g keystones: the standalone log visits. Each enters through the
/// production effect shells the event loop dispatches to (`open_messages` for the local
/// `Ctrl+X l` chord, `team_command` for `/team`), paints Mission Control's Messages tab with
/// the real widget, and completes the frame with the same `TuiState` hand-off
/// `event_loop_render::render` performs after a successful draw (`restore_unflushed_log_visits`
/// before, `log_visits_presented` after). The observer is the production
/// `log_awareness_observer`.
#[cfg(test)]
mod log_awareness_tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;

    use super::*;
    use crate::adapters::tui::state::{LogAwareness, LogAwarenessView};
    use crate::domain::models::LogVisitCandidate;
    use crate::infrastructure::transparency_awareness::test_support::append_rows;
    use crate::infrastructure::transparency_awareness::{
        LogAwarenessObserver, SeenBoundary, SeenLoad, SeenStore,
    };

    #[tokio::test]
    async fn story21_6_uncomposed_host_keeps_recurring_observer_disabled() {
        let workspace = tempfile::tempdir().unwrap();
        let (mut app_state, _rx) = super::tests::bridge_app_state(workspace.path());
        app_state.transparency = None;
        let mut observer = log_awareness_observer(&app_state);
        let mut view = LogAwarenessView::default();
        let start = Instant::now();
        append_rows(workspace.path(), 1).await;
        for seconds in [0, 2, 60] {
            observer.tick_at(start + Duration::from_secs(seconds), &mut view);
            observer.settle(&mut view).await;
        }
        assert_eq!((observer.jobs_started(), observer.full_reads()), (0, 0));
        let host = include_str!("event_loop.rs");
        assert!(host.contains("transparency_bridge::log_awareness_observer(&app_state)"));
        assert!(host.contains("transparency_bridge::replay_uncomposed_tickets("));
        assert!(!host.contains("ticket_only_awareness"));
    }

    struct Client {
        app_state: AppState,
        state: TuiState,
        observer: LogAwarenessObserver,
        clock: Instant,
        _domain_rx: tokio::sync::mpsc::UnboundedReceiver<crate::domain::events::AppEvent>,
    }

    impl Client {
        fn launch(workspace: &std::path::Path) -> Self {
            let (mut app_state, domain_rx) = super::tests::bridge_app_state(workspace);
            app_state.transparency = Some(Arc::new(
                crate::infrastructure::transparency::TransparencyService::new(
                    Arc::new(
                        crate::infrastructure::subagent::node_journal::WorkspaceJournalReader::open_workspace(
                            workspace,
                        ),
                    ),
                    workspace.to_path_buf(),
                ),
            ));
            let observer = log_awareness_observer(&app_state);
            Self {
                app_state,
                state: TuiState::new(120, 40),
                observer,
                clock: Instant::now(),
                _domain_rx: domain_rx,
            }
        }

        /// One scheduled observation, driven to completion.
        async fn poll(&mut self) -> LogAwareness {
            self.clock += Duration::from_secs(1);
            self.observer
                .tick_at(self.clock, &mut self.state.log_awareness);
            self.observer.settle(&mut self.state.log_awareness).await;
            self.state.log_awareness.display
        }

        async fn slash(&mut self, arg: &str) {
            team_command(&mut self.state, "conv", Some(arg), &self.app_state).await;
        }

        /// Paint the real log widget only when its frame is on top, then hand off
        /// the completed draw exactly as the event loop does.
        fn draw_chat(&mut self, height: u16, _scroll_offset: usize) {
            self.paint_log(height);
            self.state.log_visits_presented();
        }

        /// Paint Mission Control (Messages) the way `presentation::compose` does for a
        /// `MissionControl` frame in the stack, into a frame of `height` rows.
        fn paint_log(&mut self, height: u16) {
            use crate::adapters::tui::keymap::model::Host;
            use crate::adapters::tui::presentation::Surface;
            self.state.restore_unflushed_log_visits();
            let mut terminal = Terminal::new(TestBackend::new(100, height.max(1))).unwrap();
            let state = &self.state;
            terminal
                .draw(|frame| {
                    if let Some(modal) = state
                        .modal_stack
                        .iter()
                        .find(|modal| modal.surface == Surface::MissionControl)
                    {
                        let area = Rect {
                            height,
                            ..frame.area()
                        };
                        crate::adapters::tui::widgets::mission_control::render(
                            frame,
                            area,
                            state,
                            modal.title(),
                            Host::Local,
                        );
                    }
                })
                .unwrap();
        }

        /// A frame whose chat pane was painted but whose draw failed: the
        /// event loop's `render` returns before the hand-off.
        fn failed_draw(&mut self) {
            self.state.restore_unflushed_log_visits();
        }
    }

    fn stored(workspace: &std::path::Path) -> SeenLoad {
        SeenStore::for_workspace(workspace).load()
    }

    fn valid(seen_seq: u64, reset_revision: u64) -> SeenLoad {
        SeenLoad::Valid(SeenBoundary {
            seen_seq,
            reset_revision,
        })
    }

    /// Story 19.16h — replace the journal with a shorter history of `rows`
    /// rows (the K11 fixture's replacement).
    async fn replace_journal(workspace: &std::path::Path, rows: usize) {
        let rooms = workspace.join(".rustain/rooms");
        for entry in std::fs::read_dir(&rooms).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        append_rows(workspace, rows).await;
    }

    /// Story 19.16h — another local client, with its own production
    /// observer, notices the shorter journal and confirms the reset under the
    /// preference lock. Returns the revision it persisted.
    async fn reset_by_another_client(workspace: &std::path::Path, rows: usize) -> u64 {
        replace_journal(workspace, rows).await;
        let mut view = LogAwarenessView::default();
        let mut other = LogAwarenessObserver::for_workspace(workspace);
        let t0 = Instant::now();
        for second in 0..2 {
            other.tick_at(t0 + Duration::from_secs(second), &mut view);
            other.settle(&mut view).await;
        }
        let SeenLoad::Valid(boundary) = stored(workspace) else {
            panic!("the other client left no valid preference");
        };
        assert_eq!(boundary.seen_seq, 0, "the other client confirmed a reset");
        assert_eq!(view.reset_revision, boundary.reset_revision);
        boundary.reset_revision
    }

    /// Story 19.16h — some fresh client reads and presents the whole current
    /// log after observing it, persisting its head as the boundary.
    async fn visit_elsewhere(workspace: &std::path::Path) {
        let mut other = Client::launch(workspace);
        other.poll().await;
        other.slash("log").await;
        other.draw_chat(20, 0);
        assert_eq!(other.poll().await, LogAwareness::Hidden);
    }

    /// Story 19.16h K03 — a reader whose read is overtaken by a reset: inside
    /// `load_entries` it replaces the journal with two rows and confirms the
    /// reset through the real `SeenStore`, then returns the OLD rows it had
    /// already read — rows whose maximum `seq` fits the new head.
    struct ResetDuringRead {
        workspace: std::path::PathBuf,
        old: Vec<crate::domain::models::JournalEntry>,
    }

    #[async_trait::async_trait]
    impl crate::domain::ports::RoomJournalReader for ResetDuringRead {
        async fn load_entries(
            &self,
        ) -> Result<Vec<crate::domain::models::JournalEntry>, crate::domain::ports::RoomJournalError>
        {
            replace_journal(&self.workspace, 2).await;
            let journal =
                crate::infrastructure::subagent::node_journal::WorkspaceJournalReader::open_workspace(
                    &self.workspace,
                );
            let confirmed = SeenStore::for_workspace(&self.workspace)
                .confirm_reset(|| {
                    journal
                        .probe_blocking()
                        .map(|probe| probe.head)
                        .map_err(|error| error.to_string())
                })
                .unwrap();
            assert!(
                matches!(
                    confirmed,
                    crate::infrastructure::transparency_awareness::ResetConfirmation::Reset(_)
                ),
                "the reset really confirmed during the read: {confirmed:?}"
            );
            Ok(self.old.clone())
        }
    }

    #[tokio::test]
    async fn only_a_presented_log_visit_clears_awareness() {
        // K02 / M02.
        let workspace = tempfile::tempdir().unwrap();
        append_rows(workspace.path(), 3).await;
        let mut client = Client::launch(workspace.path());
        assert_eq!(client.poll().await, LogAwareness::Unseen(3));

        // Unrelated input, monitor/tab-bar state and feedback dismissal do
        // not clear; redraws without a log visit do not clear.
        client.state.monitor = true;
        client.slash("status").await;
        client.draw_chat(20, 0);
        assert_eq!(client.poll().await, LogAwareness::Unseen(3));

        // Opening the log frame alone is not a visit.
        client.slash("log").await;
        assert_eq!(client.poll().await, LogAwareness::Unseen(3), "not at open");
        // A covered frame, zero-height frame, or failed draw is not presented.
        crate::adapters::tui::presentation::reducer::open(
            &mut client.state,
            crate::adapters::tui::presentation::Surface::Help,
        );
        client.draw_chat(20, 0);
        crate::adapters::tui::presentation::reducer::back(&mut client.state);
        client.draw_chat(0, 0);
        client.paint_log(20);
        client.failed_draw();
        assert_eq!(client.poll().await, LogAwareness::Unseen(3));
        assert_eq!(stored(workspace.path()), SeenLoad::Missing);
        // Returning to that exact result presents it.
        client.draw_chat(20, 0);
        assert_eq!(client.poll().await, LogAwareness::Hidden);
        assert_eq!(
            stored(workspace.path()),
            SeenLoad::Valid(SeenBoundary {
                seen_seq: 3,
                reset_revision: 0
            })
        );

        // The standalone chord: open, then a painted body, then the frame.
        append_rows(workspace.path(), 2).await;
        assert_eq!(client.poll().await, LogAwareness::Unseen(2));
        open_messages(&client.app_state, &mut client.state, "conv").await;
        assert_eq!(client.poll().await, LogAwareness::Unseen(2), "not at open");
        client.draw_chat(2, 0); // borders only: no body space
        client.paint_log(20); // painted, but the frame's draw failed
        client.failed_draw();
        assert_eq!(client.poll().await, LogAwareness::Unseen(2));
        client.draw_chat(20, 0);
        assert_eq!(client.poll().await, LogAwareness::Hidden);
    }

    #[tokio::test]
    async fn story21_8_replaced_and_closed_log_visits_require_a_new_paint() {
        let workspace = tempfile::tempdir().unwrap();
        append_rows(workspace.path(), 2).await;
        let mut client = Client::launch(workspace.path());
        assert_eq!(client.poll().await, LogAwareness::Unseen(2));
        client.slash("log").await;
        append_rows(workspace.path(), 1).await;
        client.slash("log").await;
        assert_eq!(client.poll().await, LogAwareness::Unseen(3));
        assert_eq!(stored(workspace.path()), SeenLoad::Missing);
        client.draw_chat(20, 0);
        assert_eq!(client.poll().await, LogAwareness::Hidden);
        assert_eq!(stored(workspace.path()), valid(3, 0));
        append_rows(workspace.path(), 1).await;
        assert_eq!(client.poll().await, LogAwareness::Unseen(1));
        client.slash("log").await;
        crate::adapters::tui::presentation::reducer::back(&mut client.state);
        client.draw_chat(20, 0);
        assert_eq!(client.poll().await, LogAwareness::Unseen(1));
        client.slash("log").await;
        client.draw_chat(20, 0);
        assert_eq!(client.poll().await, LogAwareness::Hidden);
    }

    #[tokio::test]
    async fn visit_cannot_consume_a_later_or_hidden_snapshot() {
        // K06 / M06.
        let workspace = tempfile::tempdir().unwrap();
        append_rows(workspace.path(), 10).await;
        let mut client = Client::launch(workspace.path());
        client.poll().await;

        // Report A ends at 10; row 11 arrives — and is observed — before A
        // is presented.
        client.slash("log").await;
        append_rows(workspace.path(), 1).await;
        assert_eq!(client.poll().await, LogAwareness::Unseen(11));
        client.draw_chat(20, 0);
        assert_eq!(client.poll().await, LogAwareness::Unseen(1));
        assert_eq!(
            stored(workspace.path()),
            SeenLoad::Valid(SeenBoundary {
                seen_seq: 10,
                reset_revision: 0
            }),
            "A's own boundary, never the observer's later head"
        );
        // Rerendering the still-open view cannot acknowledge row 11.
        client.draw_chat(20, 0);
        assert_eq!(client.poll().await, LogAwareness::Unseen(1));

        // Another client already visited through 12; A' (ending at 11)
        // presented later must not lower it.
        client.slash("log").await;
        append_rows(workspace.path(), 1).await;
        SeenStore::for_workspace(workspace.path())
            .commit_visits(
                &[crate::domain::models::LogVisitCandidate {
                    seen_through: 12,
                    reset_revision: 0,
                }],
                || Ok(12),
            )
            .unwrap();
        client.draw_chat(20, 0);
        assert_eq!(client.poll().await, LogAwareness::Hidden);
        assert_eq!(
            stored(workspace.path()),
            SeenLoad::Valid(SeenBoundary {
                seen_seq: 12,
                reset_revision: 0
            })
        );

        append_rows(workspace.path(), 2).await;
        assert_eq!(client.poll().await, LogAwareness::Unseen(2));
        // A filtered command, and an invalid one, never clear.
        client.slash("log --filter=direction=inbound").await;
        client.draw_chat(20, 0);
        client.slash("log --filter=bogus=term").await;
        client.draw_chat(20, 0);
        assert_eq!(client.poll().await, LogAwareness::Unseen(2));
        // A replaced stable block discards the replaced view's boundary.
        client.slash("log").await;
        client.slash("log --filter=direction=inbound").await;
        client.draw_chat(20, 0);
        assert_eq!(client.poll().await, LogAwareness::Unseen(2));

        // An inactive tab parks its frame and visit until it is presented again.
        client.slash("log").await;
        let parked_frame = client.state.mission_control.messages.take();
        let parked_visit = client.state.pending_log_visit.take();
        client.draw_chat(20, 0);
        assert_eq!(client.poll().await, LogAwareness::Unseen(2));
        client.state.mission_control.messages = parked_frame;
        client.state.pending_log_visit = parked_visit;
        client.draw_chat(20, 0);
        assert_eq!(client.poll().await, LogAwareness::Hidden);

        // The Ctrl+X l chord reads the journal afresh; presenting its painted body is a
        // visit.
        append_rows(workspace.path(), 1).await;
        assert_eq!(client.poll().await, LogAwareness::Unseen(1));
        open_messages(&client.app_state, &mut client.state, "conv").await;
        client.draw_chat(20, 0);
        assert_eq!(client.poll().await, LogAwareness::Hidden);
    }

    #[tokio::test]
    async fn log_options_do_not_forge_a_visit() {
        // K10 / M10.
        let workspace = tempfile::tempdir().unwrap();
        append_rows(workspace.path(), 25).await;
        let mut client = Client::launch(workspace.path());
        assert_eq!(client.poll().await, LogAwareness::Unseen(25));

        // Messages export alone never clears (nothing was presented).
        open_messages(&client.app_state, &mut client.state, "conv").await;
        export_command(&client.app_state, &mut client.state, "conv").await;
        assert_eq!(client.poll().await, LogAwareness::Unseen(25));
        assert!(
            crate::infrastructure::paths::transparency_export_path(workspace.path())
                .unwrap()
                .exists()
        );

        // The log frame contains all 25 rows, with no in-chat truncation.
        client.slash("log").await;
        let page = client.state.mission_control.messages.as_ref().unwrap();
        assert!(page.turns.len() >= 25);
        assert!(!page.content.contains("most recent of 25 rows"));
        assert!(!client.state.feedback_blocks.contains_key("team-log"));
        client.draw_chat(40, 0);
        assert_eq!(client.poll().await, LogAwareness::Hidden);

        // `--json`, unfiltered and presented: the same boundary.
        append_rows(workspace.path(), 1).await;
        assert_eq!(client.poll().await, LogAwareness::Unseen(1));
        client.slash("log --json").await;
        client.draw_chat(40, 0);
        assert_eq!(client.poll().await, LogAwareness::Hidden);

        // `--export` whose export FAILS still presented its rows.
        append_rows(workspace.path(), 1).await;
        assert_eq!(client.poll().await, LogAwareness::Unseen(1));
        let export =
            crate::infrastructure::paths::transparency_export_path(workspace.path()).unwrap();
        std::fs::remove_file(&export).unwrap();
        std::fs::create_dir(&export).unwrap();
        client.slash("log --export").await;
        client.draw_chat(40, 0);
        assert_eq!(client.poll().await, LogAwareness::Hidden);
        assert_eq!(
            stored(workspace.path()),
            SeenLoad::Valid(SeenBoundary {
                seen_seq: 27,
                reset_revision: 0
            })
        );
    }

    #[tokio::test]
    async fn a_stale_revision_visit_from_the_current_journal_still_clears() {
        // Story 19.16h K01 / M01: the durable revision, loaded before the
        // read, binds the visit — never the observer's lagging projection.
        let workspace = tempfile::tempdir().unwrap();
        let ws = workspace.path();
        append_rows(ws, 5).await;
        visit_elsewhere(ws).await;
        assert_eq!(stored(ws), valid(5, 0));
        assert_eq!(reset_by_another_client(ws, 2).await, 1);

        // W1 — startup: the sidecar is at revision 1 and a fresh client
        // presents a visit before its observer completed any observation.
        // (a) standalone `/team log`.
        let mut client = Client::launch(ws);
        client.slash("log").await;
        client.draw_chat(20, 0);
        assert_eq!(client.observer.jobs_started(), 0, "not yet observed");
        assert_eq!(client.state.log_awareness.reset_revision, 0, "stale");
        assert_eq!(client.poll().await, LogAwareness::Hidden);
        assert_eq!(stored(ws), valid(2, 1));
        // (b) the Ctrl+X l chord.
        append_rows(ws, 1).await;
        let mut client = Client::launch(ws);
        open_messages(&client.app_state, &mut client.state, "conv").await;
        client.draw_chat(20, 0);
        assert_eq!(client.observer.jobs_started(), 0, "not yet observed");
        assert_eq!(client.poll().await, LogAwareness::Hidden);
        assert_eq!(stored(ws), valid(3, 1));
        // (c) the attached client's local `/team log`.
        append_rows(ws, 1).await;
        let mut client = Client::launch(ws);
        let service = client.app_state.transparency.clone().unwrap();
        let notices = attached_team_log(&service, &mut client.state, &TeamLogArgs::default()).await;
        assert!(notices.is_empty(), "{notices:?}");
        client.draw_chat(20, 0);
        assert_eq!(client.observer.jobs_started(), 0, "not yet observed");
        assert_eq!(client.poll().await, LogAwareness::Hidden);
        assert_eq!(stored(ws), valid(4, 1));

        // W2 — cross-client: A observes revision 1 and idles; B replaces the
        // journal and confirms revision 2; A reads and presents before its
        // next observation.
        let mut a = Client::launch(ws);
        assert_eq!(a.poll().await, LogAwareness::Hidden);
        append_rows(ws, 3).await;
        assert_eq!(a.poll().await, LogAwareness::Unseen(3));
        a.slash("log").await;
        a.draw_chat(20, 0);
        assert_eq!(a.poll().await, LogAwareness::Hidden);
        assert_eq!(stored(ws), valid(7, 1));
        assert_eq!(reset_by_another_client(ws, 2).await, 2);
        assert_eq!(a.state.log_awareness.reset_revision, 1, "A lags B");
        a.slash("log").await;
        a.draw_chat(20, 0);
        assert_eq!(a.poll().await, LogAwareness::Hidden);
        assert_eq!(stored(ws), valid(2, 2));
        assert_eq!(a.state.log_awareness.reset_revision, 2, "A adopted it");
        // Only genuinely newer rows count afterwards.
        append_rows(ws, 1).await;
        assert_eq!(a.poll().await, LogAwareness::Unseen(1));
        // The same window on the Ctrl+X l chord.
        assert_eq!(reset_by_another_client(ws, 1).await, 3);
        assert_eq!(a.state.log_awareness.reset_revision, 2, "A lags B");
        open_messages(&a.app_state, &mut a.state, "conv").await;
        a.draw_chat(20, 0);
        assert_eq!(a.poll().await, LogAwareness::Hidden);
        assert_eq!(stored(ws), valid(1, 3));
    }

    #[tokio::test]
    async fn a_candidate_bound_before_a_reset_never_clears_after_it() {
        // Story 19.16h K02 / M03 — the K11 counterexample: candidates read
        // against the OLD journal at head 2, the boundary later raised to
        // 5, the journal replaced by 2 rows and the reset confirmed. Each
        // candidate's `seen_through` fits the new head; none may clear.
        let workspace = tempfile::tempdir().unwrap();
        let ws = workspace.path();
        append_rows(ws, 2).await;
        let mut a = Client::launch(ws);
        assert_eq!(a.poll().await, LogAwareness::Unseen(2));
        let old = LogVisitCandidate {
            seen_through: 2,
            reset_revision: 0,
        };

        // (1) A log frame and its visit parked with its tab.
        a.slash("log").await;
        let parked_frame = a.state.mission_control.messages.take();
        let parked_visit = a.state.pending_log_visit.take();
        assert_eq!(parked_visit, Some(old));
        // (2) A Messages visit parked because the frame had no body space.
        open_messages(&a.app_state, &mut a.state, "conv").await;
        a.draw_chat(2, 0);
        assert_eq!(a.state.pending_log_visit, Some(old));
        let parked_unpainted = a.state.mission_control.messages.take();
        let parked_unpainted_visit = a.state.pending_log_visit.take();
        // (3) An observer visit retained across a failed save: the durable
        // head cannot be read under the preference lock.
        a.slash("log").await;
        let journal = ws.join(".rustain/rooms").join(format!(
            "room-{}.jsonl",
            crate::infrastructure::paths::workspace_hash(ws)
        ));
        let moved = journal.with_extension("moved");
        std::fs::rename(&journal, &moved).unwrap();
        std::fs::create_dir(&journal).unwrap();
        a.draw_chat(20, 0);
        assert_eq!(a.poll().await, LogAwareness::Unavailable);
        assert_eq!(stored(ws), SeenLoad::Missing, "the save failed");
        std::fs::remove_dir(&journal).unwrap();
        std::fs::rename(&moved, &journal).unwrap();

        // The journal grows to 5, another client's visit stores 5, then the
        // journal is replaced by 2 rows and another client confirms.
        append_rows(ws, 3).await;
        visit_elsewhere(ws).await;
        assert_eq!(stored(ws), valid(5, 0));
        assert_eq!(reset_by_another_client(ws, 2).await, 1);

        // (3) is retried first: `Stale`, drained, nothing persisted.
        assert_eq!(a.poll().await, LogAwareness::Unseen(2));
        assert_eq!(stored(ws), valid(0, 1));
        // (1) The tab comes back and presents its frame.
        a.state.mission_control.messages = parked_frame;
        a.state.pending_log_visit = parked_visit;
        a.draw_chat(20, 0);
        assert_eq!(a.poll().await, LogAwareness::Unseen(2));
        assert_eq!(stored(ws), valid(0, 1));
        // (2) The Messages frame finally gets body space.
        a.state.mission_control.messages = parked_unpainted;
        a.state.pending_log_visit = parked_unpainted_visit;
        a.draw_chat(20, 0);
        assert_eq!(a.poll().await, LogAwareness::Unseen(2));
        assert_eq!(stored(ws), valid(0, 1));

        // Positive control: a read made now matches the stored revision and
        // commits.
        a.slash("log").await;
        a.draw_chat(20, 0);
        assert_eq!(a.poll().await, LogAwareness::Hidden);
        assert_eq!(stored(ws), valid(2, 1));
    }

    #[tokio::test]
    async fn a_reset_confirmed_during_the_read_leaves_the_candidate_stale() {
        // Story 19.16h K03 / M02: the revision is loaded BEFORE the read, so
        // a reset confirmed while the read runs leaves the candidate on the
        // pre-read revision — never old rows labelled with the new one.
        use crate::domain::ports::RoomJournalReader as _;

        let workspace = tempfile::tempdir().unwrap();
        let ws = workspace.path();
        append_rows(ws, 2).await;
        let old =
            crate::infrastructure::subagent::node_journal::WorkspaceJournalReader::open_workspace(
                ws,
            )
            .load_entries()
            .await
            .unwrap();
        let reader = Arc::new(ResetDuringRead {
            workspace: ws.to_path_buf(),
            old,
        });

        let mut revision = 0;
        for surface in ["team log", "messages chord"] {
            append_rows(ws, 3).await;
            visit_elsewhere(ws).await;
            let SeenLoad::Valid(before) = stored(ws) else {
                panic!("{surface}: no stored boundary");
            };
            assert_eq!(before.reset_revision, revision, "{surface}");
            assert!(before.seen_seq > 2, "{surface}: a reset can confirm");

            let mut client = Client::launch(ws);
            client.app_state.transparency = Some(Arc::new(
                crate::infrastructure::transparency::TransparencyService::new(
                    reader.clone(),
                    ws.to_path_buf(),
                ),
            ));
            assert_eq!(client.poll().await, LogAwareness::Hidden, "{surface}");
            if surface == "messages chord" {
                open_messages(&client.app_state, &mut client.state, "conv").await;
                client.draw_chat(20, 0);
            } else {
                client.slash("log").await;
                client.draw_chat(20, 0);
            }
            revision += 1;
            assert_eq!(client.poll().await, LogAwareness::Unseen(2), "{surface}");
            assert_eq!(
                stored(ws),
                valid(0, revision),
                "{surface}: nothing persisted"
            );
        }
    }
}
