//! Protected AgentWindow editor for one operation: a local operator instruction.
//! The window pins the host-resolved target; parked drafts never follow roster or tab selection.
//!
//! Its keys are the `EngageEditor` registry rows (a newline, park, the receipt detail pages and
//! the two-key send); every other key is typed text or a caret-field edit of the private draft.
//! Nothing reaches Main's composer, its history or its submit action.

use std::cell::Cell;

use crate::adapters::tui::agent_window::{self, AgentWindowState};
use crate::adapters::tui::app::InputAction;
use crate::adapters::tui::keymap::table_input::FieldCmd;
use crate::adapters::tui::keymap::table_mission::MissionCmd;
use crate::adapters::tui::keymap::{self, CommandId, Context, Host, Key, Resolved};
use crate::adapters::tui::presentation::{Surface, text_field::TextField};
use crate::adapters::tui::state::TuiState;
use crate::domain::models::{CorrelationId, NodeState, OwnershipKind};
use crate::domain::services::peer_text::sanitize_tool_text_block;
use crate::infrastructure::subagent::local_engagement::{
    LocalEngageCommand, LocalEngageStatus, LocalEngageTarget,
};

pub(super) const MAX_DIRTY: usize = 8;
const MAX_BYTES: usize = 8192;
const FULL: &str = "Drafts full: clear a parked draft first";
const MISSING: &str = "Exact local attempt unavailable";

/// The first key of the send row, while its completion is awaited.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SendPrefix {
    #[default]
    None,
    /// Pressed while the send hint was painted and nothing blocked the send.
    Ready(Key),
    /// Consume the completing key without changing the draft or submitting.
    Blocked(Key),
}

#[derive(Default)]
pub(crate) struct WindowEngagement {
    // Set once per AgentWindow, never replaced even if the active tab moves.
    source: Option<LocalEngageTarget>,
    refusal: Option<&'static str>,
    exact_readable: bool,
    parked_private: bool,
    pub(super) detail_top: Cell<usize>,
    pub(super) detail_page: Cell<usize>,
    pub(super) active: bool,
    prefix: SendPrefix,
    pub(super) entry_painted: Cell<bool>,
    pub(super) send_painted: Cell<bool>,
    /// The rail painted the copy hint whole on the last paint (the `send_painted` rule).
    pub(super) copy_painted: Cell<bool>,
    pub(super) notice: Option<&'static str>,
    /// What the daemon said of a refused send (attached host), sanitized by the caller.
    pub(super) daemon_note: Option<String>,
    // Authorized display projection only. Parking/demotion drops the private body.
    pub(super) reply: Option<String>,
    reply_checked: bool,
    // Why the verified reply text is absent, when that is more than "unavailable".
    pub(super) reply_note: Option<&'static str>,
}

impl WindowEngagement {
    pub(super) fn armed(&self) -> bool {
        matches!(self.prefix, SendPrefix::Ready(_))
    }
}

#[derive(Default)]
pub(crate) struct DraftBook(Vec<Draft>);

impl std::fmt::Debug for DraftBook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DraftBook")
            .field("entries", &self.0.len())
            .finish()
    }
}

/// The exact text of a send whose outcome is unknown, kept read-only: visible and copyable,
/// never editable, never sent again by itself and never persisted (session memory only).
pub(super) struct SentUnknown {
    pub(super) correlation: CorrelationId,
    pub(super) text: String,
}

impl std::fmt::Debug for SentUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SentUnknown")
            .field("correlation", &self.correlation)
            .field("text", &"<redacted>")
            .finish()
    }
}

pub(super) const UNKNOWN_WARNING: &str =
    "Warning: the earlier instruction may have been delivered.";
pub(super) const SENT_UNKNOWN_LABEL: &str = "Sent (delivery unknown, read-only):";
pub(super) const COPY_DONE: &str = "Sent instruction copied";

pub(super) struct Draft {
    pub(super) target: LocalEngageTarget,
    pub(super) field: TextField,
    /// The latest `Unknown` send of this attempt (one copy per attempt, replaced by a later one).
    pub(super) sent_unknown: Option<SentUnknown>,
    // None status means issued by the UI, not yet acknowledged by the host.
    pub(super) receipt: Option<(CorrelationId, Option<LocalEngageStatus>)>,
}

impl Draft {
    pub(super) fn pending(&self) -> bool {
        use LocalEngageStatus::{Accepted, Attached, Recorded};
        matches!(
            &self.receipt,
            Some((_, None | Some(Recorded | Accepted | Attached { .. })))
        )
    }

    pub(super) fn dirty(&self) -> bool {
        !self.field.is_empty() || self.pending()
    }

    /// An empty unsent slot (left by a direct retarget) has no draft and no history.
    fn kept(&self) -> bool {
        !self.field.is_empty() || self.receipt.is_some()
    }
}

impl DraftBook {
    fn index(&self, key: &LocalEngageTarget) -> Option<usize> {
        self.0.iter().position(|slot| slot.target == *key)
    }

    fn holds(&self, key: Option<&LocalEngageTarget>) -> bool {
        key.is_some_and(|key| self.index(key).is_some())
    }

    fn full(&self) -> bool {
        let dirty = self.0.iter().filter(|slot| slot.dirty());
        dirty.take(MAX_DIRTY).count() == MAX_DIRTY
    }
}

fn engagement(state: &TuiState) -> Option<&WindowEngagement> {
    state.agent_window.as_ref().map(|w| &w.engagement)
}

/// Sync only from live host facts. A matching roster row alone cannot grant a source.
pub(crate) fn sync_source(
    state: &mut TuiState,
    exact: Option<&LocalEngageTarget>,
    availability: Result<(), &'static str>,
) {
    let top = agent_window::is_top(state);
    let Some(window) = state.agent_window.as_mut() else {
        return;
    };
    let exact = exact.filter(|target| target.attempt == window.agent_id);
    let w = &mut window.engagement;
    if w.source.is_none()
        && let Some(target) = exact
    {
        w.source = Some(target.clone());
        state.needs_redraw = true;
    }
    w.exact_readable = exact.is_some() && exact == w.source.as_ref() && !state.local_read_only;
    let reason = if exact.is_some() && exact == w.source.as_ref() {
        availability.err()
    } else {
        Some(availability.err().unwrap_or(MISSING))
    };
    if w.refusal != reason {
        w.refusal = reason;
        w.prefix = SendPrefix::None;
        w.send_painted.set(false);
        w.entry_painted.set(false);
        w.notice = None;
        state.needs_redraw = true;
    }
    let has_parked_intent =
        !w.exact_readable && !w.parked_private && state.engagement_drafts.holds(w.source.as_ref());
    if !w.exact_readable && (w.active || has_parked_intent) {
        clear_view(w);
        w.active = false;
        w.parked_private = true;
        state.needs_redraw = true;
    } else if w.exact_readable && std::mem::take(&mut w.parked_private) {
        state.needs_redraw = true;
    }
    if !top || !w.exact_readable {
        w.prefix = SendPrefix::None;
        w.reply_checked = false;
        w.reply_note = None;
        state.needs_redraw |= w.reply.take().is_some();
    }
}

fn unavailable(state: &TuiState) -> Option<&'static str> {
    let Some(w) = state.agent_window.as_ref() else {
        return Some(MISSING);
    };
    if state.local_read_only {
        return Some("Read-only source");
    }
    if let Some(why) = w.engagement.refusal {
        return Some(why);
    }
    let bound = w.engagement.source.as_ref().map(|key| &key.attempt);
    if bound != Some(&w.agent_id) || w.gone {
        return Some(MISSING);
    }
    let Some(row) = w.row() else {
        return Some(MISSING);
    };
    if row.ownership != OwnershipKind::Owned {
        return Some("Not an owned local attempt");
    }
    match row.current_status {
        NodeState::Running => None,
        NodeState::Suspended => Some("Attempt is suspended"),
        NodeState::Cancelled | NodeState::Completed | NodeState::Failed => {
            Some("Attempt is terminal")
        }
        _ => Some("Attempt is not running"),
    }
}

/// A parked private view can't reveal its draft, underlying spool or query.
pub(crate) fn shielded(state: &TuiState) -> bool {
    let Some(w) = engagement(state) else {
        return false;
    };
    w.parked_private || (w.active && (!w.exact_readable || state.local_read_only))
}

/// The editor or its shield paints over the agent window: no transcript, no window rail.
pub(crate) fn covers_window(state: &TuiState) -> bool {
    engagement(state).is_some_and(|w| w.active) || shielded(state)
}

/// The frame `surface` is the agent window and the editor or its shield covers it.
pub(crate) fn covers_frame(state: &TuiState, surface: Surface) -> bool {
    surface == Surface::AgentWindow && covers_window(state)
}

pub(super) fn entry_label(state: &TuiState) -> Option<&'static str> {
    let window = state.agent_window.as_ref()?;
    window.engagement.source.as_ref()?;
    if !window.engagement.exact_readable || state.local_read_only || window.text.search.editing {
        return None;
    }
    if unavailable(state).is_none() {
        return Some("Engage");
    }
    let slot = current(state)?;
    let label = if slot.field.is_empty() {
        "Receipt"
    } else {
        "Parked draft"
    };
    Some(label)
}

/// Visibility of Send is independent from whether the draft has been filled in yet.
pub(super) fn source_ready(state: &TuiState) -> bool {
    unavailable(state).is_none() && current(state).is_some_and(|slot| !slot.pending())
}

/// Pending intent matches even if the user moved away before host dispatch.
/// The host must independently recheck current focus, writer and live target.
pub(crate) fn issued(state: &TuiState, command: &LocalEngageCommand) -> bool {
    let Some(i) = state.engagement_drafts.index(&command.target) else {
        return false;
    };
    let slot = &state.engagement_drafts.0[i];
    slot.field.as_str() == command.text
        && matches!(&slot.receipt, Some((id, None)) if id == &command.correlation)
}

pub(super) fn open(state: &mut TuiState) {
    if !agent_window::is_top(state) || entry_label(state).is_none() {
        return;
    }
    let Some(window) = state.agent_window.as_mut() else {
        return;
    };
    let w = &mut window.engagement;
    if !w.entry_painted.get() {
        return;
    }
    let Some(key) = w.source.as_ref() else {
        return;
    };
    if state.engagement_drafts.index(key).is_none() {
        if state.engagement_drafts.full() {
            w.notice = Some(FULL);
            state.needs_redraw = true;
            return;
        }
        let draft = Draft {
            target: key.clone(),
            field: TextField::default(),
            sent_unknown: None,
            receipt: None,
        };
        state.engagement_drafts.0.retain(Draft::kept);
        state.engagement_drafts.0.push(draft);
    }
    w.active = true;
    w.prefix = SendPrefix::None;
    w.entry_painted.set(false);
    w.send_painted.set(false);
    w.notice = None;
    state.needs_redraw = true;
}

pub(crate) fn editing(state: &TuiState) -> bool {
    agent_window::is_top(state) && !shielded(state) && engagement(state).is_some_and(|w| w.active)
}

/// The raw ownership of the editor, decided before conversion discards kind and modifiers. Only
/// a press with no Super, Hyper or Meta held reaches it (those would otherwise collapse into
/// the plain key), and `Enter` must be the plain physical key: a modified Enter neither sends
/// nor inserts a newline. Shifted characters stay ordinary text.
pub(crate) fn ignores_raw_key(key: &crossterm::event::KeyEvent) -> bool {
    use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
    let foreign = KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META;
    key.kind != KeyEventKind::Press
        || key.modifiers.intersects(foreign)
        || (key.code == KeyCode::Enter && !key.modifiers.is_empty())
}

fn index(state: &TuiState) -> Option<usize> {
    let key = engagement(state)?.source.as_ref()?;
    state.engagement_drafts.index(key)
}

pub(super) fn current(state: &TuiState) -> Option<&Draft> {
    state.engagement_drafts.0.get(index(state)?)
}

pub(crate) fn observed(state: &TuiState) -> Option<(&LocalEngageTarget, &CorrelationId)> {
    let slot = current(state)?;
    Some((&slot.target, &slot.receipt.as_ref()?.0))
}

pub(crate) fn status(state: &TuiState) -> Option<&LocalEngageStatus> {
    current(state)?.receipt.as_ref()?.1.as_ref()
}

fn replied(state: &TuiState) -> bool {
    matches!(status(state), Some(LocalEngageStatus::Replied { .. }))
}

pub(crate) fn receipt_id<'a>(
    state: &'a TuiState,
    target: &LocalEngageTarget,
) -> Option<&'a CorrelationId> {
    let i = state.engagement_drafts.index(target)?;
    Some(&state.engagement_drafts.0[i].receipt.as_ref()?.0)
}

/// Host updates are exact. Old requests cannot overwrite later commands or regress a final
/// receipt.
pub(crate) fn set_status(
    state: &mut TuiState,
    key: &LocalEngageTarget,
    id: &CorrelationId,
    status: LocalEngageStatus,
) -> bool {
    use LocalEngageStatus::{Accepted, Attached, Handed, Recorded, Refused, Replied, Unknown};
    let Some(i) = state.engagement_drafts.index(key) else {
        return false;
    };
    let slot = &mut state.engagement_drafts.0[i];
    let Some((sent_id, old)) = &mut slot.receipt else {
        return false;
    };
    if id != sent_id || old.as_ref() == Some(&status) {
        return false;
    }
    match (&*old, &status) {
        (Some(Replied { .. } | Refused { .. } | Unknown | Handed), _)
        | (Some(Attached { .. }), Recorded | Accepted | Attached { .. })
        | (Some(Accepted), Recorded) => return false,
        _ => {}
    }
    match status {
        Replied { .. } | Handed => slot.field = TextField::default(),
        // Every edit is refused while pending, so the field is exactly the sent text: it moves
        // into the read-only copy (never into the field again, never to any other place).
        Unknown => {
            slot.sent_unknown = Some(SentUnknown {
                correlation: sent_id.clone(),
                text: std::mem::take(&mut slot.field).as_str().to_owned(),
            });
        }
        _ => {}
    }
    *old = Some(status);
    if let Some(window) = state.agent_window.as_mut()
        && window.engagement.source.as_ref() == Some(key)
    {
        window.engagement.notice = None;
    }
    state.needs_redraw = true;
    true
}

/// Show what the daemon said of this attempt's refused send next to its receipt.
pub(crate) fn set_daemon_note(state: &mut TuiState, key: &LocalEngageTarget, words: String) {
    if let Some(window) = state.agent_window.as_mut()
        && window.engagement.source.as_ref() == Some(key)
    {
        window.engagement.daemon_note = Some(words);
        state.needs_redraw = true;
    }
}

pub(crate) fn needs_reply(state: &TuiState) -> bool {
    let unchecked = engagement(state).is_some_and(|w| w.exact_readable && !w.reply_checked);
    editing(state) && !state.local_read_only && unchecked && replied(state)
}

pub(crate) fn set_reply(
    state: &mut TuiState,
    key: &LocalEngageTarget,
    id: &CorrelationId,
    body: Option<&str>,
) {
    if !editing(state) || observed(state) != Some((key, id)) || !replied(state) {
        return;
    }
    let read_only = state.local_read_only;
    let Some(window) = state.agent_window.as_mut() else {
        return;
    };
    let w = &mut window.engagement;
    let body = body.filter(|_| w.exact_readable && !read_only);
    if w.reply.as_deref() != body {
        w.reply = body.map(str::to_owned);
        state.needs_redraw = true;
    }
    w.reply_checked = true;
    w.reply_note = None;
}

/// The reply could not be verified because the journal changed while it was read, even
/// after the bridge's bounded re-reads. The text stays hidden; the view is marked checked
/// (so it is not polled again) and names the way to retry: parking and reopening the
/// receipt resets the view.
pub(crate) fn set_reply_changed(state: &mut TuiState, key: &LocalEngageTarget, id: &CorrelationId) {
    set_reply(state, key, id, None);
    if editing(state)
        && observed(state) == Some((key, id))
        && replied(state)
        && let Some(window) = state.agent_window.as_mut()
    {
        window.engagement.reply_note = Some(REPLY_CHANGED);
        state.needs_redraw = true;
    }
}

pub(super) const REPLY_CHANGED: &str = "Journal changed; park and reopen the receipt to retry";

/// The reply's backing went stale: scrub the text now and let the next `needs_reply` ask the
/// host to re-resolve it against the current revision. The re-resolve is bounded: its outcome
/// (`set_reply`, `None` included) marks the view checked until the next invalidation.
pub(crate) fn invalidate_reply(state: &mut TuiState, key: &LocalEngageTarget, id: &CorrelationId) {
    if observed(state) != Some((key, id)) {
        return;
    }
    let Some(window) = state.agent_window.as_mut() else {
        return;
    };
    let w = &mut window.engagement;
    if w.reply.take().is_some() {
        state.needs_redraw = true;
    }
    w.reply_checked = false;
    w.reply_note = None;
}

pub(crate) fn disarm(state: &mut TuiState) {
    if let Some(window) = state.agent_window.as_mut() {
        state.needs_redraw |= std::mem::take(&mut window.engagement.prefix) != SendPrefix::None;
        window.engagement.send_painted.set(false);
        window.engagement.copy_painted.set(false);
    }
}

/// The read-only copy of the latest `Unknown` send of the shown attempt.
pub(super) fn sent_unknown(state: &TuiState) -> Option<&SentUnknown> {
    current(state)?.sent_unknown.as_ref()
}

/// Copy the retained text through the clipboard seam (`Ctrl+X c`). Never sends, never edits.
fn copy_sent(state: &mut TuiState) {
    let Some(text) = sent_unknown(state).map(|copy| copy.text.clone()) else {
        return;
    };
    let copier = state.clipboard_copier.clone();
    match copier {
        Some(copier) => {
            crate::adapters::tui::handlers::clipboard::notify_copy_with(
                state, &text, &*copier, COPY_DONE,
            );
        }
        // The operator's private instruction goes to the terminal's clipboard ONLY (OSC 52):
        // never to the clipboard file, whatever `RUSTAIN_CLIPBOARD` says.
        None => crate::adapters::tui::handlers::clipboard::notify_copy_with(
            state,
            &text,
            &crate::adapters::tui::clipboard::copy_private,
            COPY_DONE,
        ),
    }
}

pub(super) fn send_block(state: &TuiState) -> Option<&'static str> {
    if let Some(why) = unavailable(state) {
        return Some(why);
    }
    let Some(slot) = current(state) else {
        return Some(MISSING);
    };
    if slot.pending() {
        return Some("Awaiting the current instruction's receipt");
    }
    if slot.field.as_str().trim().is_empty() {
        return Some("Write an instruction first");
    }
    None
}

fn clear_view(w: &mut WindowEngagement) {
    w.detail_top.set(0);
    w.detail_page.set(0);
    w.reply = None;
    w.reply_checked = false;
    w.reply_note = None;
    w.prefix = SendPrefix::None;
    w.send_painted.set(false);
    w.copy_painted.set(false);
    w.notice = None;
    w.daemon_note = None;
}

/// The one ingress of draft text (paste and typed characters). Only text that survives the
/// display sanitizer is admitted (controls other than newline and tab and bidi overrides are
/// dropped, CR and CRLF become one newline), so the stored, painted and sent bytes are the same.
fn insert(state: &mut TuiState, text: &str) {
    let text = sanitize_tool_text_block(text);
    let text = text.as_ref();
    let Some(i) = index(state) else {
        return;
    };
    let book = &mut state.engagement_drafts;
    let Some(window) = state.agent_window.as_mut() else {
        return;
    };
    let w = &mut window.engagement;
    state.needs_redraw |= std::mem::take(&mut w.prefix) != SendPrefix::None;
    if book.0[i].pending() || text.is_empty() {
        return;
    }
    if !book.0[i].dirty() && book.full() {
        w.notice = Some(FULL);
    } else if text.len() > MAX_BYTES.saturating_sub(book.0[i].field.as_str().len()) {
        w.notice = Some("Instruction exceeds 8192 UTF-8 bytes; input was not inserted");
    } else {
        book.0[i].field.insert(text);
        w.notice = None;
    }
    state.needs_redraw = true;
}

pub(crate) fn paste(state: &mut TuiState, text: &str) {
    if editing(state) {
        insert(state, text);
    }
}

fn resolve_editor(keys: &[Key]) -> Resolved {
    keymap::resolve(Context::EngageEditor, Host::Local, keys)
}

/// The caret-field edit `key` names, if any (`Backspace`, `Left`, `Ctrl+W`, ...).
fn caret_edit(key: Key) -> Option<FieldCmd> {
    match keymap::resolve(Context::CaretField, Host::Local, &[key]) {
        Resolved::Hit(row) => match row.command {
            CommandId::Field(command) => Some(command),
            _ => None,
        },
        Resolved::Pending | Resolved::Miss => None,
    }
}

/// The editor's own rows resolve first. The send row's first key arms the prefix (`Ready` only
/// while the send hint was painted and nothing blocks); its completion sends once. Any other
/// key is typed text or a caret-field edit of the private draft.
pub(crate) fn on_key(state: &mut TuiState, key: Key) -> InputAction {
    if !editing(state) {
        return InputAction::Consumed;
    }
    let Some(i) = index(state) else {
        return InputAction::Consumed;
    };
    let blocked = send_block(state);
    let Some(AgentWindowState { engagement: w, .. }) = state.agent_window.as_mut() else {
        return InputAction::Consumed;
    };
    let prefix = std::mem::take(&mut w.prefix);
    state.needs_redraw = true;
    let first = match prefix {
        SendPrefix::None => None,
        SendPrefix::Ready(first) | SendPrefix::Blocked(first) => Some(first),
    };
    if let Some(first) = first
        && let Resolved::Hit(row) = resolve_editor(&[first, key])
    {
        if row.command == CommandId::Mission(MissionCmd::EngageCopySent) {
            // Acts only on a painted hint over a retained copy; otherwise `c` is typed text.
            if w.copy_painted.get() && state.engagement_drafts.0[i].sent_unknown.is_some() {
                w.notice = None;
                copy_sent(state);
                return InputAction::Consumed;
            }
        } else {
            let send = row.command == CommandId::Mission(MissionCmd::EngageSend);
            if send && matches!(prefix, SendPrefix::Ready(_)) {
                if let Some(reason) = blocked {
                    w.notice = Some(reason);
                } else if w.send_painted.get() {
                    let slot = &mut state.engagement_drafts.0[i];
                    let correlation = CorrelationId::new(nanoid::nanoid!());
                    let command = LocalEngageCommand {
                        target: slot.target.clone(),
                        correlation: correlation.clone(),
                        text: slot.field.as_str().to_owned(),
                    };
                    slot.receipt = Some((correlation, None));
                    clear_view(w);
                    return InputAction::SendLocalEngagement(command);
                }
            }
            return InputAction::Consumed;
        }
    }
    match resolve_editor(&[key]) {
        Resolved::Hit(row) => match row.command {
            CommandId::Mission(MissionCmd::EngageNewline) => insert(state, "\n"),
            CommandId::Mission(MissionCmd::EngagePark) => {
                clear_view(w);
                w.active = false;
                let slot = &state.engagement_drafts.0[i];
                if !slot.kept() {
                    state.engagement_drafts.0.swap_remove(i);
                }
            }
            CommandId::Mission(MissionCmd::EngageDetailsDown) => {
                let top = w.detail_top.get().saturating_add(w.detail_page.get());
                w.detail_top.set(top);
            }
            CommandId::Mission(MissionCmd::EngageDetailsUp) => {
                let top = w.detail_top.get().saturating_sub(w.detail_page.get());
                w.detail_top.set(top);
            }
            _ => {}
        },
        Resolved::Pending => {
            w.prefix = if blocked.is_none() && w.send_painted.get() {
                SendPrefix::Ready(key)
            } else {
                SendPrefix::Blocked(key)
            };
            w.notice = blocked;
        }
        Resolved::Miss => match key {
            Key::Char(c) if !c.is_control() => insert(state, c.encode_utf8(&mut [0; 4])),
            _ => {
                let command = caret_edit(key);
                let slot = &mut state.engagement_drafts.0[i];
                if let Some(command) = command.filter(|_| !slot.pending()) {
                    slot.field.edit(command);
                    w.notice = None;
                }
            }
        },
    }
    InputAction::Consumed
}
