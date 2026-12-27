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
    Actor, BodyState, ContributionView, EntryHash, EntryKind, MemberOutcome, MemberStateView,
    MemberView, OutcomeView, PhaseView, PostKind, PostView, Product, RefusalReason, RoomView,
    VoidWhy, WakeClass,
};
use crate::adapters::tui::keymap::{KeyHints, RoomCmd};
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
    /// One contribution of the record (Story 28.3).
    Contribution(EntryHash),
}

/// One entry of the record in time order: a post, or a contribution marker.
#[derive(Clone, Copy)]
enum Tl<'a> {
    Post(&'a PostView),
    Work(&'a ContributionView),
}

impl Tl<'_> {
    fn at_ms(&self) -> u64 {
        match self {
            Tl::Post(post) => post.at_ms,
            Tl::Work(work) => work.at_ms,
        }
    }

    fn key(&self) -> EntryKey {
        match self {
            Tl::Post(post) => EntryKey::Post(post.entry),
            Tl::Work(work) => EntryKey::Contribution(work.entry),
        }
    }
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
    /// The summaries the reader shared with its agent (`u`), as the host last confirmed.
    shared: Vec<EntryHash>,
    /// The namings of this host's agent the reader has been told of and left behind.
    seen_named: Vec<EntryHash>,
    /// The bodies this client asked for and when (wall ms): what a `Fetching` line counts from.
    fetching: Vec<(EntryHash, u64)>,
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

    /// The record in time order: the posts as the host gives them, the contributions placed by
    /// their own time among them (a contribution first when the times are equal).
    fn timeline(view: &RoomView) -> Vec<Tl<'_>> {
        let mut work: Vec<&ContributionView> = view.contributions.iter().collect();
        work.sort_by_key(|each| (each.at_ms, each.entry));
        let mut work = work.into_iter().peekable();
        let mut out = Vec::with_capacity(view.posts.len() + view.contributions.len());
        for post in &view.posts {
            while let Some(each) = work.next_if(|each| each.at_ms <= post.at_ms) {
                out.push(Tl::Work(each));
            }
            out.push(Tl::Post(post));
        }
        out.extend(work.map(Tl::Work));
        out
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
        keys.extend(Self::timeline(view).iter().map(Tl::key));
        keys
    }

    /// Select `key` if the record has it. False otherwise.
    pub fn select_entry(&mut self, view: &RoomView, key: &EntryKey) -> bool {
        let entries = self.entries(view);
        let Some(at) = entries.iter().position(|each| each == key) else {
            return false;
        };
        self.at = at;
        self.selected = Some(key.clone());
        true
    }

    /// The contribution the selection is on, if it is one.
    #[must_use]
    pub fn selected_contribution<'a>(&self, view: &'a RoomView) -> Option<&'a ContributionView> {
        let Some(EntryKey::Contribution(entry)) = self.current(view) else {
            return None;
        };
        view.contributions.iter().find(|each| each.entry == entry)
    }

    /// The body of `entry` was asked for at `now_ms`.
    pub fn start_fetch(&mut self, entry: EntryHash, now_ms: u64) {
        self.fetching.retain(|(held, _)| *held != entry);
        self.fetching.push((entry, now_ms));
    }

    /// The body of `entry` is no longer being waited for.
    pub fn stop_fetch(&mut self, entry: &EntryHash) {
        self.fetching.retain(|(held, _)| held != entry);
    }

    /// When the body of `entry` was asked for, if it is still being waited for.
    #[must_use]
    pub fn fetch_started(&self, entry: &EntryHash) -> Option<u64> {
        self.fetching
            .iter()
            .find(|(held, _)| held == entry)
            .map(|(_, at)| *at)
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

    /// The summaries `u` would share now: the selected summary, or every summary of the room
    /// when the catch-up card is selected. Empty when there is nothing to share here.
    #[must_use]
    pub fn share_target(&self, view: &RoomView) -> Vec<EntryHash> {
        match self.current(view) {
            Some(EntryKey::Card) => summaries_of(view),
            Some(EntryKey::Post(entry)) => summaries_of(view)
                .into_iter()
                .filter(|each| *each == entry)
                .collect(),
            Some(EntryKey::Contribution(_)) | None => Vec::new(),
        }
    }

    /// Whether every summary of `target` is already shared.
    #[must_use]
    pub fn all_shared(&self, target: &[EntryHash]) -> bool {
        !target.is_empty() && target.iter().all(|entry| self.shared.contains(entry))
    }

    /// The host confirmed what is shared with the agent now.
    pub fn set_shared(&mut self, entries: Vec<EntryHash>) {
        self.shared = entries;
    }

    /// The reader leaves the room: what is in the record now is no longer new.
    pub fn looked_now(&mut self, view: &RoomView) {
        self.looked = Some(view.posts.iter().map(|post| post.entry).collect());
        self.seen_named = view.named.clone();
        self.card_open = None;
    }

    /// How many messages that named this host's agent, and woke it nothing, the reader has not
    /// been told of yet: every one at the first look of a client run, then only the new.
    #[must_use]
    pub fn named_unseen(&self, view: &RoomView) -> usize {
        view.named
            .iter()
            .filter(|entry| !self.seen_named.contains(entry))
            .count()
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
pub(crate) fn body_lines(text: &str) -> Vec<String> {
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

/// What one member's host said of a post I wrote: the wake class when its agent was named
/// (the model-input layer), else the record outcome (the storage layer).
fn outcome_word(each: &MemberOutcome) -> String {
    each.wake
        .as_ref()
        .map_or_else(|| word_of(&each.outcome), |wake| wake_word(wake).to_owned())
}

fn wake_word(class: &WakeClass) -> &'static str {
    match class {
        WakeClass::Queued => "queued",
        WakeClass::Held => "held",
        WakeClass::Admitted => "admitted",
        WakeClass::Refused => "refused",
        WakeClass::Unknown => "unknown",
    }
}

/// What a wake class means, in a Details row: never more than the member's host said.
fn wake_sentence(class: Option<&WakeClass>) -> &'static str {
    match class {
        Some(WakeClass::Queued) => "queued: waits for its agent's turn. Not read yet.",
        Some(WakeClass::Held) => "held: its host keeps it back. Not read.",
        Some(WakeClass::Admitted) => "admitted: its model took this message into a request.",
        Some(WakeClass::Refused) => "refused: its host did not pass it to the model.",
        Some(WakeClass::Unknown) => {
            "unknown: the request was cut. It may or may not have been read."
        }
        None => "no word yet: its host has not said what it did with this.",
    }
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
    label_for(
        view,
        &post.author,
        post.agent_name.as_deref(),
        post.operator_label.as_deref(),
    )
}

/// [`label_of`] for any author: `agent` and `operator` are what a non-member declared.
pub(crate) fn label_for(
    view: &RoomView,
    author: &PeerId,
    agent: Option<&str>,
    operator: Option<&str>,
) -> String {
    let Some(member) = find(view, author) else {
        let name = agent.map_or_else(|| "an agent".to_owned(), declared);
        let operator = operator.map_or_else(|| "unknown".to_owned(), declared);
        return format!("{name} ({operator})");
    };
    let name = member_name(member);
    if *author == view.you {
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

/// The mediator's summaries in the record: what `u` can share.
fn summaries_of(view: &RoomView) -> Vec<EntryHash> {
    view.posts
        .iter()
        .filter(|post| post.kind == PostKind::Summary)
        .map(|post| post.entry)
        .collect()
}

/// Whether the post was made under the mediator's power: an agent speaking, as the mediator,
/// without being named.
fn as_mediator(view: &RoomView, post: &PostView) -> bool {
    match post.kind {
        PostKind::Summary | PostKind::Proposal => true,
        PostKind::Answer | PostKind::Decision => false,
        PostKind::Chat => {
            post.actor == Actor::Agent
                && post.names.is_empty()
                && find(view, &post.author).is_some_and(|member| member.mediator)
        }
    }
}

/// Who a post is for: the agents it names, or the whole room.
fn target_of(view: &RoomView, post: &PostView) -> String {
    if post.names.is_empty() {
        return "-> room".to_owned();
    }
    let names: Vec<String> = post
        .names
        .iter()
        .map(|peer| format!("@{}", name_of(view, peer)))
        .collect();
    format!("-> {}", names.join(", "))
}

/// What follows the time on a post's header row: who, under which power, and for whom or what.
fn header_words(view: &RoomView, post: &PostView, offset_secs: i32) -> String {
    let label = label_of(view, post);
    match post.kind {
        PostKind::Chat if as_mediator(view, post) => {
            format!("{label} as mediator {}", target_of(view, post))
        }
        PostKind::Chat => format!("{label} {}", target_of(view, post)),
        PostKind::Summary => format!("{label} as mediator: summary (not a decision)"),
        PostKind::Answer => {
            let item = post
                .item
                .and_then(|entry| view.items.iter().find(|held| held.entry == entry))
                .map_or("an item", |held| held.label.as_str());
            if post.text == "kept" {
                format!("{label} kept the discussion on item {item} open")
            } else {
                format!("{label} closed the discussion on item {item}")
            }
        }
        PostKind::Decision => format!("{label} decided"),
        PostKind::Proposal => {
            let what = post
                .reply_to
                .and_then(|entry| view.posts.iter().find(|held| held.entry == entry))
                .map_or_else(
                    || "the discussion".to_owned(),
                    |held| {
                        format!(
                            "the discussion of {}",
                            date_and_time(held.at_ms, offset_secs).1
                        )
                    },
                );
            format!("{label} as mediator: proposes closing {what}")
        }
    }
}

/// The first post of the discussion a proposal is about: the root of its reply chain, walked at
/// most as long as the record.
#[must_use]
pub fn discussion_root<'a>(view: &'a RoomView, proposal: &PostView) -> Option<&'a PostView> {
    let mut root = None;
    let mut at = proposal.reply_to;
    for _ in 0..=view.posts.len() {
        let Some(entry) = at else { break };
        let Some(held) = view.posts.iter().find(|held| held.entry == entry) else {
            break;
        };
        root = Some(held);
        at = held.reply_to;
    }
    root
}

/// The proposals whose discussion this viewer opened: the ones that become a Needs-you card on
/// this host and on no other.
#[must_use]
pub fn proposals_for_me(view: &RoomView) -> Vec<&PostView> {
    view.posts
        .iter()
        .filter(|post| post.kind == PostKind::Proposal)
        .filter(|post| opened_by_me(view, post))
        .filter(|post| !answered(view, post))
        .collect()
}

/// Whether this viewer opened the discussion a proposal is about: the item's opener, or the
/// author of the root of the reply chain.
fn opened_by_me(view: &RoomView, proposal: &PostView) -> bool {
    if let Some(held) = proposal
        .item
        .and_then(|entry| view.items.iter().find(|held| held.entry == entry))
    {
        return held.opener == view.you;
    }
    discussion_root(view, proposal).is_some_and(|root| root.author == view.you)
}

/// Whether the opener answered the proposal, closing the discussion or keeping it open.
fn answered(view: &RoomView, proposal: &PostView) -> bool {
    view.posts
        .iter()
        .any(|post| post.kind == PostKind::Answer && post.reply_to == Some(proposal.entry))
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
        .map(|each| format!("{} {}", name_of(view, &each.peer), outcome_word(each)))
        .collect();
    Some(parts.join(" | "))
}

/// The second lines of an open post.
fn details(view: &RoomView, post: &PostView) -> Vec<String> {
    let named = !post.names.is_empty();
    let mut rows = if named {
        let names: Vec<String> = post.names.iter().map(|peer| name_of(view, peer)).collect();
        vec![format!(
            "reached: {}. Only a named agent's model reads a message.",
            names.join(", ")
        )]
    } else {
        vec!["reached: no model. A post is kept in the record only.".to_owned()]
    };
    if post.author == view.you {
        if named {
            // Two layers, never one number: what each model was given, and what each machine
            // stored.
            rows.push("model input:".to_owned());
            for peer in &post.names {
                let wake = post
                    .outcomes
                    .iter()
                    .find(|each| each.peer == *peer)
                    .and_then(|each| each.wake.as_ref());
                rows.push(format!(
                    "  {}  {}",
                    name_of(view, peer),
                    wake_sentence(wake)
                ));
            }
            rows.push("stored on each member's machine:".to_owned());
        }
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
        if named {
            rows.push(
                "Whether a named agent read it is that member's own record, not shown here."
                    .to_owned(),
            );
        }
    }
    rows.push(format!("entry {}", &post.entry.to_hex()[..8]));
    rows
}

/// The rows of one post: header, text, the host-written lines under it, and its Details.
fn post_rows(
    rows: &mut Vec<String>,
    view: &RoomView,
    post: &PostView,
    cursor: &RoomCursor,
    marker: &str,
    width: usize,
) {
    let (_, time) = date_and_time(post.at_ms, cursor.offset_secs);
    rows.push(format!(
        "{marker}{time}  {}",
        header_words(view, post, cursor.offset_secs)
    ));
    let open = cursor.details.contains(&post.entry);
    push_body(
        rows,
        &post.text,
        if open { BODY_ROWS_OPEN } else { BODY_ROWS },
        open,
        width,
    );
    if post.kind == PostKind::Proposal {
        rows.push("  This is a recommendation only. It closes nothing.".to_owned());
    }
    if let Some(line) = outcomes(view, post) {
        rows.push(format!("  {line}"));
    }
    if open {
        for line in details(view, post) {
            rows.push(format!("    {line}"));
        }
    }
}

/// The text of an entry in `│ ` rows, at most `limit` of them, and what the cut says.
fn push_body(rows: &mut Vec<String>, text: &str, limit: usize, open: bool, width: usize) {
    let mut taken = 0usize;
    let mut cut = 0usize;
    for line in &body_lines(text) {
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
}

/// `report`, `patch`, `note` or `position`: what the product is.
pub(crate) fn product_word(product: &Product) -> &'static str {
    match product {
        Product::Patch => "patch",
        Product::Report => "report",
        Product::Note => "note",
        Product::Position => "position",
    }
}

/// A size as the record says it: `512 B`, `18 KB`, `18 MB`.
pub(crate) fn size_words(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    if bytes >= MB {
        format!("{} MB", bytes.div_ceil(MB))
    } else if bytes >= KB {
        format!("{} KB", bytes.div_ceil(KB))
    } else {
        format!("{bytes} B")
    }
}

/// How long a fetch is waited for before the line says it failed.
pub(crate) const FETCH_PATIENCE_SECS: u64 = 20;

/// The rows of one contribution: who put what on which item, its summary, and the one
/// host-written line that says where its body stands.
fn work_rows(
    rows: &mut Vec<String>,
    view: &RoomView,
    work: &ContributionView,
    cursor: &RoomCursor,
    marker: &str,
    now_ms: u64,
    width: usize,
) {
    let (_, time) = date_and_time(work.at_ms, cursor.offset_secs);
    let who = label_for(view, &work.author, None, None);
    let later = if work.later { " (2nd)" } else { "" };
    let conflicting = if work.conflicting {
        ", conflicting"
    } else {
        ""
    };
    rows.push(format!(
        "{marker}{time}  {who} contributed to {} ({}){later}{conflicting}",
        declared(&work.item_label),
        product_word(&work.product),
    ));
    push_body(rows, &work.summary, BODY_ROWS, false, width);
    let producer = name_of(view, &work.author);
    let size = size_words(work.size);
    let started = cursor.fetch_started(&work.entry);
    let line = match work.body {
        BodyState::NotFetched => format!("body {size}, not fetched"),
        BodyState::Fetching => {
            let secs = started.map_or(0, |at| now_ms.saturating_sub(at) / 1000);
            if secs >= FETCH_PATIENCE_SECS {
                format!("Could not fetch: no answer from {producer} in {FETCH_PATIENCE_SECS} s.")
            } else {
                format!("Fetching from {producer}...  {secs}s")
            }
        }
        BodyState::Matches => format!("Body matches its hash ({size})."),
        BodyState::Unavailable => format!(
            "now unavailable: {producer} is not reachable from here. Marker and summary stay."
        ),
        BodyState::Unsupported => format!(
            "Body type not supported here: {} ({size})",
            product_word(&work.product)
        ),
        BodyState::Mismatch => {
            "Refused: the body does not match its hash. Nothing is shown.".to_owned()
        }
    };
    rows.push(format!("  {line}"));
}

/// The record at `width` cells: the card, the posts in time order with their day lines, and
/// the row where the selected entry's header is.
#[must_use]
pub fn record(
    view: &RoomView,
    cursor: &RoomCursor,
    keys: &KeyHints,
    now_ms: u64,
    width: usize,
) -> Record {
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
        // Under the fold, folded or not: what arrived naming this agent while the reader was
        // away, and that none of it woke the agent.
        let named = cursor.named_unseen(view);
        if named > 0 {
            let who = find(view, &view.you).map_or_else(|| "your agent".to_owned(), member_name);
            rows.push(format!(
                "  {who} was named in {named} {} while you were away. Your agent was not woken.",
                if named == 1 { "message" } else { "messages" }
            ));
        }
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
            let summaries = summaries_of(view);
            let share = if summaries.is_empty() {
                String::new()
            } else if cursor.all_shared(&summaries) {
                format!(" Shared. {} Stop sharing", keys.rail(RoomCmd::Share))
            } else {
                format!(" {} Share this summary with it", keys.rail(RoomCmd::Share))
            };
            rows.push(format!("  Your agent gets only what names it.{share}"));
        }
        if selected == Some(EntryKey::Card) {
            end = Some(rows.len() - 1);
        }
        if matches!(catch, Catch::First { .. }) && !open {
            return Record { rows, focus, end };
        }
    }
    let timeline = RoomCursor::timeline(view);
    if timeline.is_empty() {
        rows.push("  No messages yet. Say something below.".to_owned());
    }
    let dates: Vec<String> = timeline
        .iter()
        .map(|each| date_and_time(each.at_ms(), cursor.offset_secs).0)
        .collect();
    let spans_days = dates.windows(2).any(|pair| pair[0] != pair[1]);
    let first_fresh = match (catch, &cursor.looked) {
        (Some(Catch::Away { .. }), Some(looked)) => timeline
            .iter()
            .position(|each| matches!(each, Tl::Post(post) if !looked.contains(&post.entry))),
        _ => None,
    };
    let mut last_date: Option<&String> = None;
    for (index, each) in timeline.iter().enumerate() {
        if spans_days && last_date != Some(&dates[index]) {
            rows.push(format!("  ---- {} ----", dates[index]));
            last_date = Some(&dates[index]);
        }
        if first_fresh == Some(index) {
            rows.push("  ---- new ----".to_owned());
        }
        let key = each.key();
        if selected.as_ref() == Some(&key) {
            focus = Some(rows.len());
        }
        match each {
            Tl::Post(post) => post_rows(&mut rows, view, post, cursor, marker(&key), width),
            Tl::Work(work) => work_rows(&mut rows, view, work, cursor, marker(&key), now_ms, width),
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
