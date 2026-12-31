//! The paint of the agent window (Story 21.7 A7): the shared text-window painter
//! ([`artifact_window::paint`]) with the agent's rail in front: `p` Pause or Resume and `x` Kill
//! are painted only where they act now (a live agent in a state that allows them), and a key
//! whose hint was not painted whole is inert (the state records which hints the paint made
//! live).

use ratatui::prelude::*;

use super::artifact_window::{Chrome, paint};
use crate::adapters::tui::agent_window::{can_kill, pause_label};
use crate::adapters::tui::keymap::Context as KeyContext;
use crate::adapters::tui::keymap::render::rail;
use crate::adapters::tui::keymap::table_mission::MissionCmd;
use crate::adapters::tui::state::TuiState;

pub fn render(frame: &mut Frame<'_>, rect: Rect, state: &TuiState, title: &str, show_caret: bool) {
    let Some(window) = state.agent_window.as_ref() else {
        return;
    };
    #[cfg(feature = "local-engage")]
    if crate::adapters::tui::agent_engagement::covers_window(state) {
        paint_editor(frame, rect, state, show_caret);
        return;
    }
    let mut lead = Vec::with_capacity(2);
    if let Some(label) = pause_label(state) {
        lead.push((
            format!(
                "{} {label}",
                rail(KeyContext::AgentWindow, MissionCmd::Pause)
            ),
            Some("pause"),
        ));
    }
    if can_kill(state) {
        lead.push((
            format!("{} Kill", rail(KeyContext::AgentWindow, MissionCmd::Kill)),
            Some("kill"),
        ));
    }
    paint(
        frame,
        rect,
        &state.theme,
        &window.text,
        title,
        show_caret,
        Chrome {
            context: KeyContext::AgentWindow,
            copy: MissionCmd::CopyTranscript,
            lead,
        },
    );
    #[cfg(feature = "local-engage")]
    paint_entry(frame, rect, state);
}

/// The `e` hint on the otherwise empty bottom border. `e` acts only when its key and label
/// were painted whole (the window records that).
#[cfg(feature = "local-engage")]
fn paint_entry(frame: &mut Frame<'_>, rect: Rect, state: &TuiState) {
    use crate::adapters::tui::agent_engagement as engage;
    use crate::adapters::tui::text_geometry::cells;

    let Some(window) = state.agent_window.as_ref() else {
        return;
    };
    let w = &window.engagement;
    w.entry_painted.set(false);
    let width = rect.width.saturating_sub(2);
    if rect.height < 3 || width == 0 || window.text.search.editing {
        return;
    }
    let Some(label) = engage::entry_label(state) else {
        return;
    };
    let key = rail(KeyContext::AgentWindow, MissionCmd::Engage);
    let hint = match w.notice {
        Some(why) => format!(" {key} {label} · {why} "),
        None => format!(" {key} {label} "),
    };
    let style = Style::default().fg(state.theme.colors.fg_secondary);
    let area = Rect::new(rect.x + 1, rect.bottom() - 1, width, 1);
    frame.render_widget(Line::styled(hint, style), area);
    w.entry_painted
        .set(cells(&key) + cells(label) + 2 <= usize::from(width));
}

/// The protected instruction editor (or its shield) in place of the transcript. Every key hint
/// is the registry rail of its `EngageEditor` row; the send hint is painted (and `Ctrl+X Enter`
/// live) only for a ready source whose exact attempt fits.
#[cfg(feature = "local-engage")]
fn paint_editor(frame: &mut Frame<'_>, rect: Rect, state: &TuiState, show_caret: bool) {
    use ratatui::widgets::{Block, Borders, Clear};

    use crate::adapters::tui::agent_engagement as engage;
    use crate::adapters::tui::keymap::render::{rail_pair, rail_rest};
    use crate::adapters::tui::text_geometry as geom;
    use crate::adapters::tui::widgets::input_box::InputGeometry;
    use crate::domain::services::peer_text::{sanitize_display_line, sanitize_tool_text_block};
    use crate::infrastructure::subagent::LocalEngageStatus as Status;

    let Some(window) = state.agent_window.as_ref() else {
        return;
    };
    let w = &window.engagement;
    w.send_painted.set(false);
    w.copy_painted.set(false);
    let c = &state.theme.colors;
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Engage · sent to the worker's provider; do not send secrets ")
        .border_style(Style::default().fg(c.info_border))
        .style(Style::default().fg(c.fg_primary).bg(c.bg_surface));
    frame.render_widget(Clear, rect);
    frame.render_widget(block, rect);
    let inner = rect.inner(Margin::new(1, 1));
    if engage::shielded(state) {
        let back = rail(KeyContext::AgentWindow, MissionCmd::Back);
        let shield = format!("Source unavailable · draft parked privately  {back} Back");
        frame.render_widget(Line::raw(shield), inner);
        return;
    }
    let Some(slot) = engage::current(state) else {
        return;
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let width = usize::from(inner.width);
    let mut y = inner.y;
    let foot = inner.bottom() - 1;
    let row = |y| Rect::new(inner.x, y, inner.width, 1);
    let attempt = sanitize_display_line(slot.target.attempt.as_str());
    let root = sanitize_display_line(&slot.target.root);
    let status = engage::status(state);
    let receipt: String = match status {
        None if slot.receipt.is_some() => "Receipt: Submitting · not yet acknowledged".into(),
        None => "Receipt: Not sent".into(),
        Some(Status::Recorded) => "Receipt: Recorded · no handoff confirmed".into(),
        Some(Status::Accepted) => "Receipt: Accepted · not yet attached to a request".into(),
        Some(Status::Attached { .. }) => "Receipt: Attached".into(),
        Some(Status::Replied { .. }) => "Receipt: Replied".into(),
        Some(Status::Refused { reason }) => format!("Receipt: Refused · {reason:?}"),
        Some(Status::Unknown) => "Receipt: Unknown · unconfirmed; not retried".into(),
        Some(Status::Handed) => "Receipt: Handed to the daemon's agent · not read back".into(),
    };
    // Receipt outranks all optional metadata, even in a one-row viewport.
    frame.render_widget(Line::raw(receipt), row(y));
    if y == foot {
        return;
    }
    y += 1;
    let room = usize::from(foot - y);
    let attempt_line = format!("Attempt: {attempt}");
    let root_line = format!("Root: {root}");
    let mut details = Vec::new();
    detail_rows(&mut details, &attempt_line, width);
    detail_rows(&mut details, &root_line, width);
    let target_rows = details.len();
    let notice = w.notice.or_else(|| engage::send_block(state));
    let note = notice.map(|why| format!("Send unavailable: {why}"));
    if let Some(line) = &note {
        detail_rows(&mut details, line, width);
    }
    // What the daemon said of a refused send (attached host), in its own words.
    let daemon = w
        .daemon_note
        .as_deref()
        .map(|words| format!("Daemon: {}", sanitize_display_line(words)));
    if let Some(line) = &daemon {
        detail_rows(&mut details, line, width);
    }
    // The latest `Unknown` send stays visible, read-only, under a warning.
    let sent = engage::sent_unknown(state);
    if sent.is_some() {
        detail_rows(&mut details, engage::UNKNOWN_WARNING, width);
    }
    let reply;
    let request;
    let record;
    if let Some(Status::Replied { .. }) = status {
        let body = w.reply.as_deref().filter(|_| engage::editing(state));
        let absent = w.reply_note.unwrap_or("Committed reply text unavailable");
        reply = sanitize_tool_text_block(body.unwrap_or(absent));
        details.push("Reply:");
        detail_rows(&mut details, &reply, width);
    }
    if let Some(Status::Attached { request: id } | Status::Replied { request: id, .. }) = status {
        request = format!("Request: {}", sanitize_display_line(id));
        detail_rows(&mut details, &request, width);
    }
    if let Some(Status::Replied {
        ordinal, artifact, ..
    }) = status
    {
        record = format!("Record: turn {ordinal} · {}", artifact.id);
        detail_rows(&mut details, &record, width);
    }

    let sent_text;
    if let Some(copy) = sent {
        sent_text = sanitize_tool_text_block(&copy.text);
        detail_rows(&mut details, engage::SENT_UNKNOWN_LABEL, width);
        detail_rows(&mut details, &sent_text, width);
    }

    let exact = attempt == slot.target.attempt.as_str() && root == slot.target.root;
    let send_row =
        engage::source_ready(state) && exact && w.detail_top.get() == 0 && room >= target_rows + 2;
    let available = room - usize::from(send_row);
    // One row stays for the draft; a viewport without that room still shows one detail row.
    let viewport = match available {
        0 => 0,
        1 => 1,
        rows => rows - 1,
    };
    let page = details.len().min(viewport);
    let start = w.detail_top.get().min(details.len().saturating_sub(page));
    w.detail_top.set(start);
    w.detail_page.set(page);
    for line in details.iter().skip(start).take(page) {
        frame.render_widget(Line::raw(*line), row(y));
        y += 1;
    }
    let editor = KeyContext::EngageEditor;
    if send_row {
        let full = rail(editor, MissionCmd::EngageSend);
        // While its first key is armed, the hint names the key that completes the send.
        let key = if w.armed() {
            rail_rest(editor, MissionCmd::EngageSend, 1)
        } else {
            full.clone()
        };
        let verb = if sent.is_some() { "Send new" } else { "Send" };
        let send = format!("{key} {verb} to {attempt}");
        let hint = if geom::cells(&send) <= width {
            send
        } else {
            format!("{full} {verb}")
        };
        w.send_painted
            .set(geom::cells(&hint) <= width && show_caret);
        frame.render_widget(Line::raw(hint), row(foot - 1));
    }
    let newline = rail(editor, MissionCmd::EngageNewline);
    let park = rail(editor, MissionCmd::EngagePark);
    let mut keys = if details.len() > page {
        let pages = rail_pair(
            editor,
            MissionCmd::EngageDetailsUp,
            MissionCmd::EngageDetailsDown,
        );
        format!("{newline} Newline  {park} Park  [{pages}] Details")
    } else {
        format!("{newline} Newline  {park} Park")
    };
    if sent.is_some() {
        keys.push_str(&format!(
            "  {} Copy sent",
            rail(editor, MissionCmd::EngageCopySent)
        ));
        // The chord acts only when its hint was painted whole (the send hint's rule).
        w.copy_painted
            .set(geom::cells(&keys) <= width && show_caret);
    }
    frame.render_widget(Line::raw(keys), row(foot));
    let end = foot - u16::from(send_row);
    if y >= end {
        return;
    }

    // The editor admits only text that is already safe: the painted bytes are the sent bytes.
    // Reuse Main's whole-grapheme geometry, never its buffer, history, or submit action.
    let safe = slot.field.as_str();
    let cursor = slot.field.cursor();
    let geometry = InputGeometry::new(safe, width);
    let (cy, cx) = geometry.cursor(safe, cursor);
    let visible = usize::from(end - y);
    let first = geometry.scroll_to_show(cy, 0, visible);
    for (dy, n) in (first..geometry.row_count()).take(visible).enumerate() {
        frame.render_widget(Line::raw(geometry.row_text(safe, n)), row(y + dy as u16));
    }
    if show_caret {
        let x = inner.x + cx.min(width - 1) as u16;
        frame.set_cursor_position((x, y + (cy - first) as u16));
    }
}

/// Keep borrowed, whole-grapheme rows. A long request/record is pageable, not ellipsized.
#[cfg(feature = "local-engage")]
fn detail_rows<'a>(out: &mut Vec<&'a str>, text: &'a str, width: usize) {
    for mut line in text.split('\n') {
        if line.is_empty() {
            out.push("");
        }
        while !line.is_empty() {
            let part = crate::adapters::tui::text_geometry::clip(line, width);
            if part.is_empty() {
                // Width smaller than one cluster (e.g. while resizing).
                out.push(line);
                break;
            }
            out.push(part);
            line = &line[part.len()..];
        }
    }
}

/// Paint the exact reader with the native rail. Relations occupy only the otherwise
/// empty bottom border and are actionable only when their whole hint fits.
#[cfg(feature = "session-visit")]
pub(crate) fn render_visit(
    frame: &mut Frame<'_>,
    rect: Rect,
    state: &TuiState,
    title: &str,
    show_caret: bool,
) {
    use crate::adapters::tui::keymap::render::rail_arrows;
    use crate::adapters::tui::text_geometry::cells;

    let Some(visit) = state.session_visit.as_ref() else {
        return;
    };
    let context = KeyContext::SessionVisit;
    paint(
        frame,
        rect,
        &state.theme,
        &visit.text,
        title,
        show_caret,
        Chrome {
            context,
            copy: MissionCmd::CopySource,
            lead: Vec::new(),
        },
    );
    visit.relations_painted.set(false);
    if visit.text.search.editing || rect.height < 3 || rect.width < 3 {
        return;
    }
    // While a related open is pending the cue takes the relation hint's place and the
    // relation keys stay inert (`relations_painted` stays false).
    let pending = visit.opening.is_some();
    let hint = if pending {
        format!(
            " {} Cancel  Opening related source… ",
            rail(context, MissionCmd::Back)
        )
    } else {
        match visit.relations() {
            (true, true) => format!(
                " {} Related ",
                rail_arrows(context, MissionCmd::PreviousVisit, MissionCmd::NextVisit)
            ),
            (true, false) => format!(
                " {} Previous source ",
                rail(context, MissionCmd::PreviousVisit)
            ),
            (false, true) => format!(" {} Next source ", rail(context, MissionCmd::NextVisit)),
            (false, false) => return,
        }
    };
    let width = rect.width - 2;
    if cells(&hint) <= usize::from(width) {
        frame.render_widget(
            Line::styled(hint, Style::default().fg(state.theme.colors.fg_secondary)),
            Rect::new(rect.x + 1, rect.bottom() - 1, width, 1),
        );
        visit.relations_painted.set(!pending);
    }
}
