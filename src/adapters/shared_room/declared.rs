//! How a text another host declared is shown: one safe line, never a tag or a screen command.
//! Shared by the surfaces that print it and by the room view's own wording, so both neutralise
//! alike.

use crate::domain::services::peer_text::sanitize_display_line;

/// Characters that read as layout or direction and are never shown from another host.
fn is_layout(c: char) -> bool {
    matches!(
        c,
        '\u{200b}'..='\u{200f}' | '\u{2028}' | '\u{2029}' | '\u{feff}' | '\u{061c}'
    )
}

/// One safe line of text another host wrote: controls, line breaks, direction marks and the
/// record gutter are gone, runs of space are one space, and the text stops after `max` chars
/// with an ellipsis. It can neither repaint the screen nor pose as one of its rows.
#[must_use]
pub fn inert(text: &str, max: usize) -> String {
    let line = sanitize_display_line(text);
    let mut out = String::with_capacity(line.len());
    for c in line.chars().filter(|c| !is_layout(*c)) {
        out.push(if c == '│' { '|' } else { c });
    }
    if out.chars().count() > max {
        let mut cut: String = out.chars().take(max.saturating_sub(1)).collect();
        cut.push('…');
        return cut;
    }
    out
}

/// A name another host declared, as one safe word group on a label: controls and direction
/// marks are gone, and the brackets that would let it forge a `(you)` or a role are square.
#[must_use]
pub fn declared(text: &str) -> String {
    inert(text, 24)
        .replace('(', "[")
        .replace(')', "]")
        // `|` is the record's own separator on the outcome line.
        .replace('|', "/")
}
