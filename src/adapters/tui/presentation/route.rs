//! Keyboard ownership before either host's legacy dispatch. No transport effects here.
use super::Surface;
use crate::adapters::tui::keymap::{
    table::{GlobalCmd, LeaderCmd},
    table_input::InputCmd,
    table_overlay::OverlayCmd,
};
use crate::adapters::tui::{
    app::{self, InputAction},
    decision_queue::{self, ListOutcome, PaneOutcome},
    keymap::{self, CommandId, Context, Host, Key, Resolved},
    notification_log::{self, LogFacts, LogOutcome},
    quit_confirm::{self, QuitKeyOutcome},
    state::TuiState,
};
use crate::domain::events::DomainInputEvent;

#[derive(Debug, PartialEq, Eq)]
pub enum RouteEffect {
    Consumed,
    QuitRequest,
    QuitConfirmed,
    Log(LogOutcome),
    /// Local frame command, already applied inside the settlement boundary.
    Action(InputAction),
    /// Attached host effects retain their async chrome/transport executors.
    Frame(Context),
    /// A decision rail key of the attached host: the item stays queued while the host
    /// sends its `ClientFrame` (`decision_queue::settle_sent` retires it after the send).
    Decision(decision_queue::DecisionEffect),
    Leader,
    OpenPalette,
}

impl RouteEffect {
    pub fn into_action(self) -> InputAction {
        match self {
            Self::Consumed => InputAction::Consumed,
            Self::QuitRequest => InputAction::Quit,
            Self::QuitConfirmed => InputAction::QuitConfirmed,
            Self::Log(outcome) => InputAction::NotificationLog(outcome),
            Self::Action(action) => action,
            Self::Frame(_) | Self::Decision(_) | Self::Leader | Self::OpenPalette => {
                unreachable!("attached-only presentation effect in local dispatch")
            }
        }
    }
}

pub fn too_small(state: &TuiState) -> bool {
    state.terminal_width < 60 || state.terminal_height < 16
}

/// The instruction editor of the agent window on top owns every key and paste.
#[cfg(feature = "local-engage")]
fn local_engagement_owns_input(state: &TuiState) -> bool {
    state.pending_leader.is_none()
        && crate::adapters::tui::agent_window::is_top(state)
        && crate::adapters::tui::agent_engagement::editing(state)
}

/// What the editor's action is to the host: the standalone host runs it; the attached host holds
/// no registry, so a send becomes one request to the daemon and nothing else leaves it.
#[cfg(feature = "local-engage")]
fn engagement_effect(state: &mut TuiState, host: Host, action: InputAction) -> RouteEffect {
    match host {
        Host::Local => RouteEffect::Action(action),
        Host::Attached => {
            crate::adapters::tui::attached_agent::take(state, action);
            RouteEffect::Consumed
        }
    }
}

/// The agent window on top shields a parked private draft: only its way back acts.
#[cfg(feature = "local-engage")]
fn local_engagement_shielded(state: &TuiState) -> bool {
    crate::adapters::tui::agent_window::is_top(state)
        && crate::adapters::tui::agent_engagement::shielded(state)
}

/// The attached paste ingress borrows its text; checking ownership must not copy it.
pub fn blocks_paste(state: &TuiState) -> bool {
    too_small(state) || !state.modal_stack.is_empty() || state.pending_leader.is_some()
}

/// Borrowed text goes to the current editable owner, never its covered composer.
pub fn paste(state: &mut TuiState, text: &str, host: Host) -> Option<InputAction> {
    #[cfg(feature = "local-engage")]
    if too_small(state) || !local_engagement_owns_input(state) {
        crate::adapters::tui::agent_engagement::disarm(state);
    }
    #[cfg(feature = "local-engage")]
    if local_engagement_shielded(state) {
        return Some(InputAction::Consumed);
    }
    if too_small(state)
        || state.pending_leader.is_some()
        || state
            .modal_stack
            .top()
            .is_some_and(|frame| frame.surface == Surface::QuitConfirm)
    {
        return Some(InputAction::Consumed);
    }
    #[cfg(feature = "local-engage")]
    if local_engagement_owns_input(state) {
        return app::try_with_card_focus_reconcile(state, |state| {
            crate::adapters::tui::agent_engagement::paste(state, text);
            Some(InputAction::Consumed)
        });
    }
    app::try_with_card_focus_reconcile(state, |state| app::paste_query(state, text, host))
}

/// `None` lets the host's existing base/legacy dispatcher run. Only system events
/// may pass a live frame, and no user event acts below the minimum terminal size.
pub fn route(
    state: &mut TuiState,
    event: &DomainInputEvent,
    host: Host,
    facts: &LogFacts,
) -> Option<RouteEffect> {
    #[cfg(feature = "local-engage")]
    {
        let system = matches!(
            event,
            DomainInputEvent::Resize(..) | DomainInputEvent::FocusLost
        );
        if system || too_small(state) || !local_engagement_owns_input(state) {
            crate::adapters::tui::agent_engagement::disarm(state);
        }
    }
    if matches!(
        event,
        DomainInputEvent::Resize(..) | DomainInputEvent::FocusGained | DomainInputEvent::FocusLost
    ) {
        return None;
    }
    if too_small(state) {
        return Some(RouteEffect::Consumed);
    }
    let key = Key::from_domain(event).unwrap_or(Key::Other);
    #[cfg(feature = "local-engage")]
    if local_engagement_shielded(state) {
        return Some(if key == Key::Esc {
            let action = crate::adapters::tui::agent_window::on_key(state, key, host);
            engagement_effect(state, host, action)
        } else {
            RouteEffect::Consumed
        });
    }
    #[cfg(feature = "local-engage")]
    if local_engagement_owns_input(state) {
        if let DomainInputEvent::Paste(text) = event {
            crate::adapters::tui::agent_engagement::paste(state, text);
            return Some(RouteEffect::Consumed);
        }
        if Key::from_domain(event).is_some() {
            let action = crate::adapters::tui::agent_engagement::on_key(state, key);
            if key == Key::Esc {
                crate::adapters::tui::agent_engagement::disarm(state);
            }
            return Some(engagement_effect(state, host, action));
        }
    }
    #[cfg(feature = "session-visit")]
    if state
        .modal_stack
        .top()
        .is_some_and(|frame| frame.surface == Surface::SessionVisit)
        && matches!(key, Key::Ctrl('x') | Key::Ctrl('p') | Key::Ctrl('q'))
    {
        return Some(RouteEffect::Consumed);
    }
    if Key::from_domain(event).is_some()
        && state
            .modal_stack
            .top()
            .is_some_and(|frame| frame.surface == Surface::Decision)
    {
        decision_queue::clear_feedback(state);
    }
    if (!state.modal_stack.is_empty() || state.pending_leader.is_some())
        && matches!(key, Key::Char(c) if !c.is_control())
    {
        state.last_printable_at = Some(state.notifications.now());
    }
    // Quit owns every key even while a leader remains pending underneath it.
    if state
        .modal_stack
        .top()
        .is_some_and(|frame| frame.surface == Surface::QuitConfirm)
    {
        return Some(match quit_confirm::execute(state, host, key) {
            QuitKeyOutcome::Confirmed => RouteEffect::QuitConfirmed,
            QuitKeyOutcome::Cancelled | QuitKeyOutcome::Consumed => RouteEffect::Consumed,
        });
    }
    // Attached quit always precedes cards. Local frame/window owners use
    // their rows; base dispatch still clears prefixes and retains card policy.
    let quit_context = if host == Host::Attached {
        Some(Context::Global)
    } else if state.pending_leader.is_some() || !state.modal_stack.is_empty() {
        app::focus_context(state)
    } else {
        match app::focus_context(state) {
            Some(context @ (Context::ReverseSearch | Context::Autocomplete)) => Some(context),
            _ => None,
        }
    };
    if let Some(context) = quit_context
        && matches!(keymap::resolve(context, host, &[key]), Resolved::Hit(row)
            if matches!(row.command,
                CommandId::Global(GlobalCmd::QuitRequest)
                    | CommandId::Leader(LeaderCmd::QuitRequest)
                    | CommandId::Overlay(OverlayCmd::QuitRequest)))
    {
        return Some(RouteEffect::QuitRequest);
    }
    if state.pending_leader.is_some() {
        return Some(if Key::from_domain(event).is_none() {
            RouteEffect::Consumed
        } else if host == Host::Local {
            RouteEffect::Action(app::handle_leader_key(state, key))
        } else {
            RouteEffect::Leader
        });
    }
    if let DomainInputEvent::Paste(text) = event
        && let Some(action) = paste(state, text, host)
    {
        return Some(RouteEffect::Action(action));
    }
    let surface = state.modal_stack.top()?.surface;
    if surface == Surface::Decision && decision_queue::current(state, facts).is_none() {
        super::reducer::close(state, Surface::Decision);
        return route(state, event, host, facts);
    }
    // Search's Stage is its body: only this top owner permits wheel navigation.
    if surface == Surface::Search
        && let DomainInputEvent::MouseScroll(delta) = event
    {
        return Some(RouteEffect::Action(InputAction::MouseScroll(*delta)));
    }
    if matches!(surface, Surface::ToolInspector(_))
        && let DomainInputEvent::MouseScroll(delta) = event
    {
        return Some(RouteEffect::Action(
            crate::adapters::tui::tool_inspector::on_wheel(state, *delta),
        ));
    }
    if matches!(surface, Surface::BlockViewer(_))
        && let DomainInputEvent::MouseScroll(delta) = event
    {
        return Some(RouteEffect::Action(
            crate::adapters::tui::block_viewer::on_wheel(state, *delta),
        ));
    }
    // The thread window's wheel is state-only in both hosts.
    if surface == Surface::ThreadInspector
        && let DomainInputEvent::MouseScroll(delta) = event
    {
        crate::adapters::tui::thread_inspector::on_wheel(state, *delta);
        return Some(RouteEffect::Consumed);
    }
    // The hub's wheel is state-only too.
    if surface == Surface::MissionControl
        && let DomainInputEvent::MouseScroll(delta) = event
    {
        crate::adapters::tui::mission_control::keys::on_wheel(state, *delta);
        return Some(RouteEffect::Consumed);
    }
    if surface == Surface::ArtifactWindow
        && let DomainInputEvent::MouseScroll(delta) = event
    {
        crate::adapters::tui::artifact_window::on_wheel(state, *delta);
        return Some(RouteEffect::Consumed);
    }
    if surface == Surface::AgentWindow
        && let DomainInputEvent::MouseScroll(delta) = event
    {
        crate::adapters::tui::agent_window::on_wheel(state, *delta);
        return Some(RouteEffect::Consumed);
    }
    #[cfg(feature = "session-visit")]
    if host == Host::Local
        && surface == Surface::SessionVisit
        && let DomainInputEvent::MouseScroll(delta) = event
    {
        crate::adapters::tui::session_visit::on_visit_wheel(state, *delta);
        return Some(RouteEffect::Action(InputAction::Consumed));
    }
    if surface == Surface::TaskWindow
        && let DomainInputEvent::MouseScroll(delta) = event
    {
        crate::adapters::tui::task_window::on_wheel(state, *delta);
        return Some(RouteEffect::Consumed);
    }
    if surface == Surface::Adapters
        && let DomainInputEvent::MouseScroll(delta) = event
    {
        crate::adapters::tui::adapters_window::on_wheel(state, *delta);
        return Some(RouteEffect::Consumed);
    }
    if surface == Surface::History
        && let DomainInputEvent::MouseScroll(delta) = event
    {
        crate::adapters::tui::history_window::on_wheel(state, *delta);
        return Some(RouteEffect::Consumed);
    }
    if surface == Surface::Login && Key::from_domain(event).is_none() {
        return Some(RouteEffect::Action(
            crate::adapters::tui::handlers::login::on_key(state, event),
        ));
    }
    if Key::from_domain(event).is_none() {
        return Some(RouteEffect::Consumed);
    }
    if surface == Surface::CommandPalette && state.command_palette.refusal.take().is_some() {
        state.needs_redraw = true;
    }
    let context = super::frame_context(state, surface);
    if let Resolved::Hit(row) = keymap::resolve(context, host, &[key]) {
        match row.command {
            CommandId::Global(GlobalCmd::OpenLeader) => {
                app::open_leader(state);
                return Some(RouteEffect::Consumed);
            }
            CommandId::Input(InputCmd::OpenPalette) => {
                return Some(if host == Host::Local {
                    RouteEffect::Action(app::open_palette(state))
                } else {
                    RouteEffect::OpenPalette
                });
            }
            _ => {}
        }
    }
    // The reply field edits its own text; only `Enter`/`Esc` reach the attached host. On the
    // local host the same field is the sent frame's follow-up (story `agents-thread`): its own
    // keys resolve to the follow-up executor, never to a daemon.
    if context == Context::ThreadReply {
        let own = matches!(
            keymap::resolve(context, host, &[key]),
            Resolved::Hit(row) if matches!(row.command, CommandId::Thread(_))
        );
        return Some(if own && host == Host::Attached {
            RouteEffect::Frame(context)
        } else if own {
            RouteEffect::Action(crate::adapters::tui::thread_inspector::on_follow_up_key(
                state, key,
            ))
        } else {
            app::dispatch_frame_key(state, context, key, host);
            RouteEffect::Consumed
        });
    }
    if context == Context::InspectorSearch {
        let action = app::dispatch_frame_key(state, context, key, host);
        return Some(if host == Host::Local {
            RouteEffect::Action(action)
        } else {
            assert_eq!(
                action,
                InputAction::Consumed,
                "attached inspector is state-only"
            );
            RouteEffect::Consumed
        });
    }
    // A pending Visit open on the top frame turns the frame's Back key (`Esc`, `Ctrl+C`)
    // into "cancel the open" and nothing else; the next Back is the ordinary one.
    #[cfg(feature = "session-visit")]
    if host == Host::Local
        && matches!(surface, Surface::ToolInspector(_) | Surface::SessionVisit)
        && matches!(
            keymap::resolve(context, host, &[key]),
            Resolved::Hit(row) if matches!(
                row.command,
                CommandId::Tool(keymap::table_tool::ToolCmd::Back)
                    | CommandId::Mission(keymap::table_mission::MissionCmd::Back)
            )
        )
        && crate::adapters::tui::session_visit::cancel_opening(state)
    {
        return Some(RouteEffect::Action(InputAction::Consumed));
    }
    Some(match surface {
        #[cfg(feature = "session-visit")]
        Surface::ToolInspector(_)
            if host == Host::Local
                && matches!(
                    keymap::resolve(Context::ToolInspector, host, &[key]),
                    Resolved::Hit(row)
                        if row.command == CommandId::Tool(keymap::table_tool::ToolCmd::VisitSource)
                ) =>
        {
            RouteEffect::Action(InputAction::VisitCurrentSource)
        }
        Surface::ToolInspector(_) => RouteEffect::Action(
            crate::adapters::tui::tool_inspector::on_key(state, key, host),
        ),
        Surface::BlockViewer(_) => {
            RouteEffect::Action(crate::adapters::tui::block_viewer::on_key(state, key, host))
        }
        // The attached host executes the thread keys itself (its writer frames are async).
        Surface::ThreadInspector if host == Host::Local => RouteEffect::Action(
            match crate::adapters::tui::thread_inspector::on_key(state, key, host, None) {
                crate::adapters::tui::thread_inspector::ThreadOutcome::Page { earlier } => {
                    InputAction::ThreadPage { earlier }
                }
                crate::adapters::tui::thread_inspector::ThreadOutcome::Retract(
                    crate::adapters::tui::thread_inspector::RetractPlan::Item { peer, item },
                ) => InputAction::ThreadRetract { peer, item },
                _ => InputAction::Consumed,
            },
        ),
        Surface::ThreadInspector => RouteEffect::Frame(context),
        Surface::MissionControl if host == Host::Local => RouteEffect::Action(
            crate::adapters::tui::mission_control::keys::on_key(state, key, host),
        ),
        // The attached hub (Messages only) is state-only: its keys run here, nothing is sent.
        Surface::MissionControl => {
            let action = crate::adapters::tui::mission_control::keys::on_key(state, key, host);
            assert_eq!(
                action,
                InputAction::Consumed,
                "the attached hub has no host effect"
            );
            RouteEffect::Consumed
        }
        // The artifact window is local: an attached host never opens one.
        Surface::ArtifactWindow if host == Host::Local => RouteEffect::Action(
            crate::adapters::tui::artifact_window::on_key(state, key, host),
        ),
        Surface::ArtifactWindow => RouteEffect::Consumed,
        // The task window is local: an attached host never opens one. The agent window is the
        // standalone host's own, and the attached host's where it holds the instruction editor
        // (a local child of the daemon): state-only there, a send is queued for the daemon.
        Surface::AgentWindow if host == Host::Local => {
            RouteEffect::Action(crate::adapters::tui::agent_window::on_key(state, key, host))
        }
        #[cfg(feature = "local-engage")]
        Surface::AgentWindow => {
            let action = crate::adapters::tui::agent_window::on_key(state, key, host);
            engagement_effect(state, host, action)
        }
        #[cfg(feature = "session-visit")]
        Surface::SessionVisit if host == Host::Local => RouteEffect::Action(
            crate::adapters::tui::session_visit::on_visit_key(state, key, host),
        ),
        #[cfg(feature = "session-visit")]
        Surface::SessionVisit => RouteEffect::Consumed,
        Surface::TaskWindow if host == Host::Local => {
            RouteEffect::Action(crate::adapters::tui::task_window::on_key(state, key, host))
        }
        Surface::Adapters if host == Host::Local => RouteEffect::Action(
            crate::adapters::tui::adapters_window::on_key(state, key, host),
        ),
        // Attached (Story C-12 AC4) the Adapters window is state-only: Back and scroll, nothing
        // is sent.
        Surface::Adapters => {
            let action = crate::adapters::tui::adapters_window::on_key(state, key, host);
            assert_eq!(
                action,
                InputAction::Consumed,
                "the attached Adapters window has no host effect"
            );
            RouteEffect::Consumed
        }
        // The conversation frame is state-only on both hosts: a key edits the draft or queues a
        // request, and the host's tick carries it to the daemon, which judges it.
        Surface::PeerThread => {
            if crate::adapters::tui::conversation_ui::on_key(state, key)
                == crate::adapters::tui::conversation_ui::KeyOutcome::Leave
            {
                super::reducer::back(state);
            }
            RouteEffect::Consumed
        }
        Surface::History if host == Host::Local => RouteEffect::Action(
            crate::adapters::tui::history_window::on_key(state, key, host),
        ),
        Surface::Tour if host == Host::Local => {
            RouteEffect::Action(crate::adapters::tui::tour::on_key(state, key, host))
        }
        #[cfg(not(feature = "local-engage"))]
        Surface::AgentWindow => RouteEffect::Consumed,
        Surface::TaskWindow | Surface::History | Surface::Tour => RouteEffect::Consumed,
        Surface::Decision => match decision_queue::handle_domain_event(state, event, facts, host) {
            Some(PaneOutcome::Effect(effect)) if host == Host::Attached => {
                RouteEffect::Decision(effect)
            }
            Some(PaneOutcome::Effect(effect)) => RouteEffect::Action(effect.into_action()),
            Some(PaneOutcome::Quit) => RouteEffect::QuitRequest,
            // `c` on any decision frame copies the item's original text (both hosts).
            Some(PaneOutcome::Copy(text)) => {
                let copier = state.clipboard_copier.clone();
                match copier {
                    Some(copier) => crate::adapters::tui::handlers::clipboard::notify_copy(
                        state, &text, &*copier,
                    ),
                    None => crate::adapters::tui::handlers::clipboard::notify_copy(
                        state,
                        &text,
                        &crate::adapters::tui::clipboard::copy_to_clipboard,
                    ),
                }
                RouteEffect::Consumed
            }
            Some(PaneOutcome::Consumed) | None => RouteEffect::Consumed,
        },
        Surface::DecisionQueue => match decision_queue::handle_list_key(state, host, key, facts) {
            ListOutcome::Quit => RouteEffect::QuitRequest,
            ListOutcome::Consumed => RouteEffect::Consumed,
            ListOutcome::OpenTab {
                conversation_id,
                key,
            } => RouteEffect::Action(InputAction::OpenDecisionTab {
                conversation_id,
                key,
            }),
        },
        Surface::NotificationLog => match notification_log::handle_key(state, host, key, facts) {
            LogOutcome::Consumed | LogOutcome::Closed => RouteEffect::Consumed,
            LogOutcome::Quit => RouteEffect::QuitRequest,
            effect => RouteEffect::Log(effect),
        },
        Surface::Login => {
            RouteEffect::Action(crate::adapters::tui::handlers::login::on_key(state, event))
        }
        Surface::WaveOverlay if host == Host::Local => RouteEffect::Action(
            crate::adapters::tui::handlers::wave_overlay::on_key(state, key, host),
        ),
        Surface::Help
        | Surface::CommandPalette
        | Surface::ModelSelector
        | Surface::ProfileSwitcher
        | Surface::EffortPanel
        | Surface::UsagePanel
        | Surface::Search
        | Surface::BookmarkList
        | Surface::CrossSearch
            if host == Host::Local =>
        {
            RouteEffect::Action(app::dispatch_frame_key(state, context, key, host))
        }
        Surface::Help
        | Surface::CommandPalette
        | Surface::ModelSelector
        | Surface::ProfileSwitcher
        | Surface::EffortPanel
        | Surface::UsagePanel
        | Surface::Search
        | Surface::BookmarkList
        | Surface::CrossSearch
        | Surface::WaveOverlay => RouteEffect::Frame(context),
        Surface::QuitConfirm => unreachable!("Quit handled before the pending leader"),
    })
}
