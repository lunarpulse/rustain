//! The agent window (Story 21.7 A7, AC12): one agent's facts and its spooled transcript in a
//! frame of its own, opened by `Enter` on an Agents row. One window at a time (global like
//! S-THREAD and the artifact window): opening another agent retargets it.
//!
//! It is the artifact window's text window with an agent as its subject: the same body
//! ([`ArtifactWindowState`]: facts, then the transcript through `markdown_body::layout`,
//! Rendered by default, `v` Source, `/` line filter, RU-25 scrolling), the same key executor
//! and painter. What is the agent's own: `p` pauses a running agent or resumes a suspended one,
//! `x` asks to kill it (a decision, never a direct op), and `c` copies the transcript's
//! **original** text, refused above the 8 MiB bound before any string is built.
//!
//! The window follows its agent: every registry refresh ([`refresh`]) re-reads the facts and
//! the cached tail; when the agent is no longer in the roster the window keeps its last facts
//! under `This agent is no longer running.` and `[Esc] Back` (the stale copy of RU-9). There are
//! no tool-call rows and no `[Enter] Inspect`: a subagent's tool calls are recorded nowhere the
//! TUI can read (PC-2, DF-21-7-AGENT-TOOL-CALLS-UNPROJECTED), and no `m` Change model / `t`
//! Update tools: no per-agent model or tool capability exists (RU-21-7-11).

use crate::adapters::tui::app::InputAction;
use crate::adapters::tui::artifact_window::{
    self as text, ArtifactBody, ArtifactWindowState, Slot,
};
use crate::adapters::tui::keymap::table_mission::MissionCmd;
use crate::adapters::tui::keymap::{CommandId, Context, Host, Key};
use crate::adapters::tui::presentation::{Surface, reducer};
use crate::adapters::tui::state::TuiState;
use crate::adapters::tui::widgets::agent_panel;
use crate::domain::models::AgentId;
use crate::domain::models::subagent_view::AgentRowView;

/// What the window says when the agent has written nothing.
const NO_OUTPUT: &str = "no output yet";
/// The line a vanished agent's window opens with.
pub const GONE: &str = "This agent is no longer running.";
/// The spool tail the registry cache keeps per agent (bytes): a transcript this long is a tail.
pub const TAIL_BYTES: usize = 8192;

pub struct AgentWindowState {
    pub agent_id: AgentId,
    /// The facts and the transcript: the artifact window's text window.
    pub text: ArtifactWindowState,
    /// The agent as the roster last showed it (what the stale copy keeps saying).
    row: Option<AgentRowView>,
    /// The agent has left the roster.
    pub gone: bool,
    /// The facts are the daemon's page, not a local registry's row: the header says only what
    /// the roster row said (a name, a state, who owns it) and the body is the daemon's page.
    daemon: bool,
    /// The transcript the window last showed (kept when the agent leaves the roster).
    tail: String,
    /// The protected local instruction editor's view of this window (never the draft text).
    #[cfg(feature = "local-engage")]
    pub(crate) engagement: crate::adapters::tui::agent_engagement::WindowEngagement,
}

impl std::fmt::Debug for AgentWindowState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentWindowState")
            .field("agent_id", &self.agent_id)
            .field("gone", &self.gone)
            .finish_non_exhaustive()
    }
}

/// The header (facts) and the body of the window for the roster as it is now.
fn content(
    agent_id: &AgentId,
    row: Option<&AgentRowView>,
    gone: bool,
    daemon: bool,
    entries: &[AgentRowView],
    tail: &str,
) -> (String, ArtifactBody) {
    let mut header = String::new();
    if gone {
        header.push_str(GONE);
        header.push('\n');
    }
    match row {
        Some(row) if daemon => header.push_str(&agent_panel::daemon_facts(row)),
        Some(row) => header.push_str(&agent_panel::facts(row, entries)),
        None => {
            header.push_str("Agent: ");
            header.push_str(agent_id.as_str());
        }
    }
    if tail.len() >= TAIL_BYTES {
        header.push_str("\nTranscript: the last 8 KiB of the output (earlier output is not kept)");
    }
    (header, ArtifactBody::Source(tail.as_bytes().to_vec()))
}

impl AgentWindowState {
    /// A window on `agent_id`: its facts from the roster, its transcript from the cached tail.
    #[must_use]
    pub fn new(agent_id: AgentId, entries: &[AgentRowView], tail: &str) -> Self {
        Self::build(agent_id, entries, tail, false)
    }

    /// A window on a child of the daemon (attached host): `tail` is the page the daemon sent.
    #[must_use]
    pub fn of_daemon(agent_id: AgentId, entries: &[AgentRowView], tail: &str) -> Self {
        Self::build(agent_id, entries, tail, true)
    }

    fn build(agent_id: AgentId, entries: &[AgentRowView], tail: &str, daemon: bool) -> Self {
        let row = entries
            .iter()
            .find(|entry| entry.agent_id == agent_id)
            .cloned();
        let gone = row.is_none();
        let (header, body) = content(&agent_id, row.as_ref(), gone, daemon, entries, tail);
        Self {
            text: ArtifactWindowState::new(agent_id.as_str().to_owned(), header, body)
                .with_empty_text(NO_OUTPUT),
            agent_id,
            row,
            gone,
            daemon,
            tail: tail.to_owned(),
            #[cfg(feature = "local-engage")]
            engagement: Default::default(),
        }
    }

    /// Follow the roster: new facts, the cached tail, and the stale copy once the agent left.
    /// `tail` is the cache's entry for the agent: `None` for a live agent with no output yet
    /// clears the transcript, but for a vanished agent (its cache entry was dropped with it)
    /// the window keeps the last transcript it showed, so the stale copy still reads and copies.
    pub fn follow(&mut self, entries: &[AgentRowView], tail: Option<&str>) {
        match entries.iter().find(|entry| entry.agent_id == self.agent_id) {
            Some(row) => {
                self.row = Some(row.clone());
                self.gone = false;
            }
            None => self.gone = true,
        }
        match tail {
            Some(tail) => tail.clone_into(&mut self.tail),
            None if !self.gone => self.tail.clear(),
            None => {}
        }
        let (header, body) = content(
            &self.agent_id,
            self.row.as_ref(),
            self.gone,
            self.daemon,
            entries,
            &self.tail,
        );
        self.text.replace(header, body);
    }

    /// The agent as the roster last showed it.
    #[must_use]
    pub fn row(&self) -> Option<&AgentRowView> {
        self.row.as_ref()
    }

    /// The frame title, `Agent · <type>` (the type is untrusted: sanitized by the painter's
    /// title path before it reaches a cell).
    #[must_use]
    pub fn title(&self) -> String {
        title_of(self.agent_id.as_str(), self.row.as_ref())
    }
}

fn title_of(id: &str, row: Option<&AgentRowView>) -> String {
    let label = row.map_or_else(|| id.to_owned(), |row| row.subagent_type.clone());
    format!(
        "Agent · {}",
        crate::domain::services::peer_text::sanitize_display_line(&label)
    )
}

fn get(state: &TuiState) -> Option<&ArtifactWindowState> {
    state.agent_window.as_ref().map(|window| &window.text)
}

fn get_mut(state: &mut TuiState) -> Option<&mut ArtifactWindowState> {
    state.agent_window.as_mut().map(|window| &mut window.text)
}

pub(crate) const SLOT: Slot = Slot {
    surface: Surface::AgentWindow,
    context: Context::AgentWindow,
    copy: MissionCmd::CopyTranscript,
    noun: "agent transcript",
    get,
    get_mut,
};

/// Open (or retarget) the agent window on `agent_id` from the cached roster and tail.
pub fn open(state: &mut TuiState, agent_id: AgentId) {
    let tail = state
        .agent_panel_state
        .spool_tail_cache
        .get(&agent_id)
        .map_or("", String::as_str);
    let mut window = AgentWindowState::new(
        agent_id.clone(),
        &state.agent_panel_state.cached_entries,
        tail,
    );
    window
        .text
        .set_lossy(state.agent_panel_state.lossy_tails.contains(&agent_id));
    let title = window.title();
    reducer::open_agent_window(state, window, title);
    // Opening the window is the inspection of a failed attempt: it settles that attempt's cue
    // (Story 26.5) and no other agent's; the failure itself stays in the roster.
    let failed = state.agent_panel_state.cached_entries.iter().any(|entry| {
        entry.agent_id == agent_id
            && entry.current_status == crate::domain::models::NodeState::Failed
    });
    if failed && state.attention.settle(&agent_id) {
        crate::adapters::tui::mission_control::agents::sync(state);
    }
}

/// The registry cache changed: the open window follows its agent (a retitled agent retitles
/// the frame). A vanished agent's cache entry is gone, so the window keeps the transcript it
/// last showed ([`AgentWindowState::follow`]).
pub fn refresh(state: &mut TuiState) {
    // The attached host holds no registry: its page follows the daemon's roster instead.
    if state.roster.attached() {
        return;
    }
    let Some(window) = state.agent_window.as_mut() else {
        return;
    };
    let panel = &state.agent_panel_state;
    let tail = panel
        .spool_tail_cache
        .get(&window.agent_id)
        .map(String::as_str);
    window.follow(&panel.cached_entries, tail);
    if tail.is_some() {
        window
            .text
            .set_lossy(panel.lossy_tails.contains(&window.agent_id));
    }
    let title = window.title();
    if let Some(frame) = state
        .modal_stack
        .all_frames_mut()
        .find(|frame| frame.surface == Surface::AgentWindow)
    {
        frame.tool_title = Some(title);
    }
    state.needs_redraw = true;
}

/// The agent window is the top frame.
#[must_use]
pub fn is_top(state: &TuiState) -> bool {
    text::is_top_in(state, &SLOT)
}

/// The filter field of the window is open (a text context of the frame).
#[must_use]
pub fn search_editing(state: &TuiState) -> bool {
    text::search_editing_in(state, &SLOT)
}

/// What `p` would do now: the pause or resume label of a live agent, `None` where the rail
/// paints no hint and the key is inert.
#[must_use]
pub fn pause_label(state: &TuiState) -> Option<&'static str> {
    // Attached, the page is a view of the daemon's child: pausing is the standalone host's.
    if state.roster.attached() {
        return None;
    }
    let row = state.agent_window.as_ref().filter(|w| !w.gone)?.row()?;
    agent_panel::pause_label(row.current_status)
}

/// Whether `x` is offered now.
#[must_use]
pub fn can_kill(state: &TuiState) -> bool {
    !state.roster.attached()
        && state
            .agent_window
            .as_ref()
            .filter(|window| !window.gone)
            .and_then(AgentWindowState::row)
            .is_some_and(agent_panel::can_kill)
}

pub(crate) fn on_key(state: &mut TuiState, key: Key, host: Host) -> InputAction {
    #[cfg(feature = "local-engage")]
    if crate::adapters::tui::agent_engagement::shielded(state) {
        if is_top(state) && key == Key::Esc {
            reducer::back(state);
        }
        return InputAction::Consumed;
    }
    #[cfg(feature = "local-engage")]
    if crate::adapters::tui::agent_engagement::editing(state) {
        return crate::adapters::tui::agent_engagement::on_key(state, key);
    }
    text::on_key_in(
        state,
        key,
        host,
        &SLOT,
        &mut |state, command| match command {
            #[cfg(feature = "local-engage")]
            CommandId::Mission(MissionCmd::Engage) => {
                crate::adapters::tui::agent_engagement::open(state);
                Some(InputAction::Consumed)
            }
            CommandId::Mission(MissionCmd::Pause) => {
                let live = state
                    .agent_window
                    .as_ref()
                    .is_some_and(|window| window.text.live().pause);
                let id = state
                    .agent_window
                    .as_ref()
                    .map(|window| window.agent_id.clone());
                Some(match id {
                    Some(id) if live => InputAction::AgentPauseResume(id),
                    _ => InputAction::Consumed,
                })
            }
            CommandId::Mission(MissionCmd::Kill) => {
                let live = state
                    .agent_window
                    .as_ref()
                    .is_some_and(|window| window.text.live().kill);
                let id = state
                    .agent_window
                    .as_ref()
                    .map(|window| window.agent_id.clone());
                Some(match id {
                    Some(id) if live => InputAction::AgentKill(id),
                    _ => InputAction::Consumed,
                })
            }
            _ => None,
        },
    )
}

pub(crate) fn on_wheel(
    state: &mut TuiState,
    delta: crate::domain::models::view_state::ScrollDelta,
) {
    #[cfg(feature = "local-engage")]
    if crate::adapters::tui::agent_engagement::editing(state) {
        crate::adapters::tui::agent_engagement::disarm(state);
        return;
    }
    text::on_wheel_in(state, &SLOT, delta);
}

pub(crate) fn search_changed(state: &mut TuiState) {
    text::search_changed_in(state, &SLOT);
}

pub(crate) fn accept_search(state: &mut TuiState) {
    text::accept_search_in(state, &SLOT);
}

pub(crate) fn clear_search(state: &mut TuiState) {
    text::clear_search_in(state, &SLOT);
}

/// The raw press-only rule of the frame (RU-29).
pub(crate) fn ignores_raw_key(state: &TuiState, key: &crossterm::event::KeyEvent) -> bool {
    #[cfg(feature = "local-engage")]
    if crate::adapters::tui::agent_engagement::editing(state) {
        return crate::adapters::tui::agent_engagement::ignores_raw_key(key);
    }
    text::ignores_raw_key_in(state, &SLOT, key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::NodeState;
    use crate::domain::models::subagent_view::OwnershipKind;

    #[cfg(feature = "local-engage")]
    use crate::adapters::tui::agent_engagement as engage;
    #[cfg(feature = "local-engage")]
    use crate::infrastructure::subagent::{
        LocalEngageRefusal, LocalEngageStatus, LocalEngageTarget,
    };

    fn entry(name: &str, status: NodeState) -> AgentRowView {
        AgentRowView {
            isolated: false,
            agent_id: AgentId::new(),
            parent_id: AgentId::root(),
            subagent_type: name.to_owned(),
            spawned_at: 0,
            depth: 1,
            current_status: status,
            ownership: OwnershipKind::Owned,
            effective_model: "m".to_owned(),
            tools_summary: "t".to_owned(),
            tokens_in: 1,
            tokens_out: 2,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            reasoning_tokens: None,
            turns: 3,
            wait_reason: None,
            waiting_since: None,
        }
    }

    #[cfg(feature = "local-engage")]
    fn target(row: &AgentRowView) -> LocalEngageTarget {
        LocalEngageTarget {
            root: "main".into(),
            attempt: row.agent_id.clone(),
        }
    }

    #[cfg(feature = "local-engage")]
    fn agent_screen(state: &TuiState, width: u16, height: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|frame| {
            let area = frame.area();
            crate::adapters::tui::widgets::agent_window::render(frame, area, state, "Agent", true);
        })
        .unwrap();
        let buffer = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..height {
            if y > 0 {
                screen.push('\n');
            }
            for x in 0..width {
                screen.push_str(buffer[(x, y)].symbol());
            }
        }
        screen
    }

    #[cfg(feature = "local-engage")]
    fn paint_agent(state: &TuiState) {
        let _ = agent_screen(state, 80, 24);
    }

    #[cfg(feature = "local-engage")]
    fn press(state: &mut TuiState, key: Key) -> InputAction {
        on_key(state, key, Host::Local)
    }

    #[cfg(feature = "local-engage")]
    fn draft(state: &TuiState) -> &str {
        engage::current(state).unwrap().field.as_str()
    }

    #[cfg(feature = "local-engage")]
    #[test]
    fn protected_instruction_parks_by_exact_source_and_only_explicit_send_issues_once() {
        let mut state = TuiState::new(80, 24);
        let first = entry("same alias", NodeState::Running);
        let other = entry("same alias", NodeState::Running);
        let key = target(&first);
        let other_key = target(&other);
        state.agent_panel_state.cached_entries = vec![first, other];
        state
            .agent_panel_state
            .spool_tail_cache
            .insert(key.attempt.clone(), "private tail".into());
        state.input_buffer = "main draft".into();
        state.cursor_position = 3;

        open(&mut state, key.attempt.clone());
        paint_agent(&state);
        press(&mut state, Key::Char('e'));
        assert!(
            !engage::editing(&state),
            "the live-looking row alone grants nothing"
        );
        engage::sync_source(&mut state, Some(&key), Ok(()));
        paint_agent(&state);
        press(&mut state, Key::Char('e'));
        assert!(engage::editing(&state));
        assert!(draft(&state).is_empty());
        engage::paste(&mut state, "read only");
        press(&mut state, Key::Enter);
        engage::paste(&mut state, "report\nfacts");
        press(&mut state, Key::Esc);
        assert!(!engage::editing(&state));
        open(&mut state, other_key.attempt.clone());
        engage::sync_source(&mut state, Some(&other_key), Ok(()));
        paint_agent(&state);
        press(&mut state, Key::Char('e'));
        assert!(draft(&state).is_empty(), "no alias retarget");
        press(&mut state, Key::Esc);

        open(&mut state, key.attempt.clone());
        engage::sync_source(&mut state, Some(&key), Ok(()));
        paint_agent(&state);
        press(&mut state, Key::Char('e'));
        paint_agent(&state);
        press(&mut state, Key::Ctrl('x'));
        let sent = press(&mut state, Key::Enter);
        let InputAction::SendLocalEngagement(command) = sent else {
            panic!("expected addressed command");
        };
        assert_eq!(command.target, key);
        assert_eq!(command.text, "read only\nreport\nfacts");
        assert!(engage::issued(&state, &command));
        let accepted = LocalEngageStatus::Accepted;
        engage::set_status(&mut state, &key, &command.correlation, accepted);
        press(&mut state, Key::Ctrl('x'));
        assert_eq!(press(&mut state, Key::Enter), InputAction::Consumed);
        assert!(!engage::issued(&state, &command));
        let long_request = format!("{}END-OF-ID", "0123456789".repeat(12));
        let attached = LocalEngageStatus::Attached {
            request: long_request,
        };
        engage::set_status(&mut state, &key, &command.correlation, attached);
        let mut end_seen = false;
        for _ in 0..20 {
            let page = agent_screen(&state, 40, 6);
            assert!(
                page.contains("Receipt: Attached"),
                "compact status never scrolls away"
            );
            if page.contains("END-OF-ID") {
                end_seen = true;
                break;
            }
            press(&mut state, Key::PageDown);
        }
        assert!(
            end_seen,
            "the whole exact request is reachable in a short frame"
        );
        let refused = LocalEngageStatus::Refused {
            reason: LocalEngageRefusal::Suspended,
        };
        engage::set_status(&mut state, &key, &command.correlation, refused);
        assert_eq!(draft(&state), command.text);

        state.local_read_only = true;
        paint_agent(&state);
        press(&mut state, Key::Ctrl('x'));
        assert_eq!(press(&mut state, Key::Enter), InputAction::Consumed);
        state.local_read_only = false;
        let wrong_root = LocalEngageTarget {
            root: "another Main".into(),
            attempt: key.attempt.clone(),
        };
        engage::sync_source(&mut state, Some(&wrong_root), Ok(()));
        assert!(
            !engage::source_ready(&state),
            "the original window cannot rebind to another root"
        );
        let observed = Some((&key, &command.correlation));
        assert_eq!(engage::observed(&state), observed);
        let shield = agent_screen(&state, 60, 8);
        assert!(shield.contains("draft parked privately"));
        assert!(!shield.contains("read only"));
        assert!(!shield.contains("private tail"));
        assert!(!engage::editing(&state));
        assert_eq!(draft(&state), command.text);
        engage::sync_source(&mut state, Some(&key), Ok(()));
        assert!(
            !engage::editing(&state),
            "a regained source cannot reopen or send the draft"
        );
        paint_agent(&state);
        press(&mut state, Key::Char('e'));
        assert_eq!(draft(&state), command.text);
        assert_eq!(state.input_buffer, "main draft");
        assert_eq!(state.cursor_position, 3);
    }

    #[cfg(feature = "local-engage")]
    #[test]
    fn full_instruction_book_refuses_a_new_attempt_without_evicting_parked_text() {
        let mut state = TuiState::new(80, 24);
        let mut targets = Vec::new();
        for _ in 0..=engage::MAX_DIRTY {
            let row = entry("same alias", NodeState::Running);
            targets.push(target(&row));
            state.agent_panel_state.cached_entries.push(row);
        }
        for (i, key) in targets.iter().enumerate() {
            open(&mut state, key.attempt.clone());
            engage::sync_source(&mut state, Some(key), Ok(()));
            paint_agent(&state);
            press(&mut state, Key::Char('e'));
            if i == engage::MAX_DIRTY {
                assert!(!engage::editing(&state));
                assert!(agent_screen(&state, 80, 24).contains("Drafts full"));
            } else {
                engage::paste(&mut state, key.attempt.as_str());
                press(&mut state, Key::Esc);
            }
        }
        for key in &targets[..engage::MAX_DIRTY] {
            open(&mut state, key.attempt.clone());
            engage::sync_source(&mut state, Some(key), Ok(()));
            paint_agent(&state);
            press(&mut state, Key::Char('e'));
            assert_eq!(draft(&state), key.attempt.as_str());
        }
    }

    /// The press a terminal sends for `key` (the local host's raw input).
    #[cfg(feature = "local-engage")]
    fn key_event(key: Key) -> crossterm::event::KeyEvent {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers as M};
        let (code, mods) = match key {
            Key::Char(c) if c.is_ascii_uppercase() => (KeyCode::Char(c), M::SHIFT),
            Key::Char(c) => (KeyCode::Char(c), M::NONE),
            Key::Ctrl(c) => (KeyCode::Char(c), M::CONTROL),
            Key::Alt(c) => (KeyCode::Char(c), M::ALT),
            Key::Enter => (KeyCode::Enter, M::NONE),
            Key::ShiftEnter => (KeyCode::Enter, M::SHIFT),
            Key::CtrlEnter => (KeyCode::Enter, M::CONTROL),
            Key::AltEnter => (KeyCode::Enter, M::ALT),
            Key::Esc => (KeyCode::Esc, M::NONE),
            Key::Tab => (KeyCode::Tab, M::NONE),
            Key::ShiftTab => (KeyCode::BackTab, M::SHIFT),
            Key::Backspace => (KeyCode::Backspace, M::NONE),
            Key::Delete => (KeyCode::Delete, M::NONE),
            Key::Up => (KeyCode::Up, M::NONE),
            Key::Down => (KeyCode::Down, M::NONE),
            Key::Left => (KeyCode::Left, M::NONE),
            Key::Right => (KeyCode::Right, M::NONE),
            Key::Home => (KeyCode::Home, M::NONE),
            Key::End => (KeyCode::End, M::NONE),
            Key::PageUp => (KeyCode::PageUp, M::NONE),
            Key::PageDown => (KeyCode::PageDown, M::NONE),
            Key::F(n) => (KeyCode::F(n), M::NONE),
            Key::Other => (KeyCode::Insert, M::NONE),
            Key::Combo(c, bits) => {
                let mut mods = M::NONE;
                for (bit, held) in [(1, M::CONTROL), (2, M::ALT), (4, M::SHIFT)] {
                    if bits & bit != 0 {
                        mods |= held;
                    }
                }
                (KeyCode::Char(c), mods)
            }
        };
        KeyEvent::new(code, mods)
    }

    /// The local front door: the raw press filter, then `handle_input` -> `presentation::route`.
    #[cfg(feature = "local-engage")]
    fn door(state: &mut TuiState, key: Key) -> String {
        use crate::adapters::tui::app::{convert_crossterm_event, handle_operator_input};
        let raw = crossterm::event::Event::Key(key_event(key));
        let mouse = crate::domain::models::MouseConfig::default();
        let action = convert_crossterm_event(&raw, &mouse)
            .and_then(|event| handle_operator_input(state, &raw, &event));
        match action {
            Some(InputAction::SendLocalEngagement(command)) => format!("Send {:?}", command.text),
            other => format!("{other:?}"),
        }
    }

    /// A painted agent window on one running owned worker whose exact source the host granted;
    /// Main holds its own draft and caret.
    #[cfg(feature = "local-engage")]
    fn granted() -> TuiState {
        let mut state = TuiState::new(80, 24);
        let row = entry("worker", NodeState::Running);
        let key = target(&row);
        state.agent_panel_state.cached_entries = vec![row];
        state.input_buffer = "main draft".into();
        state.cursor_position = 3;
        open(&mut state, key.attempt.clone());
        engage::sync_source(&mut state, Some(&key), Ok(()));
        paint_agent(&state);
        state
    }

    /// The editor opened through the window's `e` row on `text`, painted (its send hint is live).
    #[cfg(feature = "local-engage")]
    fn editor(text: &str) -> TuiState {
        let mut state = granted();
        assert_eq!(door(&mut state, Key::Char('e')), "Some(Consumed)");
        assert!(engage::editing(&state));
        engage::paste(&mut state, text);
        paint_agent(&state);
        state
    }

    #[cfg(feature = "local-engage")]
    fn view(state: &TuiState) -> &engage::WindowEngagement {
        &state.agent_window.as_ref().unwrap().engagement
    }

    #[cfg(feature = "local-engage")]
    fn salient(state: &TuiState) -> String {
        let w = view(state);
        let mode = if engage::editing(state) {
            "editing"
        } else {
            "parked"
        };
        format!(
            "{mode} draft={:?} top={} notice={:?} main={:?}@{}",
            engage::current(state).map(|slot| slot.field.as_str()),
            w.detail_top.get(),
            w.notice,
            state.input_buffer,
            state.cursor_position
        )
    }

    #[cfg(feature = "local-engage")]
    fn main_untouched(state: &TuiState) {
        assert_eq!(state.input_buffer, "main draft");
        assert_eq!(state.cursor_position, 3);
    }

    #[cfg(feature = "local-engage")]
    fn label(context: Context, command: MissionCmd) -> &'static str {
        let wanted = CommandId::Mission(command);
        crate::adapters::tui::keymap::table()
            .iter()
            .find(|row| row.context == context && row.command == wanted)
            .map_or("?", |row| row.label)
    }

    /// `[key] Label`: the rail of `command`'s row in `context` and that row's own label.
    #[cfg(feature = "local-engage")]
    fn hint(context: Context, command: MissionCmd) -> String {
        let key = crate::adapters::tui::keymap::render::rail(context, command);
        format!("{key} {}", label(context, command))
    }

    /// Row `y` of a painted screen without the frame's side borders.
    #[cfg(feature = "local-engage")]
    fn painted_row(screen: &str, y: usize) -> &str {
        let row = screen.lines().nth(y).unwrap_or_default();
        row.trim_matches('│').trim_end()
    }

    /// Every `EngageEditor` row (registry order) and the window's `e` row are driven by value
    /// through the front door; a key with no row and no field edit changes nothing.
    #[cfg(feature = "local-engage")]
    #[test]
    fn every_editor_row_has_a_by_value_witness_and_rowless_keys_do_nothing() {
        use crate::adapters::tui::keymap::resolve::rows_of;
        use crate::adapters::tui::keymap::{Resolved, resolve};

        #[rustfmt::skip]
        const WITNESSES: &[(&[Key], &str)] = &[
            (&[Key::Enter], "Some(Consumed) | editing draft=Some(\"ab\\n\") top=0 notice=None main=\"main draft\"@3"),
            (&[Key::Esc], "Some(Consumed) | parked draft=Some(\"ab\") top=0 notice=None main=\"main draft\"@3"),
            (&[Key::PageUp], "Some(Consumed) | editing draft=Some(\"ab\") top=0 notice=None main=\"main draft\"@3"),
            (&[Key::PageDown], "Some(Consumed) | editing draft=Some(\"ab\") top=2 notice=None main=\"main draft\"@3"),
            (&[Key::Ctrl('x'), Key::Enter], "Send \"ab\" | editing draft=Some(\"ab\") top=0 notice=None main=\"main draft\"@3"),
            // Without a retained copy the chord is typed text.
            (&[Key::Ctrl('x'), Key::Char('c')], "Some(Consumed) | editing draft=Some(\"abc\") top=0 notice=None main=\"main draft\"@3"),
        ];

        let rows: Vec<&[Key]> = rows_of(Context::EngageEditor, Host::Local)
            .map(|row| row.keys)
            .collect();
        let witnessed: Vec<&[Key]> = WITNESSES.iter().map(|(keys, _)| *keys).collect();
        assert_eq!(rows, witnessed, "one witness per row, in registry order");
        for (keys, expect) in WITNESSES {
            let mut state = editor("ab");
            let mut last = String::new();
            for key in *keys {
                last = door(&mut state, *key);
            }
            let got = format!("{last} | {}", salient(&state));
            assert_eq!(got, *expect, "{keys:?}");
        }

        let open_row = resolve(Context::AgentWindow, Host::Local, &[Key::Char('e')]);
        let Resolved::Hit(row) = open_row else {
            panic!("the agent window binds `e`");
        };
        assert_eq!(row.command, CommandId::Mission(MissionCmd::Engage));
        let mut state = granted();
        let opened = door(&mut state, Key::Char('e'));
        let expect =
            "Some(Consumed) | editing draft=Some(\"\") top=0 notice=None main=\"main draft\"@3";
        assert_eq!(format!("{opened} | {}", salient(&state)), expect);

        let mut swept = 0;
        for key in Key::universe() {
            let own = !matches!(
                resolve(Context::EngageEditor, Host::Local, &[key]),
                Resolved::Miss
            );
            let edits = matches!(
                resolve(Context::CaretField, Host::Local, &[key]),
                Resolved::Hit(row) if matches!(row.command, CommandId::Field(_))
            );
            let typed = matches!(key, Key::Char(c) if !c.is_control());
            if own || edits || typed {
                continue;
            }
            let mut state = editor("ab");
            let before = salient(&state);
            let got = door(&mut state, key);
            assert!(
                matches!(got.as_str(), "None" | "Some(Consumed)"),
                "{key:?} returned {got}"
            );
            assert_eq!(salient(&state), before, "{key:?} changed the editor");
            swept += 1;
        }
        assert!(swept > 40, "the sweep ran ({swept} keys)");
    }

    /// `Enter` alone is a newline; `Ctrl+X` then `Enter` sends only a draft whose send hint was
    /// painted and that nothing blocks; `Esc` parks; `PgUp`/`PgDn` page the receipt details.
    /// Main's draft and caret never change.
    #[cfg(feature = "local-engage")]
    #[test]
    fn editor_keys_send_only_a_painted_unblocked_draft_through_the_front_door() {
        // Typed after opening and not painted since: the send hint is not live.
        let mut state = granted();
        assert_eq!(door(&mut state, Key::Char('e')), "Some(Consumed)");
        engage::paste(&mut state, "ab");
        assert_eq!(door(&mut state, Key::Ctrl('x')), "Some(Consumed)");
        assert_eq!(door(&mut state, Key::Enter), "Some(Consumed)");
        assert_eq!(draft(&state), "ab", "a blocked prefix swallows the Enter");
        paint_agent(&state);
        assert_eq!(door(&mut state, Key::Enter), "Some(Consumed)");
        assert_eq!(draft(&state), "ab\n", "plain Enter is a newline");
        assert_eq!(door(&mut state, Key::Ctrl('x')), "Some(Consumed)");
        assert_eq!(door(&mut state, Key::Char('c')), "Some(Consumed)");
        assert_eq!(draft(&state), "ab\nc", "a non-completing key is typed");
        assert_eq!(door(&mut state, Key::Ctrl('x')), "Some(Consumed)");
        assert_eq!(door(&mut state, Key::Enter), "Send \"ab\\nc\"");
        // One receipt at a time: the pending instruction blocks a second send.
        assert_eq!(door(&mut state, Key::Ctrl('x')), "Some(Consumed)");
        assert_eq!(door(&mut state, Key::Enter), "Some(Consumed)");
        assert_eq!(draft(&state), "ab\nc");
        main_untouched(&state);

        // An empty draft: the hint is painted, the send is blocked and says why.
        let mut state = editor("");
        assert_eq!(door(&mut state, Key::Ctrl('x')), "Some(Consumed)");
        assert_eq!(door(&mut state, Key::Enter), "Some(Consumed)");
        assert_eq!(draft(&state), "");
        assert_eq!(view(&state).notice, Some("Write an instruction first"));
        main_untouched(&state);

        // A long receipt pages in a short frame; Esc parks the draft and keeps it.
        let mut state = editor("ab");
        assert_eq!(door(&mut state, Key::Ctrl('x')), "Some(Consumed)");
        assert_eq!(door(&mut state, Key::Enter), "Send \"ab\"");
        let (key, id) = engage::observed(&state).unwrap();
        let (key, id) = (key.clone(), id.clone());
        let attached = LocalEngageStatus::Attached {
            request: "0123456789".repeat(13),
        };
        assert!(engage::set_status(&mut state, &key, &id, attached));
        let _ = agent_screen(&state, 40, 6);
        let page = view(&state).detail_page.get();
        assert!(page > 0);
        assert_eq!(door(&mut state, Key::PageDown), "Some(Consumed)");
        assert_eq!(view(&state).detail_top.get(), page);
        let _ = agent_screen(&state, 40, 6);
        assert_eq!(door(&mut state, Key::PageUp), "Some(Consumed)");
        assert_eq!(view(&state).detail_top.get(), 0);
        assert_eq!(door(&mut state, Key::Esc), "Some(Consumed)");
        assert!(!engage::editing(&state));
        assert_eq!(draft(&state), "ab");
        main_untouched(&state);
    }

    /// At 80x24 every key hint the window and the editor paint is the registry rail of its row
    /// followed by that row's label: the entry, the send (unarmed, armed, narrow), the editor
    /// rail with and without the detail pages, and the shield's way back.
    #[cfg(feature = "local-engage")]
    #[test]
    fn every_key_hint_the_editor_paints_at_80x24_is_its_registry_rail() {
        use crate::adapters::tui::keymap::render::{rail_pair, rail_rest};

        let state = granted();
        let screen = agent_screen(&state, 80, 24);
        let entry_hint = format!(" {} ", hint(Context::AgentWindow, MissionCmd::Engage));
        assert!(painted_row(&screen, 23).contains(&entry_hint), "{screen}");

        let mut state = editor("ab");
        let slot = engage::current(&state).unwrap();
        let attempt = slot.target.attempt.as_str().to_owned();
        let cx = Context::EngageEditor;
        let send = format!("{} to {attempt}", hint(cx, MissionCmd::EngageSend));
        let foot = format!(
            "{}  {}",
            hint(cx, MissionCmd::EngageNewline),
            hint(cx, MissionCmd::EngagePark)
        );
        let screen = agent_screen(&state, 80, 24);
        assert_eq!(painted_row(&screen, 21), send, "{screen}");
        assert_eq!(painted_row(&screen, 22), foot, "{screen}");
        // Too narrow for the attempt: the send hint keeps its whole key and label.
        let narrow = agent_screen(&state, 26, 24);
        let short = hint(cx, MissionCmd::EngageSend);
        assert_eq!(painted_row(&narrow, 21), short, "{narrow}");

        assert_eq!(door(&mut state, Key::Ctrl('x')), "Some(Consumed)");
        let rest = rail_rest(cx, MissionCmd::EngageSend, 1);
        let armed = format!("{rest} {} to {attempt}", label(cx, MissionCmd::EngageSend));
        let screen = agent_screen(&state, 80, 24);
        assert_eq!(painted_row(&screen, 21), armed, "{screen}");

        assert_eq!(door(&mut state, Key::Enter), "Send \"ab\"");
        let (key, id) = engage::observed(&state).unwrap();
        let (key, id) = (key.clone(), id.clone());
        let attached = LocalEngageStatus::Attached {
            request: "x".repeat(78 * 20),
        };
        assert!(engage::set_status(&mut state, &key, &id, attached));
        let pages = rail_pair(
            cx,
            MissionCmd::EngageDetailsUp,
            MissionCmd::EngageDetailsDown,
        );
        let details = label(cx, MissionCmd::EngageDetailsUp);
        assert_eq!(details, label(cx, MissionCmd::EngageDetailsDown));
        let paged = format!("{foot}  [{pages}] {details}");
        let screen = agent_screen(&state, 80, 24);
        assert_eq!(painted_row(&screen, 22), paged, "{screen}");

        let wrong_root = LocalEngageTarget {
            root: "another Main".into(),
            attempt: key.attempt.clone(),
        };
        engage::sync_source(&mut state, Some(&wrong_root), Ok(()));
        let back = hint(Context::AgentWindow, MissionCmd::Back);
        let shield = format!("Source unavailable · draft parked privately  {back}");
        let screen = agent_screen(&state, 80, 24);
        assert_eq!(painted_row(&screen, 1), shield, "{screen}");
        main_untouched(&state);
    }

    #[test]
    fn story21_7_the_window_follows_its_agent_and_keeps_a_stale_copy_when_it_leaves() {
        let agent = entry("reviewer", NodeState::Running);
        let mut window = AgentWindowState::new(
            agent.agent_id.clone(),
            std::slice::from_ref(&agent),
            "hello",
        );
        assert!(!window.gone);
        assert_eq!(window.title(), "Agent · reviewer");
        let generation = window.text.generation;
        // Nothing changed: no re-layout.
        window.follow(std::slice::from_ref(&agent), Some("hello"));
        assert_eq!(window.text.generation, generation);
        // New output: the body changes.
        window.follow(std::slice::from_ref(&agent), Some("hello\nworld"));
        assert_ne!(window.text.generation, generation);
        // The agent leaves: the stale copy keeps the last facts under the gone line.
        window.follow(&[], None);
        assert!(window.gone);
        assert_eq!(window.title(), "Agent · reviewer");
        assert_eq!(window.row().map(|row| row.turns), Some(3));
    }

    #[test]
    fn story21_7_a_window_opened_for_an_agent_not_in_the_roster_is_a_stale_copy() {
        let id = AgentId::new();
        let window = AgentWindowState::new(id.clone(), &[], "");
        assert!(window.gone);
        assert!(window.title().starts_with("Agent · "));
    }

    #[test]
    fn story21_7_a_full_tail_says_it_is_a_tail() {
        let agent = entry("reviewer", NodeState::Running);
        let (header, _) = content(
            &agent.agent_id,
            Some(&agent),
            false,
            false,
            std::slice::from_ref(&agent),
            &"x".repeat(TAIL_BYTES),
        );
        assert!(header.contains("Transcript: the last 8 KiB"), "{header}");
        let (header, _) = content(&agent.agent_id, Some(&agent), false, false, &[], "short");
        assert!(!header.contains("Transcript:"));
    }

    #[test]
    fn story21_7_7c01_a_vanished_agent_keeps_the_transcript_it_last_showed() {
        let agent = entry("reviewer", NodeState::Running);
        let mut window = AgentWindowState::new(
            agent.agent_id.clone(),
            std::slice::from_ref(&agent),
            "one\ntwo",
        );
        // The production order: the agent left, its cache entry went with it (`None`).
        window.follow(&[], None);
        assert!(window.gone);
        assert_eq!(window.tail, "one\ntwo");
        assert!(
            matches!(&window.text.body, ArtifactBody::Source(bytes) if bytes == b"one\ntwo"),
            "the transcript is still the body"
        );
        // A live agent whose cache entry is missing has simply no output yet.
        let mut live =
            AgentWindowState::new(agent.agent_id.clone(), std::slice::from_ref(&agent), "old");
        live.follow(std::slice::from_ref(&agent), None);
        assert!(matches!(&live.text.body, ArtifactBody::Source(bytes) if bytes.is_empty()));
    }

    /// One raw crossterm event through the production front door: the raw filter, then
    /// conversion, then dispatch (`handle_operator_input`).
    #[cfg(feature = "local-engage")]
    fn raw_door(state: &mut TuiState, event: crossterm::event::KeyEvent) -> Option<InputAction> {
        use crate::adapters::tui::app::{convert_crossterm_event, handle_operator_input};
        let raw = crossterm::event::Event::Key(event);
        let mouse = crate::domain::models::MouseConfig::default();
        convert_crossterm_event(&raw, &mouse)
            .and_then(|domain| handle_operator_input(state, &raw, &domain))
    }

    /// A key with a modifier the registry rows do not name is no key of the editor: Enter held
    /// with Super, Hyper, Meta, Alt, Ctrl or Shift neither sends an armed draft nor inserts a
    /// newline, and Main's draft and caret never move. Plain Enter still sends after `Ctrl+X`.
    #[cfg(feature = "local-engage")]
    #[test]
    fn a_modified_enter_neither_sends_nor_inserts_through_the_raw_front_door() {
        use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers as M};

        let modifiers = [
            ("Super", M::SUPER),
            ("Hyper", M::HYPER),
            ("Meta", M::META),
            ("Alt", M::ALT),
            ("Ctrl", M::CONTROL),
            ("Shift", M::SHIFT),
            ("Super+Alt", M::SUPER | M::ALT),
            ("Super+Ctrl", M::SUPER | M::CONTROL),
            ("Ctrl+Shift", M::CONTROL | M::SHIFT),
        ];
        for armed in [true, false] {
            for (name, mods) in modifiers {
                let mut state = editor("ab");
                if armed {
                    assert_eq!(door(&mut state, Key::Ctrl('x')), "Some(Consumed)");
                }
                let before = salient(&state);
                let action = raw_door(&mut state, KeyEvent::new(KeyCode::Enter, mods));
                assert!(
                    !matches!(action, Some(InputAction::SendLocalEngagement(_))),
                    "{name} Enter (armed: {armed}) sent"
                );
                assert_eq!(salient(&state), before, "{name} Enter (armed: {armed})");
                assert!(engage::current(&state).unwrap().receipt.is_none(), "{name}");
                main_untouched(&state);
            }
        }

        // A modified Enter that is not a press (release, repeat) is ignored the same way.
        for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
            let mut state = editor("ab");
            assert_eq!(door(&mut state, Key::Ctrl('x')), "Some(Consumed)");
            let before = salient(&state);
            let event = KeyEvent::new_with_kind_and_state(
                KeyCode::Enter,
                M::NONE,
                kind,
                KeyEventState::NONE,
            );
            assert_eq!(raw_door(&mut state, event), None, "{kind:?}");
            assert_eq!(salient(&state), before, "{kind:?}");
        }

        // A Super-held first key never arms the send row, and a Super-held character never
        // types: the plain Enter that follows is only a newline.
        let mut state = editor("ab");
        let held = M::SUPER | M::CONTROL;
        assert_eq!(
            raw_door(&mut state, KeyEvent::new(KeyCode::Char('x'), held)),
            None
        );
        assert_eq!(
            raw_door(&mut state, KeyEvent::new(KeyCode::Char('z'), M::SUPER)),
            None
        );
        assert_eq!(door(&mut state, Key::Enter), "Some(Consumed)");
        assert_eq!(draft(&state), "ab\n");
        assert!(engage::current(&state).unwrap().receipt.is_none());
        main_untouched(&state);

        // The plain physical Enter after `Ctrl+X` is the one that sends.
        let mut state = editor("ab");
        assert_eq!(door(&mut state, Key::Ctrl('x')), "Some(Consumed)");
        assert_eq!(door(&mut state, Key::Enter), "Send \"ab\"");
    }

    /// The draft admits only text that survived the display sanitizer, so what is stored, what
    /// is painted and what a send carries are the same bytes: controls, bidi overrides and
    /// CR/CRLF are normalized at ingress (paste and typed characters), never at paint.
    #[cfg(feature = "local-engage")]
    #[test]
    fn the_draft_stored_painted_and_sent_are_the_same_admitted_bytes() {
        let mut state = editor("");
        // `ESC` opens a terminal escape: the whole sequence (here a CSI colour) is dropped, and
        // never the plain character after it.
        engage::paste(&mut state, "a\u{1b}[31mb\u{202e}c\r\nd\re\u{7}f");
        assert_eq!(draft(&state), "abc\nd\nef");
        // A typed bidi override is dropped, a typed character is not.
        assert_eq!(door(&mut state, Key::Char('\u{202e}')), "Some(Consumed)");
        assert_eq!(door(&mut state, Key::Char('g')), "Some(Consumed)");
        assert_eq!(draft(&state), "abc\nd\nefg");
        assert_eq!(
            engage::current(&state).unwrap().field.cursor(),
            "abc\nd\nefg".chars().count()
        );

        let screen = agent_screen(&state, 80, 24);
        for hidden in ['\u{1b}', '\u{202e}', '\u{7}', '\r'] {
            assert!(!screen.contains(hidden), "{hidden:?} was painted");
        }
        let rows: Vec<&str> = (0..24).map(|y| painted_row(&screen, y).trim()).collect();
        let at = rows
            .iter()
            .position(|row| *row == "abc")
            .expect("draft row");
        assert_eq!(&rows[at..at + 3], ["abc", "d", "efg"], "{screen}");

        // The painter reads the admitted draft untouched (identity, no second normalization).
        let stored = engage::current(&state).unwrap().field.as_str().to_owned();
        assert_eq!(
            crate::domain::services::peer_text::sanitize_tool_text_block(&stored),
            stored.as_str()
        );
        assert_eq!(door(&mut state, Key::Ctrl('x')), "Some(Consumed)");
        assert_eq!(door(&mut state, Key::Enter), format!("Send {stored:?}"));
        assert_eq!(stored, "abc\nd\nefg");

        // A paste of nothing but dropped characters admits nothing.
        let mut state = editor("");
        engage::paste(&mut state, "\u{202e}\u{1b}\u{7}");
        assert_eq!(draft(&state), "");
    }

    #[cfg(feature = "local-engage")]
    fn replied_artifact() -> crate::domain::models::EvidenceArtifact {
        use crate::domain::models as m;
        let hash = m::ContentHash::parse_hex(&"e".repeat(64)).expect("hash");
        m::EvidenceArtifact {
            id: m::ArtifactId::from(hash),
            kind: m::ArtifactKind::Patch,
            producer: m::AgentId::parse("spoke-1").expect("agent"),
            content_hash: hash,
            authority: m::CapabilityTokenId::default(),
            provenance: vec![m::ProvenanceTag::UserOriginated],
            depends_on: Vec::new(),
            review: Some(m::ReviewStatus::Pending),
            host: m::HostBinding::new("host-A", "workspace"),
        }
    }

    /// A stale reply backing scrubs the text at once and re-arms exactly one re-resolve: the new
    /// revision's text then shows, and an unreadable result does not loop (checked until the next
    /// invalidation).
    #[cfg(feature = "local-engage")]
    #[test]
    fn a_stale_reply_is_scrubbed_then_re_resolved_once_per_invalidation() {
        let mut state = editor("ab");
        assert_eq!(door(&mut state, Key::Ctrl('x')), "Some(Consumed)");
        assert_eq!(door(&mut state, Key::Enter), "Send \"ab\"");
        let (key, id) = engage::observed(&state).unwrap();
        let (key, id) = (key.clone(), id.clone());
        let replied = LocalEngageStatus::Replied {
            request: "request-1".into(),
            ordinal: 1,
            artifact: replied_artifact(),
        };
        assert!(engage::set_status(&mut state, &key, &id, replied));
        assert!(engage::needs_reply(&state), "a settled reply is looked up");

        engage::set_reply(&mut state, &key, &id, Some("ZZREPLY1"));
        assert!(
            !engage::needs_reply(&state),
            "a resolved reply is not asked again"
        );
        assert!(agent_screen(&state, 80, 24).contains("ZZREPLY1"));

        // A later journal revision: the stale text goes at once, a re-resolve is asked for.
        let other = crate::domain::models::CorrelationId::new("another".to_owned());
        engage::invalidate_reply(&mut state, &key, &other);
        assert!(
            view(&state).reply.is_some(),
            "another operation's id changes nothing"
        );
        engage::invalidate_reply(&mut state, &key, &id);
        assert!(view(&state).reply.is_none());
        assert!(
            !agent_screen(&state, 80, 24).contains("ZZREPLY1"),
            "stale text painted"
        );
        assert!(engage::needs_reply(&state));

        engage::set_reply(&mut state, &key, &id, Some("ZZREPLY2"));
        assert!(!engage::needs_reply(&state));
        let screen = agent_screen(&state, 80, 24);
        assert!(
            screen.contains("ZZREPLY2") && !screen.contains("ZZREPLY1"),
            "{screen}"
        );

        // Unreadable or expired: one lookup, then checked until the next invalidation.
        engage::invalidate_reply(&mut state, &key, &id);
        assert!(engage::needs_reply(&state));
        engage::set_reply(&mut state, &key, &id, None);
        assert!(
            !engage::needs_reply(&state),
            "an unreadable reply must not loop"
        );
        assert!(!agent_screen(&state, 80, 24).contains("ZZREPLY2"));
        engage::invalidate_reply(&mut state, &key, &id);
        assert!(
            engage::needs_reply(&state),
            "the next revision asks once more"
        );
    }

    /// A reply whose read lost to a journal change shows a local, actionable message in place of
    /// the text (which stays hidden), is not polled again, and a later outcome replaces the note.
    #[cfg(feature = "local-engage")]
    #[test]
    fn a_reply_that_changed_during_the_read_says_how_to_retry_and_stays_hidden() {
        let mut state = editor("ab");
        assert_eq!(door(&mut state, Key::Ctrl('x')), "Some(Consumed)");
        assert_eq!(door(&mut state, Key::Enter), "Send \"ab\"");
        let (key, id) = engage::observed(&state).unwrap();
        let (key, id) = (key.clone(), id.clone());
        let replied = LocalEngageStatus::Replied {
            request: "request-1".into(),
            ordinal: 1,
            artifact: replied_artifact(),
        };
        assert!(engage::set_status(&mut state, &key, &id, replied));

        engage::set_reply_changed(&mut state, &key, &id);
        assert!(
            !engage::needs_reply(&state),
            "the bounded read is not polled"
        );
        assert!(view(&state).reply.is_none(), "no text without verification");
        let screen = agent_screen(&state, 80, 24);
        assert!(screen.contains("Journal changed"), "{screen}");
        assert!(
            !screen.contains("Committed reply text unavailable"),
            "{screen}"
        );

        // Reopening re-arms the read; a plainly unreadable reply keeps the generic text.
        engage::invalidate_reply(&mut state, &key, &id);
        assert!(engage::needs_reply(&state));
        engage::set_reply(&mut state, &key, &id, None);
        let screen = agent_screen(&state, 80, 24);
        assert!(
            screen.contains("Committed reply text unavailable"),
            "{screen}"
        );
        assert!(!screen.contains("Journal changed"), "{screen}");

        // A verified reply replaces any note.
        engage::set_reply_changed(&mut state, &key, &id);
        engage::invalidate_reply(&mut state, &key, &id);
        engage::set_reply(&mut state, &key, &id, Some("ZZREPLY3"));
        let screen = agent_screen(&state, 80, 24);
        assert!(
            screen.contains("ZZREPLY3") && !screen.contains("Journal changed"),
            "{screen}"
        );
    }

    // ── engage-unknown-sent-copy ──────────────────────────────────────────────────────────

    /// The editor of a running worker after one explicit send of `text`; returns the state, the
    /// target and the sent command (receipt `(id, None)`).
    #[cfg(feature = "local-engage")]
    fn sent(
        text: &str,
    ) -> (
        TuiState,
        LocalEngageTarget,
        crate::infrastructure::subagent::local_engagement::LocalEngageCommand,
    ) {
        let mut state = granted();
        let key = engage::current(&state).map(|slot| slot.target.clone());
        assert!(key.is_none(), "no slot before the editor opens");
        assert_eq!(door(&mut state, Key::Char('e')), "Some(Consumed)");
        engage::paste(&mut state, text);
        paint_agent(&state);
        press(&mut state, Key::Ctrl('x'));
        let InputAction::SendLocalEngagement(command) = press(&mut state, Key::Enter) else {
            panic!("expected the explicit send");
        };
        let target = command.target.clone();
        (state, target, command)
    }

    #[cfg(feature = "local-engage")]
    fn copy_text(state: &TuiState) -> Option<String> {
        engage::sent_unknown(state).map(|copy| copy.text.clone())
    }

    /// AC1: the outcome table (D1); the copy is exact (positive control: typing while pending
    /// changes nothing), moved not duplicated, replaced by a later `Unknown`, never `dirty`.
    #[cfg(feature = "local-engage")]
    #[test]
    fn engage_unknown_outcome_table_keeps_a_read_only_exact_copy() {
        use LocalEngageStatus::{Accepted, Attached, Recorded, Unknown};
        let text = "read only\nreport\nfacts";
        for via in [
            None,
            Some(Recorded),
            Some(Accepted),
            Some(Attached {
                request: "r".into(),
            }),
        ] {
            let (mut state, key, command) = sent(text);
            // Pending: every edit is refused, so the copy is the sent text byte for byte.
            engage::paste(&mut state, "TYPED");
            press(&mut state, Key::Char('z'));
            press(&mut state, Key::Ctrl('u'));
            assert_eq!(draft(&state), text, "edits are refused while pending");
            if let Some(status) = via {
                assert!(engage::set_status(
                    &mut state,
                    &key,
                    &command.correlation,
                    status
                ));
            }
            assert!(engage::set_status(
                &mut state,
                &key,
                &command.correlation,
                Unknown
            ));
            let copy = engage::sent_unknown(&state).expect("a copy");
            assert_eq!(copy.text, command.text, "byte-identical to the sent text");
            assert_eq!(copy.correlation, command.correlation);
            assert_eq!(draft(&state), "", "the field is empty");
            assert!(!engage::current(&state).unwrap().pending());
            assert!(
                !engage::current(&state).unwrap().dirty(),
                "the copy is not a draft"
            );
            // Nothing after a terminal status changes it.
            assert!(!engage::set_status(
                &mut state,
                &key,
                &command.correlation,
                Accepted
            ));
            main_untouched(&state);
        }
        // Refused keeps the editable text and makes no copy; Replied clears and makes none.
        let (mut state, key, command) = sent(text);
        let refused = LocalEngageStatus::Refused {
            reason: LocalEngageRefusal::Suspended,
        };
        engage::set_status(&mut state, &key, &command.correlation, refused);
        assert_eq!(draft(&state), text);
        assert!(engage::sent_unknown(&state).is_none());
        // A later Unknown replaces the copy (one per attempt).
        let (mut state, key, first) = sent("first");
        engage::set_status(&mut state, &key, &first.correlation, Unknown);
        engage::paste(&mut state, "second");
        paint_agent(&state);
        press(&mut state, Key::Ctrl('x'));
        let InputAction::SendLocalEngagement(second) = press(&mut state, Key::Enter) else {
            panic!("the explicit new send");
        };
        engage::set_status(&mut state, &key, &second.correlation, Unknown);
        assert_eq!(copy_text(&state).as_deref(), Some("second"));
        assert_eq!(
            engage::sent_unknown(&state).unwrap().correlation,
            second.correlation
        );
    }

    /// The redacting `Debug` never prints the text.
    #[cfg(feature = "local-engage")]
    #[test]
    fn engage_unknown_copy_debug_redacts_the_text() {
        let copy = engage::SentUnknown {
            correlation: crate::domain::models::CorrelationId::new("c"),
            text: "SECRET-INSTRUCTION".into(),
        };
        assert!(!format!("{copy:?}").contains("SECRET-INSTRUCTION"));
    }

    /// AC2: the 80x24 rows, in order; the label and rail; no copy, no warning (positive control).
    #[cfg(feature = "local-engage")]
    #[test]
    fn engage_unknown_screen_shows_receipt_warning_copy_send_new_and_rail() {
        let (mut state, key, command) = sent("read only\nreport\nfacts");
        let plain = agent_screen(&state, 80, 24);
        assert!(!plain.contains("Warning:") && !plain.contains("Copy sent"));
        engage::set_status(
            &mut state,
            &key,
            &command.correlation,
            LocalEngageStatus::Unknown,
        );
        let screen = agent_screen(&state, 80, 24);
        let rows: Vec<&str> = (0..24).map(|y| painted_row(&screen, y)).collect();
        let at = |needle: &str| {
            rows.iter()
                .position(|row| row.starts_with(needle))
                .unwrap_or_else(|| panic!("{needle:?} not painted:\n{screen}"))
        };
        let receipt = at("Receipt: Unknown · unconfirmed; not retried");
        let note = at("Send unavailable: Write an instruction first");
        let warning = at("Warning: the earlier instruction may have been delivered.");
        let label = at("Sent (delivery unknown, read-only):");
        assert!(receipt < note && note < warning && warning < label);
        assert_eq!(rows[label + 1..label + 4], ["read only", "report", "facts"]);
        let send = rows
            .iter()
            .position(|row| row.contains(" Send new to "))
            .expect("send row");
        assert!(rows[send].starts_with("[Ctrl+X Enter] Send new to "));
        let rail = rows
            .iter()
            .rposition(|row| row.starts_with("[Enter] Newline"))
            .unwrap();
        assert_eq!(
            rows[rail],
            "[Enter] Newline  [Esc] Park  [Ctrl+X c] Copy sent"
        );
        assert!(view(&state).copy_painted.get());
        // 60x16: the 49-cell rail is whole; clipped at 40 columns it is not painted whole.
        assert!(agent_screen(&state, 60, 16).contains("[Ctrl+X c] Copy sent"));
        assert!(view(&state).copy_painted.get());
        let _ = agent_screen(&state, 40, 16);
        assert!(
            !view(&state).copy_painted.get(),
            "a clipped hint is not actionable"
        );
    }

    /// The copy is painted sanitized; a shielded window paints only the shield.
    #[cfg(feature = "local-engage")]
    #[test]
    fn engage_unknown_copy_is_sanitized_and_shielded() {
        let (mut state, key, command) = sent("a\u{1b}[31mred\u{202e}x");
        engage::set_status(
            &mut state,
            &key,
            &command.correlation,
            LocalEngageStatus::Unknown,
        );
        let screen = agent_screen(&state, 80, 24);
        assert!(
            !screen.contains('\u{1b}') && !screen.contains('\u{202e}'),
            "{screen}"
        );
        state.local_read_only = true;
        let screen = agent_screen(&state, 80, 24);
        assert!(screen.contains("Source unavailable"), "{screen}");
        assert!(!screen.contains("Sent (delivery unknown"), "{screen}");
    }

    /// AC3: the chord copies exactly the retained text through the clipboard seam, once, only
    /// when painted; it neither edits nor sends; otherwise `c` is text.
    #[cfg(feature = "local-engage")]
    #[test]
    fn engage_unknown_copy_chord_copies_only_the_painted_retained_text() {
        use parking_lot::Mutex;
        use std::sync::Arc;
        let copied: Arc<Mutex<Vec<String>>> = Arc::default();
        let seam = {
            let copied = copied.clone();
            Arc::new(move |text: &str| {
                copied.lock().push(text.to_owned());
                crate::adapters::tui::clipboard::ClipboardResult::Osc52Success
            })
        };
        let (mut state, key, command) = sent("one\ntwo");
        state.clipboard_copier = Some(seam);
        engage::set_status(
            &mut state,
            &key,
            &command.correlation,
            LocalEngageStatus::Unknown,
        );
        paint_agent(&state);
        // With an empty field the prefix is `Blocked`; the chord still copies.
        press(&mut state, Key::Ctrl('x'));
        assert_eq!(press(&mut state, Key::Char('c')), InputAction::Consumed);
        assert_eq!(*copied.lock(), ["one\ntwo"]);
        assert_eq!(draft(&state), "", "the chord never edits");
        assert_eq!(copy_text(&state).as_deref(), Some("one\ntwo"));
        let notice = state.notifications.visible().next().expect("a notice");
        assert_eq!(notice.message, "Sent instruction copied");
        main_untouched(&state);
        // After a Ready prefix (text typed, hint painted) the chord still only copies.
        engage::paste(&mut state, "next");
        paint_agent(&state);
        press(&mut state, Key::Ctrl('x'));
        assert_eq!(press(&mut state, Key::Char('c')), InputAction::Consumed);
        assert_eq!(copied.lock().len(), 2);
        assert_eq!(draft(&state), "next", "not typed, not sent");
        // Not painted: the chord types `c`.
        view(&state).copy_painted.set(false);
        press(&mut state, Key::Ctrl('x'));
        press(&mut state, Key::Char('c'));
        assert_eq!(copied.lock().len(), 2);
        assert_eq!(draft(&state), "nextc");
        // A plain `c` is always text.
        press(&mut state, Key::Char('c'));
        assert_eq!(draft(&state), "nextcc");
        // No copy at all: `c` after the prefix is text.
        let mut fresh = editor("ab");
        press(&mut fresh, Key::Ctrl('x'));
        press(&mut fresh, Key::Char('c'));
        assert_eq!(draft(&fresh), "abc");
    }

    /// AC4: a new send is explicit, non-empty, a new correlation, and never the copy.
    #[cfg(feature = "local-engage")]
    #[test]
    fn engage_unknown_new_send_is_explicit_new_and_never_the_copy() {
        let (mut state, key, first) = sent("first\ninstruction");
        engage::set_status(
            &mut state,
            &key,
            &first.correlation,
            LocalEngageStatus::Unknown,
        );
        paint_agent(&state);
        press(&mut state, Key::Ctrl('x'));
        assert_eq!(
            press(&mut state, Key::Enter),
            InputAction::Consumed,
            "empty field: no send"
        );
        assert!(
            agent_screen(&state, 80, 24).contains("Send unavailable: Write an instruction first")
        );
        engage::paste(&mut state, "second\nline");
        paint_agent(&state);
        press(&mut state, Key::Ctrl('x'));
        let InputAction::SendLocalEngagement(second) = press(&mut state, Key::Enter) else {
            panic!("one explicit send");
        };
        assert_eq!(second.text, "second\nline");
        assert_ne!(second.correlation, first.correlation);
        assert!(engage::issued(&state, &second));
        assert!(!engage::issued(&state, &first));
        let screen = agent_screen(&state, 80, 24);
        assert!(screen.contains("Warning: the earlier instruction may have been delivered."));
        // Pasting the copied text back and sending is the explicit resend, as a new correlation.
        engage::set_status(
            &mut state,
            &key,
            &second.correlation,
            LocalEngageStatus::Unknown,
        );
        engage::paste(&mut state, "first\ninstruction");
        paint_agent(&state);
        press(&mut state, Key::Ctrl('x'));
        let InputAction::SendLocalEngagement(third) = press(&mut state, Key::Enter) else {
            panic!("explicit resend");
        };
        assert_ne!(third.correlation, first.correlation);
        assert_ne!(third.correlation, second.correlation);
        main_untouched(&state);
    }

    /// The production chord (no test seam) never leaves the instruction on disk: with the file
    /// strategy forced and a clipboard file already there, the file is unchanged and no file
    /// appears, whether or not the terminal took the OSC 52 write.
    #[cfg(feature = "local-engage")]
    #[test]
    #[serial_test::serial(rustain_data_dir)]
    fn engage_unknown_copy_uses_the_private_osc52_only_path() {
        let tmp = tempfile::tempdir().unwrap();
        let existing = tmp.path().join("clipboard.txt");
        std::fs::write(&existing, b"earlier clipboard").unwrap();
        let _env = crate::adapters::tui::clipboard::tests::EnvRestore::set(tmp.path());
        let (mut state, key, command) = sent("PRIVATE-INSTRUCTION-TEXT");
        assert!(state.clipboard_copier.is_none(), "the production path");
        engage::set_status(
            &mut state,
            &key,
            &command.correlation,
            LocalEngageStatus::Unknown,
        );
        paint_agent(&state);
        press(&mut state, Key::Ctrl('x'));
        assert_eq!(press(&mut state, Key::Char('c')), InputAction::Consumed);
        assert_eq!(std::fs::read(&existing).unwrap(), b"earlier clipboard");
        assert_eq!(
            std::fs::read_dir(tmp.path()).unwrap().count(),
            1,
            "no new file"
        );
        for record in state.notifications.records() {
            assert!(!record.message.contains("PRIVATE-INSTRUCTION-TEXT"));
        }
    }
}
