//! The record of a room as a screen reads it (Story 28.1, slice 8; EXPERIENCE.md C04 and C06
//! to C08): the entries in each sender's time order, the day and actor lines, the catch-up
//! card, the outcomes under my own posts and the Details under any post.
//!
//! What another member wrote is data. Its label (who, whose operator, introduced or former
//! member) is built here from the room's own membership and stands on the header row; its text
//! goes only into rows that start with `│ `, one line of text per row, with every control
//! character, direction mark and the gutter glyph itself shown as an inert symbol. Nothing a
//! body says can begin a header row, a selection marker, a divider or a rail.
//!
//! [`RoomCursor`] is what the reader keeps: the selected entry and the entries opened for
//! Details are named by the entry's hash, never by a row number, so a post that arrives above,
//! a card that folds or a record that grows leaves them on the same entry.

use crate::adapters::shared_room::{
    EntryHash, EntryKind, MemberStateView, MemberView, OutcomeView, PhaseView, PostView,
    RefusalReason, RoomView, VoidWhy,
};
use crate::adapters::tui::text_geometry as geom;
use crate::domain::models::PeerId;

/// Rows of one post's text before the rest waits for Details.
const BODY_ROWS: usize = 6;
/// Rows of one post's text at most, Details open.
const BODY_ROWS_OPEN: usize = 200;

/// One entry the reader can select.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryKey {
    /// The catch-up card.
    Card,
    /// One post of the record.
    Post(EntryHash),
}

/// Which way the selection moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Move {
    Previous,
    Next,
}

/// What the reader keeps of a room: where it is and what it opened.
#[derive(Debug, Default)]
pub struct RoomCursor {
    selected: Option<EntryKey>,
    /// Position of the selection among the entries when it was last moved: where it goes when
    /// its entry is gone.
    at: usize,
    details: Vec<EntryHash>,
    card_open: Option<bool>,
    /// The posts the reader had in front of it when it last left the room; `None` before the
    /// first look.
    looked: Option<Vec<EntryHash>>,
    /// Seconds east of UTC for the clock times of the record.
    offset_secs: i32,
}

/// The catch-up card's two cases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Catch {
    /// First look at a room that already has a record.
    First { entries: usize },
    /// Back after a look: what arrived since.
    Away { fresh: usize },
}

impl RoomCursor {
    #[must_use]
    pub fn new(offset_secs: i32) -> Self {
        Self {
            offset_secs,
            ..Self::default()
        }
    }

    /// The wall-clock time of day of `at_ms` as the reader's own clock shows it.
    #[must_use]
    pub fn time_of(&self, at_ms: u64) -> String {
        date_and_time(at_ms, self.offset_secs).1
    }

    /// The posts in the order the host gives them (causal first, the same on every host): the
    /// order every screen of the record uses.
    fn ordered(view: &RoomView) -> Vec<&PostView> {
        view.posts.iter().collect()
    }

    fn catch(&self, view: &RoomView) -> Option<Catch> {
        let total = view.posts.len();
        match &self.looked {
            None if total > 0 => Some(Catch::First { entries: total }),
            Some(looked) => {
                let fresh = view
                    .posts
                    .iter()
                    .filter(|post| !looked.contains(&post.entry))
                    .count();
                (fresh > 0).then_some(Catch::Away { fresh })
            }
            None => None,
        }
    }

    fn card_is_open(&self, catch: Catch) -> bool {
        self.card_open
            .unwrap_or(matches!(catch, Catch::First { .. }))
    }

    /// The entries the reader can select, top to bottom, with the folded ones left out.
    fn entries(&self, view: &RoomView) -> Vec<EntryKey> {
        let mut keys = Vec::new();
        let catch = self.catch(view);
        if let Some(catch) = catch {
            keys.push(EntryKey::Card);
            if matches!(catch, Catch::First { .. }) && !self.card_is_open(catch) {
                return keys;
            }
        }
        keys.extend(
            Self::ordered(view)
                .into_iter()
                .map(|post| EntryKey::Post(post.entry)),
        );
        keys
    }

    /// Where the selection is now: the chosen entry while it exists, else the entry that took
    /// its place, else the first the card or newest post offers.
    fn current(&self, view: &RoomView) -> Option<EntryKey> {
        let entries = self.entries(view);
        if let Some(chosen) = &self.selected
            && entries.contains(chosen)
        {
            return Some(chosen.clone());
        }
        if self.selected.is_some() {
            return entries
                .get(self.at.min(entries.len().saturating_sub(1)))
                .cloned();
        }
        match entries.first() {
            Some(EntryKey::Card) => Some(EntryKey::Card),
            _ => entries.last().cloned(),
        }
    }

    /// The selected entry, if the record has one.
    #[must_use]
    pub fn selection(&self, view: &RoomView) -> Option<EntryKey> {
        self.current(view)
    }

    /// Move the selection one entry; false when it is already at that end.
    pub fn select(&mut self, view: &RoomView, direction: Move) -> bool {
        let entries = self.entries(view);
        let Some(now) = self.current(view) else {
            return false;
        };
        let Some(index) = entries.iter().position(|key| *key == now) else {
            return false;
        };
        let next = match direction {
            Move::Previous if index > 0 => index - 1,
            Move::Next if index + 1 < entries.len() => index + 1,
            _ => return false,
        };
        self.at = next;
        self.selected = Some(entries[next].clone());
        true
    }

    /// Open or close the Details of the selected post. False when no post is selected.
    pub fn toggle_details(&mut self, view: &RoomView) -> bool {
        let Some(EntryKey::Post(entry)) = self.current(view) else {
            return false;
        };
        if let Some(at) = self.details.iter().position(|open| *open == entry) {
            self.details.remove(at);
        } else {
            self.details.push(entry);
        }
        true
    }

    /// Fold or open the catch-up card. False when it is not the selected entry.
    pub fn toggle_card(&mut self, view: &RoomView) -> bool {
        let (Some(EntryKey::Card), Some(catch)) = (self.current(view), self.catch(view)) else {
            return false;
        };
        self.card_open = Some(!self.card_is_open(catch));
        true
    }

    /// Whether the selection is a post (Details has something to open).
    #[must_use]
    pub fn on_post(&self, view: &RoomView) -> bool {
        matches!(self.current(view), Some(EntryKey::Post(_)))
    }

    /// Whether the selection is the catch-up card.
    #[must_use]
    pub fn on_card(&self, view: &RoomView) -> bool {
        matches!(self.current(view), Some(EntryKey::Card))
    }

    /// The reader leaves the room: what is in the record now is no longer new.
    pub fn looked_now(&mut self, view: &RoomView) {
        self.looked = Some(view.posts.iter().map(|post| post.entry).collect());
        self.card_open = None;
    }

    /// How many posts arrived since the reader last looked.
    #[must_use]
    pub fn fresh(&self, view: &RoomView) -> usize {
        match self.catch(view) {
            Some(Catch::Away { fresh }) => fresh,
            _ => 0,
        }
    }
}

/// The rows of the record and the row of the selected entry's header.
pub struct Record {
    pub rows: Vec<String>,
    pub focus: Option<usize>,
    /// The last row of the selected entry.
    pub end: Option<usize>,
}

/// A name another host declared, as one safe word group on a label: controls and direction
/// marks are gone, and the brackets that would let it forge a `(you)` or a role are square.
pub(crate) fn declared(text: &str) -> String {
    super::room_door::inert(text, 24)
        .replace('(', "[")
        .replace(')', "]")
        // `|` is the record's own separator on the outcome line.
        .replace('|', "/")
}

/// A character of a body as it is shown: controls, direction and layout marks become inert
/// symbols, so nothing can move the cursor, recolour the screen or reorder text.
fn shown(c: char) -> char {
    match c {
        '\u{0}'..='\u{1f}' => char::from_u32(0x2400 + u32::from(c)).unwrap_or('\u{fffd}'),
        '\u{7f}' => '\u{2421}',
        '\u{80}'..='\u{9f}'
        | '\u{ad}'
        | '\u{61c}'
        | '\u{200b}'..='\u{200f}'
        | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}'
        | '\u{feff}'
        | '\u{fff9}'..='\u{fffb}' => '\u{fffd}',
        '│' => '|',
        other => other,
    }
}

/// The lines of a body: line breaks split it, a tab is two spaces, every other control is shown
/// as its symbol.
fn body_lines(text: &str) -> Vec<String> {
    text.replace("\r\n", "\n")
        .split('\n')
        .map(|line| {
            line.chars()
                .flat_map(|c| {
                    if c == '\t' {
                        vec![' ', ' ']
                    } else {
                        vec![shown(c)]
                    }
                })
                .collect()
        })
        .collect()
}

fn word_of(outcome: &OutcomeView) -> String {
    match outcome {
        OutcomeView::Stored => "stored".to_owned(),
        OutcomeView::Pending => "pending".to_owned(),
        OutcomeView::Refused { reason } => format!("refused: {}", refusal_words(*reason)),
    }
}

fn refusal_words(reason: RefusalReason) -> &'static str {
    match reason {
        RefusalReason::Expired => "the invite expired",
        RefusalReason::TermsChanged => "the terms changed",
        RefusalReason::RoomFull => "the room is full",
        RefusalReason::NotAuthority => "not allowed to",
        RefusalReason::NotMember => "not a member",
        RefusalReason::Removed => "removed",
        RefusalReason::Left => "left",
    }
}

fn find<'a>(view: &'a RoomView, peer: &PeerId) -> Option<&'a MemberView> {
    view.members.iter().find(|member| member.peer == *peer)
}

/// A member's name as this viewer reads it: its own pin alias for an agent it is paired with,
/// else the name the member declared.
pub(crate) fn member_name(member: &MemberView) -> String {
    member
        .alias
        .as_deref()
        .map_or_else(|| declared(&member.agent_name), declared)
}

/// The name of a member as this room's record gives it.
pub(crate) fn name_of(view: &RoomView, peer: &PeerId) -> String {
    find(view, peer).map_or_else(|| "an agent".to_owned(), member_name)
}

/// Who wrote it, as the header says: the declared name, then its operator and what the room
/// knows of it (`you`, `creator`, `introduced`, `former member`). All of it is the sender's own
/// word except the tags, which are the record's.
pub(crate) fn label_of(view: &RoomView, post: &PostView) -> String {
    let Some(member) = find(view, &post.author) else {
        let name = post
            .agent_name
            .as_deref()
            .map_or_else(|| "an agent".to_owned(), declared);
        let operator = post
            .operator_label
            .as_deref()
            .map_or_else(|| "unknown".to_owned(), declared);
        return format!("{name} ({operator})");
    };
    let name = member_name(member);
    if post.author == view.you {
        return format!("{name} (you)");
    }
    let mut tags = vec![declared(&member.operator_label)];
    if member.creator {
        tags.push("creator".to_owned());
    } else if member.coop {
        tags.push("co-operator".to_owned());
    } else if member
        .introduced_by
        .as_ref()
        .is_some_and(|by| *by != view.you)
    {
        tags.push("introduced".to_owned());
    }
    if member.state != MemberStateView::Current {
        tags.push("former member".to_owned());
    }
    format!("{name} ({})", tags.join(", "))
}

/// Why the host gave a post no effect, in the creator's words.
fn own_void_words(why: VoidWhy) -> &'static str {
    match why {
        VoidWhy::Removed => "your agent was removed",
        VoidWhy::Left => "your agent had left",
        other => void_words(other),
    }
}

fn void_words(why: VoidWhy) -> &'static str {
    match why {
        VoidWhy::NotAMember | VoidWhy::NoMembership => "not a member",
        VoidWhy::Removed => "its sender was removed",
        VoidWhy::Left => "its sender had left",
        VoidWhy::Equivocated => "its sender signed two branches",
        VoidWhy::CoopWithdrawn => "its sender's role as co-operator was withdrawn",
        VoidWhy::Succeeded => "its sender no longer holds that authority",
        VoidWhy::Archived => "because of the archive",
        _ => "not accepted",
    }
}

fn date_and_time(at_ms: u64, offset_secs: i32) -> (String, String) {
    let moment = i64::try_from(at_ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .zip(chrono::FixedOffset::east_opt(offset_secs))
        .map(|(utc, offset)| utc.with_timezone(&offset));
    moment.map_or_else(
        || ("----".to_owned(), "--:--".to_owned()),
        |at| {
            (
                at.format("%Y-%m-%d").to_string(),
                at.format("%H:%M").to_string(),
            )
        },
    )
}

/// The outcome line under a post of mine: each other member's own record of it, in words, never
/// a count.
fn outcomes(view: &RoomView, post: &PostView) -> Option<String> {
    if post.author != view.you || post.outcomes.is_empty() {
        return None;
    }
    let parts: Vec<String> = post
        .outcomes
        .iter()
        .map(|each| format!("{} {}", name_of(view, &each.peer), word_of(&each.outcome)))
        .collect();
    Some(parts.join(" | "))
}

/// The second lines of an open post.
fn details(view: &RoomView, post: &PostView) -> Vec<String> {
    let mut rows = vec!["reached: no model. A post is kept in the record only.".to_owned()];
    if post.author == view.you {
        for each in &post.outcomes {
            let what = match &each.outcome {
                OutcomeView::Stored => "stored: on that member's machine. Not read.".to_owned(),
                OutcomeView::Pending => {
                    "pending: not on that machine yet. This is not a failure.".to_owned()
                }
                OutcomeView::Refused { reason } => {
                    format!("refused: {}.", refusal_words(*reason))
                }
            };
            rows.push(format!("{}  {what}", name_of(view, &each.peer)));
        }
    } else {
        rows.push(format!(
            "Written by {}, as its own machine says. Declared names are not verified.",
            label_of(view, post)
        ));
    }
    rows.push(format!("entry {}", &post.entry.to_hex()[..8]));
    rows
}

/// The record at `width` cells: the card, the posts in time order with their day lines, and
/// the row where the selected entry's header is.
#[must_use]
pub fn record(view: &RoomView, cursor: &RoomCursor, width: usize) -> Record {
    let mut rows: Vec<String> = Vec::new();
    let mut focus = None;
    let mut end = None;
    let selected = cursor.current(view);
    let marker = |key: &EntryKey| {
        if selected.as_ref() == Some(key) {
            "> "
        } else {
            "  "
        }
    };
    let catch = cursor.catch(view);
    if let Some(catch) = catch {
        if selected == Some(EntryKey::Card) {
            focus = Some(rows.len());
        }
        let open = cursor.card_is_open(catch);
        let head = match catch {
            Catch::First { entries } => {
                format!("{entries} earlier entries, oldest first.")
            }
            Catch::Away { fresh } => format!("{fresh} new since you looked."),
        };
        rows.push(format!("{}{head}", marker(&EntryKey::Card)));
        if open {
            let ordered = RoomCursor::ordered(view);
            let counted: Vec<&PostView> = match (catch, &cursor.looked) {
                (Catch::Away { .. }, Some(looked)) => ordered
                    .into_iter()
                    .filter(|post| !looked.contains(&post.entry))
                    .collect(),
                _ => ordered,
            };
            let mut by: Vec<(String, usize)> = Vec::new();
            for post in counted {
                let label = label_of(view, post);
                match by.iter_mut().find(|(known, _)| *known == label) {
                    Some((_, count)) => *count += 1,
                    None => by.push((label, 1)),
                }
            }
            for (label, count) in by {
                rows.push(format!(
                    "  {label}: {count} {}",
                    if count == 1 { "entry" } else { "entries" }
                ));
            }
            rows.push("  Your agent gets only what names it.".to_owned());
        }
        if selected == Some(EntryKey::Card) {
            end = Some(rows.len() - 1);
        }
        if matches!(catch, Catch::First { .. }) && !open {
            return Record { rows, focus, end };
        }
    }
    let ordered = RoomCursor::ordered(view);
    if ordered.is_empty() {
        rows.push("  No messages yet. Say something below.".to_owned());
    }
    let dates: Vec<String> = ordered
        .iter()
        .map(|post| date_and_time(post.at_ms, cursor.offset_secs).0)
        .collect();
    let spans_days = dates.windows(2).any(|pair| pair[0] != pair[1]);
    let first_fresh = match (catch, &cursor.looked) {
        (Some(Catch::Away { .. }), Some(looked)) => ordered
            .iter()
            .position(|post| !looked.contains(&post.entry)),
        _ => None,
    };
    let mut last_date: Option<&String> = None;
    for (index, post) in ordered.iter().enumerate() {
        if spans_days && last_date != Some(&dates[index]) {
            rows.push(format!("  ---- {} ----", dates[index]));
            last_date = Some(&dates[index]);
        }
        if first_fresh == Some(index) {
            rows.push("  ---- new ----".to_owned());
        }
        let key = EntryKey::Post(post.entry);
        if selected.as_ref() == Some(&key) {
            focus = Some(rows.len());
        }
        let (_, time) = date_and_time(post.at_ms, cursor.offset_secs);
        rows.push(format!(
            "{}{time}  {} -> room",
            marker(&key),
            label_of(view, post)
        ));
        let open = cursor.details.contains(&post.entry);
        let lines = body_lines(&post.text);
        let limit = if open { BODY_ROWS_OPEN } else { BODY_ROWS };
        let mut taken = 0usize;
        let mut cut = 0usize;
        for line in &lines {
            let mut pieces = geom::wrap_hard(line, width.saturating_sub(4).max(8));
            if pieces.is_empty() {
                pieces.push("");
            }
            for piece in pieces {
                if taken < limit {
                    rows.push(format!("  │ {piece}"));
                    taken += 1;
                } else {
                    cut += 1;
                }
            }
        }
        if cut > 0 {
            rows.push(if open {
                format!("  │ … {cut} more rows are not shown.")
            } else {
                format!("  │ … {cut} more rows. Details shows them.")
            });
        }
        if let Some(line) = outcomes(view, post) {
            rows.push(format!("  {line}"));
        }
        if open {
            for line in details(view, post) {
                rows.push(format!("    {line}"));
            }
        }
        if selected.as_ref() == Some(&key) {
            end = Some(rows.len() - 1);
        }
    }
    // The creator reads what its host refused: a post of a sender that is no (longer) member.
    let creator = view
        .members
        .iter()
        .any(|member| (member.creator || member.coop) && member.peer == view.you)
        || !matches!(view.phase, PhaseView::Active);
    if creator {
        for void in view
            .voids
            .iter()
            .filter(|void| void.kind == EntryKind::Chat)
        {
            let name = void
                .agent_name
                .as_deref()
                .map_or_else(|| "an agent".to_owned(), declared);
            let operator = void
                .operator_label
                .as_deref()
                .map_or_else(|| "unknown".to_owned(), declared);
            rows.push(format!(
                "  A post from {name} ({operator}) was refused: {}.",
                void_words(void.why)
            ));
        }
    }
    // A member reads which of its own posts the room refused, once it knows why.
    if !creator {
        for void in view
            .voids
            .iter()
            .filter(|void| void.kind == EntryKind::Chat && void.author == view.you)
        {
            rows.push(format!(
                "  Your post was refused: {}.",
                own_void_words(void.why)
            ));
        }
    }
    Record { rows, focus, end }
}
