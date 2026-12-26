//! Text helpers of the room screens: inert display of other people's words, wrapping by
//! terminal cells, and the figures a budget is shown and typed in.

use crate::adapters::shared_room::Budget;
use crate::adapters::tui::text_geometry as geom;
use crate::domain::services::peer_text::sanitize_display_line;

/// Characters that read as layout or direction and are never shown from another host.
fn is_layout(c: char) -> bool {
    matches!(
        c,
        '\u{200b}'..='\u{200f}' | '\u{2028}' | '\u{2029}' | '\u{feff}' | '\u{061c}'
    )
}

/// The refusal of a post over the chat limit: how big it was, the limit, and the ways out.
pub(crate) fn too_long_words(bytes: usize) -> String {
    let tenths = bytes * 10 / 1024;
    format!(
        "Too long for chat ({}.{} KB, limit 4 KB). Shorten it, or have your agent post it as a contribution.",
        tenths / 10,
        tenths % 10
    )
}

/// One safe line of text another host wrote: controls, line breaks, direction marks and the
/// record gutter are gone, runs of space are one space, and the text stops after `max` chars
/// with an ellipsis. It can neither repaint the screen nor pose as one of its rows.
pub(crate) fn inert(text: &str, max: usize) -> String {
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

/// `text` wrapped at `width` cells: words stay whole, a word wider than a row is cut.
pub(crate) fn wrap(text: &str, width: usize) -> Vec<String> {
    wrap_hanging(text, "", "", width)
}

/// [`wrap`] with `first` before the first row and `rest` before every other row.
pub(crate) fn wrap_hanging(text: &str, first: &str, rest: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut rows = Vec::new();
    let mut row = first.to_owned();
    let mut fresh = true;
    for word in text.split_whitespace() {
        let mut word = word;
        loop {
            let room = width.saturating_sub(geom::cells(&row) + usize::from(!fresh));
            if geom::cells(word) <= room {
                if !fresh {
                    row.push(' ');
                }
                row.push_str(word);
                fresh = false;
                break;
            }
            let indent = if rows.is_empty() { first } else { rest };
            if !fresh {
                rows.push(std::mem::replace(&mut row, rest.to_owned()));
                fresh = true;
                continue;
            }
            // A word wider than an empty row: cut it at the row's edge.
            let budget = width.saturating_sub(geom::cells(indent)).max(1);
            let head = geom::clip(word, budget);
            let head = if head.is_empty() {
                word.chars().next().map_or("", |c| &word[..c.len_utf8()])
            } else {
                head
            };
            row.push_str(head);
            rows.push(std::mem::replace(&mut row, rest.to_owned()));
            word = &word[head.len()..];
            if word.is_empty() {
                break;
            }
        }
    }
    if !fresh || rows.is_empty() {
        rows.push(row);
    }
    rows
}

/// `$6.00`, or the exact figure when it is not whole cents.
pub(crate) fn money(micros: u64) -> String {
    let whole = micros / 1_000_000;
    let frac = micros % 1_000_000;
    if frac.is_multiple_of(10_000) {
        return format!("${whole}.{:02}", frac / 10_000);
    }
    let digits = format!("{frac:06}");
    format!("${whole}.{}", digits.trim_end_matches('0'))
}

/// `200k`, `1M`, or the plain number.
pub(crate) fn tokens(count: u64) -> String {
    if count >= 1_000_000 && count.is_multiple_of(1_000_000) {
        format!("{}M", count / 1_000_000)
    } else if count >= 1_000 && count.is_multiple_of(1_000) {
        format!("{}k", count / 1_000)
    } else {
        count.to_string()
    }
}

/// A size as the decision frames say it: whole kilobytes, rounded up, at least `1 KB`.
pub(crate) fn kilobytes(bytes: u64) -> String {
    format!("{} KB", bytes.div_ceil(1024).max(1))
}

/// `text` on one row of at most `width` cells: longer text ends in an ellipsis.
pub(crate) fn fit(text: &str, width: usize) -> String {
    if geom::cells(text) <= width {
        return text.to_owned();
    }
    let mut cut = geom::clip(text, width.saturating_sub(1)).to_owned();
    cut.push('…');
    cut
}

/// `$6.00 and 200k tokens`, `$6.00` or `200k tokens`.
pub(crate) fn budget_words(budget: &Budget) -> String {
    match (budget.cost_micros, budget.tokens) {
        (Some(micros), Some(count)) => format!("{} and {} tokens", money(micros), tokens(count)),
        (Some(micros), None) => money(micros),
        (None, Some(count)) => format!("{} tokens", tokens(count)),
        (None, None) => "no limit set".to_owned(),
    }
}

/// `23:41 h`: hours and minutes left, never negative.
pub(crate) fn countdown(remaining_ms: u64) -> String {
    let minutes = remaining_ms / 60_000;
    format!("{:02}:{:02} h", minutes / 60, minutes % 60)
}

/// Digits with at most `decimals` decimals, as a whole number of `unit`ths: `6.5` of a unit of
/// 1,000,000 is 6,500,000. `None` when it is not a plain number or not exact.
fn scaled(text: &str, unit: u64, decimals: usize) -> Option<u64> {
    let (int, frac) = text.split_once('.').unwrap_or((text, ""));
    let plain = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    if (int.is_empty() && frac.is_empty()) || !plain(int) || !plain(frac) || frac.len() > decimals {
        return None;
    }
    let mut total = if int.is_empty() {
        0
    } else {
        int.parse::<u64>().ok()?.checked_mul(unit)?
    };
    let mut scale = unit;
    for digit in frac.bytes() {
        let digit = u64::from(digit - b'0');
        if !scale.is_multiple_of(10) {
            if digit != 0 {
                return None;
            }
            continue;
        }
        scale /= 10;
        total = total.checked_add(digit.checked_mul(scale)?)?;
    }
    Some(total)
}

/// Money typed as `6`, `6.00` or `$6.50`, in millionths of a dollar. Empty is `Ok(None)`.
pub(crate) fn parse_money(text: &str) -> Result<Option<u64>, ()> {
    let text = text.trim().trim_start_matches('$').trim();
    if text.is_empty() {
        return Ok(None);
    }
    scaled(text, 1_000_000, 6).map(Some).ok_or(())
}

/// Tokens typed as `60000`, `60k` or `1.5M`. Empty is `Ok(None)`.
pub(crate) fn parse_tokens(text: &str) -> Result<Option<u64>, ()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let (digits, unit, decimals) = match text.chars().last() {
        Some('k' | 'K') => (&text[..text.len() - 1], 1_000, 3),
        Some('m' | 'M') => (&text[..text.len() - 1], 1_000_000, 6),
        _ => (text, 1, 0),
    };
    scaled(digits, unit, decimals).map(Some).ok_or(())
}

/// The one sentence of a withdrawn answer.
pub(crate) fn withdrawn_words(room: &str) -> String {
    format!(
        "Your answer to {} is withdrawn and this session is free.",
        inert(room, 40)
    )
}
