//! S-THREAD · peer conversation, painted (Story 26.3, slice 5).
//!
//! The frame is laid out once as plain rows ([`layout`]) for a given width and height and
//! painted from exactly that list, so what the tests read at 80×24 and 60×16 is what a
//! terminal shows. Newest turns sit at the bottom; what does not fit above is counted
//! (`N earlier`), never hidden silently. Peer text is only ever drawn inside `│ ` rows and
//! its terminal and bidirectional controls are replaced, so it can neither forge a heading
//! nor repaint the screen; the speaker labels come from the turn's typed origin.

use ratatui::prelude::*;
use ratatui::widgets::{Clear, Paragraph};

use crate::adapters::tui::conversation_thread::{
    Compose, Field, Lease, READ_ONLY_SENTENCE, Speaker, ThreadModel, Turn, UNKNOWN_SENTENCE,
    age_words, delivery_caveat, mode_word, receipt_words,
};
use crate::adapters::tui::keymap::Context;
use crate::adapters::tui::keymap::render::{rail, rail_compact, rail_pair};
use crate::adapters::tui::keymap::table_conversation::ConversationCmd;
use crate::adapters::tui::widgets::delimited_body::wrap_text;
use crate::domain::models::conversation_delivery::{DeliveryMode, DeliveryReceipt};

/// The peer's state as the host knows it, for the header line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerState {
    /// `working`, `idle`, `waiting for its operator: ...`, `last heard 14m ago`.
    pub words: String,
    pub idle: bool,
}

/// Everything the frame is painted from.
pub struct ThreadFrame<'a> {
    pub model: &'a ThreadModel,
    pub compose: &'a Compose,
    pub peer: PeerState,
    pub now_ms: u64,
}

/// One painted row and how to draw it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub text: String,
    pub kind: RowKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Header,
    TurnHead,
    Body,
    Note,
    Label,
    Field,
    Delivery,
    Caveat,
    Rail,
}

/// Replace what could repaint, reorder or forge: C0/C1 controls (a newline is the row
/// break and is handled by the wrapper) and the bidirectional and invisible format
/// characters.
pub(crate) fn visible(text: &str) -> String {
    text.chars()
        .map(|c| {
            let bidi = matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200b}'..='\u{200d}' | '\u{feff}');
            if (c.is_control() && c != '\n' && c != '\t') || bidi {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect()
}

/// Cut `text` to at most `width` cells.
fn clip(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut cells = 0;
    for c in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if cells + w > width {
            break;
        }
        out.push(c);
        cells += w;
    }
    out
}

/// Greedy word wrap by cells; a word longer than the width is cut.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match rows.last_mut() {
            Some(row)
                if row.chars().count() + 1 + word.chars().count() <= width
                    && unicode_width::UnicodeWidthStr::width(row.as_str())
                        + 1
                        + unicode_width::UnicodeWidthStr::width(word)
                        <= width =>
            {
                row.push(' ');
                row.push_str(word);
            }
            _ => rows.push(clip(word, width)),
        }
    }
    rows
}

/// The cramped explanation: as much of it as fits, then the closing `(<peer>'s policy decides)`.
fn compact_caveat(full: &str, tail: &str, width: usize) -> String {
    let tail_width = unicode_width::UnicodeWidthStr::width(tail);
    if tail_width + 2 >= width {
        return clip(tail, width);
    }
    let head = full.strip_suffix(tail).unwrap_or(full).trim_end();
    format!("{}… {tail}", clip(head, width - tail_width - 2))
}

fn clock(ms: u64) -> String {
    let secs = ms / 1_000;
    format!(
        "{:02}:{:02}:{:02}",
        (secs / 3_600) % 24,
        (secs / 60) % 60,
        secs % 60
    )
}

/// `peer` is the other side of the thread: a peer turn is to `you`, every other turn is to `peer`.
fn head_of(turn: &Turn, peer: &str) -> String {
    let (from, to) = match &turn.speaker {
        Speaker::Peer(_) => (turn.speaker.label(), "you".to_owned()),
        other => (other.label(), peer.to_owned()),
    };
    let mut head = format!(
        "{} {from} -> {to} [{}]",
        clock(turn.seen_ms),
        mode_word(turn.mode)
    );
    if turn.asks_you.is_some() {
        head.push_str(" asks you");
    }
    if let Some(receipt) = &turn.receipt {
        head.push(' ');
        head.push_str(&receipt_words(receipt));
    }
    head
}

/// The frame's rows for a `width` × `height` area: header, turns (newest last), the Reply
/// label and field, the Delivery row, its caveat and the rail. At most `height` rows, each at
/// most `width` cells.
#[must_use]
pub fn layout(frame: &ThreadFrame<'_>, width: usize, height: usize) -> Vec<Row> {
    let width = width.max(8);
    let peer = frame.model.peer();
    let compose = frame.compose;
    let active = compose.active_peer() == Some(peer);
    let identity = format!("{peer} | remote | {}", frame.peer.words);
    let mut header = format!("{identity} | spend not reported");
    if unicode_width::UnicodeWidthStr::width(header.as_str()) > width {
        // The narrow form of `spend not reported` (CC-9): a cut phrase says nothing, so the
        // identity gives way to it.
        let narrow = " | spend n/r";
        header = format!(
            "{}{narrow}",
            clip(&identity, width.saturating_sub(narrow.len()))
        );
    }
    let mut fixed_top = vec![Row {
        text: clip(&header, width),
        kind: RowKind::Header,
    }];
    if frame.model.omitted() > 0 {
        fixed_top.push(Row {
            text: clip(
                &format!(
                    "{} earlier events are no longer kept.",
                    frame.model.omitted()
                ),
                width,
            ),
            kind: RowKind::Note,
        });
    }

    // The compose area, from the bottom up. `compact` is the cramped form: the explanation
    // keeps one row (its tail, which names whose policy decides, always stays) and the draft one.
    let bottom_rows = |compact: bool| -> Vec<Row> {
        let mut bottom: Vec<Row> = Vec::new();
        let mode = if active {
            compose.mode()
        } else {
            DeliveryMode::Steer
        };
        let rail = if compose.lease() == Lease::Observer {
            READ_ONLY_SENTENCE.to_owned()
        } else {
            let ctx = Context::PeerThread;
            let send = rail_compact(ctx, ConversationCmd::Send);
            let field = rail(ctx, ConversationCmd::Field);
            let park = rail(ctx, ConversationCmd::Park);
            if compose.field() == Field::Delivery && active {
                let choose = format!(
                    "[{}]",
                    rail_pair(ctx, ConversationCmd::Previous, ConversationCmd::Next)
                );
                format!("{choose} Choose  {field} Reply  {send} Send  {park} Park")
            } else {
                format!("{send} Send  {field} Delivery  {park} Park")
            }
        };
        bottom.push(Row {
            text: clip(&rail, width),
            kind: RowKind::Rail,
        });
        // The caveat always ends in `(<peer>'s policy decides)`: it wraps rather than clips.
        let caveat_text = delivery_caveat(peer, mode, frame.peer.idle);
        let caveat = if compact {
            vec![compact_caveat(
                &caveat_text,
                &format!("({peer}'s policy decides)"),
                width,
            )]
        } else {
            wrap_words(&caveat_text, width)
        };
        for row in caveat.into_iter().rev() {
            bottom.push(Row {
                text: row,
                kind: RowKind::Caveat,
            });
        }
        let mark = |m: DeliveryMode| if m == mode { "(*)" } else { "( )" };
        let focus = if active && compose.field() == Field::Delivery {
            '>'
        } else {
            ' '
        };
        bottom.push(Row {
            text: clip(
                &format!(
                    "{focus}{} steer {} queue {} interrupt {} hold",
                    mark(DeliveryMode::Steer),
                    mark(DeliveryMode::Queue),
                    mark(DeliveryMode::Interrupt),
                    mark(DeliveryMode::Hold)
                ),
                width,
            ),
            kind: RowKind::Delivery,
        });
        // The draft: its last rows, so the caret end is always visible; at most three.
        let draft = if active {
            visible(compose.text(peer))
        } else {
            String::new()
        };
        let (field_rows, _) = wrap_text(&draft, width.saturating_sub(2).max(1), usize::MAX);
        let skip = field_rows.len().saturating_sub(if compact { 1 } else { 3 });
        let mut shown: Vec<String> = field_rows.into_iter().skip(skip).collect();
        if shown.is_empty() {
            shown.push(String::new());
        }
        let last = shown.len() - 1;
        for (at, row) in shown.into_iter().enumerate() {
            let caret = if at == last
                && active
                && compose.field() == Field::Reply
                && compose.lease() == Lease::Writer
            {
                "_"
            } else {
                ""
            };
            bottom.push(Row {
                text: clip(&format!("> {row}{caret}"), width),
                kind: RowKind::Field,
            });
        }
        bottom.push(Row {
            text: clip(&compose.reply_label(frame.model), width),
            kind: RowKind::Label,
        });
        bottom.reverse();
        bottom
    };
    let mut bottom = bottom_rows(false);
    if height.saturating_sub(fixed_top.len() + bottom.len()) < 3 {
        bottom = bottom_rows(true);
    }

    // Turns fill what is left, newest at the bottom.
    let reserved = fixed_top.len() + bottom.len();
    let room = height.saturating_sub(reserved);
    let body_width = width.saturating_sub(2).max(1);
    let mut chunks: Vec<Vec<Row>> = Vec::new();
    for turn in frame.model.turns() {
        let mut rows = vec![Row {
            text: clip(&head_of(turn, peer), width),
            kind: RowKind::TurnHead,
        }];
        let (body, _) = wrap_text(&visible(&turn.body), body_width, 200);
        for row in body {
            rows.push(Row {
                text: clip(&format!("│ {row}"), width),
                kind: RowKind::Body,
            });
        }
        if matches!(turn.receipt, Some(DeliveryReceipt::Unknown(_))) {
            rows.push(Row {
                text: clip(&UNKNOWN_SENTENCE.replace("srv", peer), width),
                kind: RowKind::Note,
            });
        }
        chunks.push(rows);
    }
    let mut visible_rows: Vec<Row> = Vec::new();
    let mut earlier = 0usize;
    if chunks.is_empty() {
        visible_rows.push(Row {
            text: clip("No messages yet. Type below to start.", width),
            kind: RowKind::Note,
        });
    } else {
        let mut used = 0usize;
        let mut kept: Vec<&Vec<Row>> = Vec::new();
        for chunk in chunks.iter().rev() {
            // One row of the budget is held back for the `N earlier` marker when
            // anything is cut.
            if used + chunk.len()
                > room.saturating_sub(usize::from(!kept.is_empty() || chunks.len() > 1))
                && !kept.is_empty()
            {
                break;
            }
            used += chunk.len();
            kept.push(chunk);
        }
        earlier = chunks.len() - kept.len();
        kept.reverse();
        if earlier > 0 {
            visible_rows.push(Row {
                text: clip(&format!("{earlier} earlier turns above"), width),
                kind: RowKind::Note,
            });
        }
        for chunk in kept {
            visible_rows.extend(chunk.iter().cloned());
        }
        // The newest turn alone can be taller than the room: keep its head and tail.
        if visible_rows.len() > room && room > 0 {
            // Its head names who said it, from the typed origin, so it always stays; the
            // rest is the tail of the body (the part nearest the reply field).
            let head = visible_rows
                .iter()
                .rposition(|row| row.kind == RowKind::TurnHead)
                .map(|at| visible_rows[at].clone());
            let cut = visible_rows.len() - room;
            visible_rows.drain(..cut);
            if let Some(head) = head
                && room >= 2
                && visible_rows.first().is_some_and(|row| row != &head)
            {
                visible_rows[0] = head;
            }
        }
    }
    let _ = earlier;
    let mut rows = fixed_top;
    rows.extend(visible_rows);
    rows.extend(bottom);
    rows.truncate(height);
    rows
}

/// Paint the frame into `area`.
pub fn render(frame: &mut Frame<'_>, area: Rect, view: &ThreadFrame<'_>) {
    let rows = layout(view, usize::from(area.width), usize::from(area.height));
    let lines: Vec<Line<'_>> = rows
        .iter()
        .map(|row| {
            let style = match row.kind {
                RowKind::Header | RowKind::TurnHead => {
                    Style::default().add_modifier(Modifier::BOLD)
                }
                RowKind::Caveat | RowKind::Rail | RowKind::Note => {
                    Style::default().add_modifier(Modifier::DIM)
                }
                RowKind::Body | RowKind::Label | RowKind::Field | RowKind::Delivery => {
                    Style::default()
                }
            };
            Line::from(Span::styled(row.text.clone(), style))
        })
        .collect();
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines), area);
}

/// The Stage's one receipt line for a turn the operator sent, for the common compositor.
#[must_use]
pub fn stage_receipt(model: &ThreadModel, turn: &Turn, now_ms: u64) -> String {
    crate::adapters::tui::conversation_thread::stage_line(
        model.peer(),
        turn.mode,
        turn.receipt.as_ref(),
        now_ms.saturating_sub(turn.seen_ms),
    )
}

/// The Stage's Origin block for an answer from the peer: the verified label, then `│ ` rows.
#[must_use]
pub fn origin_block(turn: &Turn, width: usize) -> Vec<String> {
    let mut rows = vec![clip(&turn.speaker.label(), width)];
    let (body, _) = wrap_text(&visible(&turn.body), width.saturating_sub(2).max(1), 200);
    rows.extend(body.into_iter().map(|row| clip(&format!("│ {row}"), width)));
    rows
}

#[must_use]
pub fn age_of(turn: &Turn, now_ms: u64) -> String {
    age_words(now_ms.saturating_sub(turn.seen_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cramped_frame_keeps_the_newest_turn_and_the_policy_tail() {
        use crate::domain::models::conversation_delivery::{LocalAuthor, MessageId, ThreadId};
        let mut model = ThreadModel::new("hq", "agent-26a93ed9");
        model.note_sent(
            &ThreadId::parse("t1").unwrap(),
            &MessageId::parse("m1").unwrap(),
            LocalAuthor::Writer,
            DeliveryMode::Queue,
            "disk is full on build-3",
            None,
            1_000,
        );
        let mut compose = Compose::new(Lease::Writer);
        compose.switch_peer("agent-26a93ed9");
        let frame = ThreadFrame {
            model: &model,
            compose: &compose,
            peer: PeerState {
                words: "no word yet".to_owned(),
                idle: true,
            },
            now_ms: 2_000,
        };
        // The 60x16 window leaves the frame nine rows inside its border.
        let rows = layout(&frame, 58, 9);
        let text: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
        assert!(rows.len() <= 9);
        assert!(
            text.iter()
                .any(|row| row.contains("you -> agent-26a93ed9 [queue]")),
            "the newest turn's head: {text:?}"
        );
        assert!(
            text.iter()
                .any(|row| row.contains("disk is full on build-3")),
            "its body: {text:?}"
        );
        assert!(
            text.iter()
                .any(|row| row.ends_with("(agent-26a93ed9's policy decides)")),
            "whose policy decides is never dropped: {text:?}"
        );
        assert!(text.iter().any(|row| row.contains("[^X Enter] Send")));
    }

    #[test]
    fn controls_and_bidirectional_marks_never_reach_the_screen() {
        let drawn = visible("a\u{1b}[2Jb\u{202e}c\u{200b}d");
        assert_eq!(drawn, "a\u{fffd}[2Jb\u{fffd}c\u{fffd}d");
    }
}
