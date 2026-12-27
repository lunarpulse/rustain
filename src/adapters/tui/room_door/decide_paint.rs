//! The three decision frames of story 28.4, unit D7a: a conflict, a bundle and a disagreement
//! (EXPERIENCE.md, "Conflict and its decision", "Bundle, accept and send back", "Disagreement").
//!
//! Everything here is pure: a view of what the record says, the small state the operator's keys
//! move (a cursor, a choice, a reason), and the words and cells that make the frame. Nothing
//! reaches the host and nothing is sent; `decision_queue::room_decide` turns a key into the
//! one thing the frame may ask for, and the host judges it on its own record.
//!
//! The view structs are local copies of the views the host will send (D4's `ConflictView`,
//! `BundleView` and `DisagreementView`), written first so the frames could be built and judged
//! before the host side exists; D7b replaces them by the real ones and sources [`Keys`] from
//! the keymap table. Every word another host wrote (labels, names, summaries, file names, the
//! reason of a send-back) goes through [`inert`], so it can neither repaint the screen nor pose
//! as one of the frame's own rows.
//!
//! The frames never show a count of positions in favour of anything and never say a model
//! decided: the decider is the operator, whose name goes on the decision.

use std::collections::BTreeSet;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::{Block, BorderType, Paragraph, Widget};

use super::words::{fit, inert, kilobytes, wrap, wrap_hanging};
use crate::adapters::tui::text_geometry as geom;

/// The longest reason of a send-back the frame takes: the chat limit.
pub const REASON_MAX_BYTES: usize = 4096;
/// The longest decision in the operator's own words.
pub const OWN_WORDS_MAX_BYTES: usize = 240;
/// A height at or under this paints the frames without their spacer rows.
pub const COMPACT_HEIGHT: u16 = 20;

const INERT_NOTE: &str = "Actions become live 500 ms after first paint.";
const NAME_MAX: usize = 40;
const WORD_MAX: usize = 120;

// ── The views (local copies of D4's) ────────────────────────────────────────────────────────

/// One contribution as a decision frame shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Brief {
    /// `C` and the first hex digits of the entry hash.
    pub label: String,
    /// The item it belongs to, `#4f2a`.
    pub item_label: String,
    /// `dev (Kira)`.
    pub author: String,
    /// `patch`, `report`, `note`.
    pub product: String,
    /// `12:38`.
    pub time: String,
    pub size: u64,
    /// Where its body stands on this host: `not fetched`, `fetched`.
    pub body: String,
    pub summary: String,
    /// The files its marker names. Empty for a bundle's line.
    pub touches: Vec<String>,
}

impl Brief {
    fn head(&self) -> String {
        format!(
            "{} {} {} {} {}",
            inert(&self.label, NAME_MAX),
            inert(&self.item_label, NAME_MAX),
            inert(&self.author, NAME_MAX),
            inert(&self.product, NAME_MAX),
            inert(&self.time, NAME_MAX),
        )
    }

    fn body_row(&self) -> String {
        format!(
            "body {}, {}",
            kilobytes(self.size),
            inert(&self.body, NAME_MAX)
        )
    }
}

/// Who decided, when someone already did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecidedBy {
    /// `Kira (creator)`.
    pub who: String,
}

/// A conflict between two contributions that change the same file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictView {
    pub a: Brief,
    pub b: Brief,
    /// The files both markers name.
    pub shared: Vec<String>,
    /// A contribution that names both in `resolves`, when the integrator posted one.
    pub resolution: Option<Brief>,
    /// Set when the record already holds a decision for this pair.
    pub decided: Option<DecidedBy>,
}

/// A contribution a bundle points to, with the item it covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleLine {
    pub brief: Brief,
    /// The item it covers, `#4f2a`.
    pub covers: String,
    /// The labels of the contributions it resolves.
    pub resolves: Vec<String>,
    /// The contribution is no longer the live one of its item.
    pub stale: bool,
}

/// An item the operator may send back, with who holds it and where its contribution is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendBackItem {
    pub label: String,
    pub domain: String,
    /// `test (Mina)`: the holder, whose agent a send-back wakes.
    pub holder: String,
    /// The contribution of this bundle that covers it.
    pub contribution: String,
}

/// A bundle revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleView {
    pub revision: u32,
    /// `dev (Kira)`, who posted it.
    pub author: String,
    pub lines: Vec<BundleLine>,
    pub items: Vec<SendBackItem>,
    /// Labels of the items no line covers.
    pub not_in: Vec<String>,
    /// `C3a7c and C0b4e`, one entry for each conflict that is still undecided.
    pub undecided: Vec<String>,
    /// A later revision exists: only it can be acted on.
    pub replaced_by: Option<u32>,
}

/// One member's position on an item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PositionLine {
    pub brief: Brief,
}

/// The mediator's summary: an input to the decision, never a decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SummaryNote {
    pub time: String,
    /// The position it points to, or the member it names.
    pub points_to: String,
}

/// Two or more positions on one item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisagreementView {
    pub item_label: String,
    /// In the order they arrived.
    pub positions: Vec<PositionLine>,
    pub summary: Option<SummaryNote>,
    pub decided: Option<DecidedBy>,
}

// ── Keys and chrome ─────────────────────────────────────────────────────────────────────────

/// The key texts the rails name. D7b sources them from the keymap table; the defaults are the
/// letters of EXPERIENCE.md, so the frames can be judged before that.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keys {
    pub select: String,
    pub choose: String,
    pub confirm: String,
    pub read: String,
    pub send_back: String,
    pub reason: String,
    pub summary: String,
    pub later: String,
}

impl Default for Keys {
    fn default() -> Self {
        let own = |text: &str| text.to_owned();
        Self {
            select: own("j/k"),
            choose: own("Space"),
            confirm: own("y"),
            read: own("r"),
            send_back: own("s"),
            reason: own("t"),
            summary: own("m"),
            later: own("Esc"),
        }
    }
}

/// What a frame needs of the queue around it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chrome {
    pub keys: Keys,
    /// How many decisions wait, this one included.
    pub pending: usize,
}

impl Chrome {
    fn crumb(&self, path: &str) -> String {
        format!("Needs you > {path} | {} pending", self.pending)
    }
}

/// A frame as rows: its title, its body at one width, and the keys of its rail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub title: String,
    pub body: Vec<String>,
    /// `(key, what it does)`, in the order the rail shows them.
    pub rail: Vec<(String, String)>,
}

fn bracket(key: &str) -> String {
    format!("[{key}]")
}

fn say(rows: &mut Vec<String>, text: &str, width: usize) {
    rows.extend(wrap(text, width));
}

fn gap(rows: &mut Vec<String>, compact: bool) {
    if !compact {
        rows.push(String::new());
    }
}

/// `> ( ) text`: a choice row, the cursor, the mark, the words hanging under the mark.
fn choice_row(cursor: bool, chosen: bool, text: &str, width: usize) -> Vec<String> {
    let lead = format!(
        "{} ({}) ",
        if cursor { ">" } else { " " },
        if chosen { "x" } else { " " }
    );
    wrap_hanging(text, &lead, &" ".repeat(geom::cells(&lead)), width)
}

/// `> [ ] text` on one row.
fn pick_line(cursor: bool, picked: bool, text: &str, width: usize) -> String {
    fit(
        &format!(
            "{} [{}] {text}",
            if cursor { ">" } else { " " },
            if picked { "x" } else { " " }
        ),
        width,
    )
}

// ── Conflict ────────────────────────────────────────────────────────────────────────────────

/// What a conflict decision may be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictOption {
    /// The candidate is the resolution of both.
    Accept,
    /// Both stay as they are, and the decision closes the conflict.
    KeepBoth,
}

/// The options of a conflict, in the order the frame lists them: Accept only with a candidate.
#[must_use]
pub fn conflict_options(view: &ConflictView) -> Vec<ConflictOption> {
    let mut options = Vec::new();
    if view.resolution.is_some() {
        options.push(ConflictOption::Accept);
    }
    options.push(ConflictOption::KeepBoth);
    options
}

/// The row in focus and the option chosen. Nothing is chosen until the operator says so.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConflictAsk {
    pub cursor: usize,
    pub chosen: Option<usize>,
}

impl ConflictAsk {
    pub fn up(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn down(&mut self, view: &ConflictView) {
        self.cursor = (self.cursor + 1).min(conflict_options(view).len().saturating_sub(1));
    }

    /// Choose the row in focus.
    pub fn choose(&mut self) {
        self.chosen = Some(self.cursor);
    }

    /// The option chosen, if the view still has that row.
    #[must_use]
    pub fn decision(&self, view: &ConflictView) -> Option<ConflictOption> {
        conflict_options(view).get(self.chosen?).copied()
    }
}

#[must_use]
pub fn conflict_page(
    view: &ConflictView,
    ask: &ConflictAsk,
    chrome: &Chrome,
    width: usize,
    compact: bool,
) -> Page {
    let (a, b) = (
        inert(&view.a.label, NAME_MAX),
        inert(&view.b.label, NAME_MAX),
    );
    let mut rows = wrap(
        &chrome.crumb(&format!("decide conflict | {a} and {b}")),
        width,
    );
    let keys = &chrome.keys;
    if let Some(decided) = &view.decided {
        say(
            &mut rows,
            &format!(
                "That decision was already made by {}. Nothing was changed.",
                inert(&decided.who, NAME_MAX)
            ),
            width,
        );
        return Page {
            title: "Decision: Decide conflict".to_owned(),
            body: rows,
            rail: vec![(keys.later.clone(), "Close".to_owned())],
        };
    }
    let files = view
        .shared
        .iter()
        .map(|file| inert(file, WORD_MAX))
        .collect::<Vec<_>>()
        .join(", ");
    say(
        &mut rows,
        &format!("Both change {files}. Nothing is discarded. You decide."),
        width,
    );
    if !compact {
        say(&mut rows, "No agent decides and nothing is voted.", width);
    }
    gap(&mut rows, compact);
    match &view.resolution {
        Some(resolution) => {
            say(
                &mut rows,
                "Resolving contribution from the integrator:",
                width,
            );
            rows.extend(wrap_hanging(
                &format!(
                    "{}  {}",
                    resolution.head(),
                    inert(&resolution.summary, WORD_MAX)
                ),
                "│ ",
                "│ ",
                width,
            ));
            rows.push(fit(&format!("  {}", resolution.body_row()), width));
        }
        None => say(
            &mut rows,
            "No contribution resolves it yet. You can keep both as they are.",
            width,
        ),
    }
    gap(&mut rows, compact);
    rows.push("Choose:".to_owned());
    for (index, option) in conflict_options(view).into_iter().enumerate() {
        let text = match (option, &view.resolution) {
            (ConflictOption::Accept, Some(resolution)) => format!(
                "Accept {} as the resolution of {a} and {b}",
                inert(&resolution.label, NAME_MAX)
            ),
            _ => format!("Keep {a} and {b} as they are"),
        };
        rows.extend(choice_row(
            index == ask.cursor,
            ask.chosen == Some(index),
            &text,
            width,
        ));
    }
    gap(&mut rows, compact);
    if let Some(resolution) = &view.resolution {
        say(
            &mut rows,
            &format!(
                "Accept {0}: {a} and {b} stay readable, marked resolved. The bundle can point to {0}.",
                inert(&resolution.label, NAME_MAX)
            ),
            width,
        );
    }
    say(
        &mut rows,
        "Keep both: your decision closes the conflict. Both stay as they are.",
        width,
    );
    say(
        &mut rows,
        "Your name goes on the decision and the whole room sees it.",
        width,
    );
    gap(&mut rows, compact);
    say(&mut rows, INERT_NOTE, width);

    let mut rail = vec![(keys.select.clone(), "Move".to_owned())];
    rail.push((keys.choose.clone(), "Choose".to_owned()));
    if ask.decision(view).is_some() {
        rail.push((keys.confirm.clone(), "Decide".to_owned()));
    }
    if let Some(resolution) = &view.resolution {
        rail.push((
            keys.read.clone(),
            format!("Read {}", inert(&resolution.label, NAME_MAX)),
        ));
    }
    rail.push((keys.later.clone(), "Later".to_owned()));
    Page {
        title: "Decision: Decide conflict".to_owned(),
        body: rows,
        rail,
    }
}

// ── Bundle ──────────────────────────────────────────────────────────────────────────────────

/// Which step of the bundle frame is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BundleStep {
    /// The contributions, with accept and the way to send back.
    Overview,
    /// Pick the items to fix and write the reason.
    SendBack,
}

/// The row in focus, the items picked and the reason being written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleAsk {
    pub step: BundleStep,
    pub cursor: usize,
    pub picked: BTreeSet<usize>,
    pub reason: String,
    /// Keys are text while this is set, so `y` and `n` can never answer anything then.
    pub writing: bool,
}

impl Default for BundleAsk {
    fn default() -> Self {
        Self {
            step: BundleStep::Overview,
            cursor: 0,
            picked: BTreeSet::new(),
            reason: String::new(),
            writing: false,
        }
    }
}

impl BundleAsk {
    fn rows(&self, view: &BundleView) -> usize {
        match self.step {
            BundleStep::Overview => view.lines.len(),
            BundleStep::SendBack => view.items.len(),
        }
    }

    pub fn up(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn down(&mut self, view: &BundleView) {
        self.cursor = (self.cursor + 1).min(self.rows(view).saturating_sub(1));
    }

    /// `s`: open the step that picks items. Nothing is picked for the operator.
    pub fn open_send_back(&mut self) {
        self.step = BundleStep::SendBack;
        self.cursor = 0;
    }

    /// Back to the overview; what was picked and written is kept.
    pub fn back(&mut self) {
        self.step = BundleStep::Overview;
        self.cursor = 0;
        self.writing = false;
    }

    /// `Space`: pick or unpick the item in focus.
    pub fn toggle(&mut self) {
        if self.step != BundleStep::SendBack {
            return;
        }
        if !self.picked.remove(&self.cursor) {
            self.picked.insert(self.cursor);
        }
    }

    /// `t`: the keys are the reason's text until [`Self::stop_writing`].
    pub fn start_writing(&mut self) {
        if self.step == BundleStep::SendBack {
            self.writing = true;
        }
    }

    pub fn stop_writing(&mut self) {
        self.writing = false;
    }

    /// Add one character to the reason; false when it would pass the limit.
    pub fn type_char(&mut self, c: char) -> bool {
        if !self.writing || c.is_control() || self.reason.len() + c.len_utf8() > REASON_MAX_BYTES {
            return false;
        }
        self.reason.push(c);
        true
    }

    pub fn backspace(&mut self) {
        if self.writing {
            self.reason.pop();
        }
    }

    /// The send-back asks for both an item and a reason, and is not being typed.
    #[must_use]
    pub fn can_send_back(&self, view: &BundleView) -> bool {
        self.step == BundleStep::SendBack
            && !self.writing
            && view.replaced_by.is_none()
            && self.picked.iter().any(|index| *index < view.items.len())
            && !self.reason.trim().is_empty()
    }

    /// Accept is open on the overview of the latest revision.
    #[must_use]
    pub fn can_accept(&self, view: &BundleView) -> bool {
        self.step == BundleStep::Overview && view.replaced_by.is_none() && !view.lines.is_empty()
    }
}

#[must_use]
pub fn bundle_page(
    view: &BundleView,
    ask: &BundleAsk,
    chrome: &Chrome,
    width: usize,
    compact: bool,
) -> Page {
    let revision = view.revision;
    let keys = &chrome.keys;
    if let Some(latest) = view.replaced_by {
        let mut rows = wrap(&chrome.crumb(&format!("bundle r{revision}")), width);
        say(
            &mut rows,
            &format!("Replaced by r{latest}. Nothing was changed."),
            width,
        );
        return Page {
            title: format!("Decision: Bundle r{revision}"),
            body: rows,
            rail: vec![(keys.later.clone(), "Close".to_owned())],
        };
    }
    match ask.step {
        BundleStep::Overview => overview_page(view, ask, chrome, width, compact),
        BundleStep::SendBack => send_back_page(view, ask, chrome, width, compact),
    }
}

fn overview_page(
    view: &BundleView,
    ask: &BundleAsk,
    chrome: &Chrome,
    width: usize,
    compact: bool,
) -> Page {
    let keys = &chrome.keys;
    let revision = view.revision;
    let mut rows = wrap(&chrome.crumb(&format!("bundle r{revision}")), width);
    say(
        &mut rows,
        &format!(
            "{}, the integrator, points to these contributions. A bundle adds nothing of its own.",
            inert(&view.author, NAME_MAX)
        ),
        width,
    );
    gap(&mut rows, compact);
    for (index, line) in view.lines.iter().enumerate() {
        let cursor = if index == ask.cursor { ">" } else { " " };
        let brief = &line.brief;
        rows.push(fit(
            &format!(
                "{cursor} {} {} {} {} {} covers {}",
                inert(&brief.label, NAME_MAX),
                inert(&brief.product, NAME_MAX),
                inert(&brief.author, NAME_MAX),
                inert(&brief.time, NAME_MAX),
                kilobytes(brief.size),
                inert(&line.covers, NAME_MAX),
            ),
            width,
        ));
        let mut said = inert(&brief.summary, WORD_MAX);
        if !line.resolves.is_empty() {
            said.push_str(&format!(
                " Resolves {}.",
                line.resolves
                    .iter()
                    .map(|label| inert(label, NAME_MAX))
                    .collect::<Vec<_>>()
                    .join(" and ")
            ));
        }
        rows.extend(wrap_hanging(&said, "  │ ", "  │ ", width));
        if line.stale {
            say(
                &mut rows,
                &format!(
                    "  Warning: {} is no longer the live contribution of {}.",
                    inert(&brief.label, NAME_MAX),
                    inert(&brief.item_label, NAME_MAX)
                ),
                width,
            );
        }
    }
    gap(&mut rows, compact);
    // Warnings only: accept is never blocked by either.
    let not_in = if view.not_in.is_empty() {
        "nothing".to_owned()
    } else {
        view.not_in
            .iter()
            .map(|label| inert(label, NAME_MAX))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let undecided = if view.undecided.is_empty() {
        "none".to_owned()
    } else {
        view.undecided
            .iter()
            .map(|pair| inert(pair, WORD_MAX))
            .collect::<Vec<_>>()
            .join(", ")
    };
    say(
        &mut rows,
        &format!("Not in this bundle: {not_in}. Conflicts not decided: {undecided}."),
        width,
    );
    gap(&mut rows, compact);
    say(
        &mut rows,
        "If you accept: the feature is done. The room keeps this record.",
        width,
    );
    say(
        &mut rows,
        "If you send back: you pick the items to fix and say why. Each returns to taken with the same holder. The other items stay contributed.",
        width,
    );
    say(
        &mut rows,
        "Your name goes on either choice and the whole room sees it.",
        width,
    );
    say(&mut rows, INERT_NOTE, width);

    let mut rail = Vec::new();
    if ask.can_accept(view) {
        rail.push((keys.confirm.clone(), "Accept".to_owned()));
        rail.push((keys.send_back.clone(), "Send back...".to_owned()));
    }
    rail.push((keys.read.clone(), "Read".to_owned()));
    rail.push((keys.select.clone(), "Select".to_owned()));
    rail.push((keys.later.clone(), "Later".to_owned()));
    Page {
        title: format!("Decision: Bundle r{revision}"),
        body: rows,
        rail,
    }
}

fn send_back_page(
    view: &BundleView,
    ask: &BundleAsk,
    chrome: &Chrome,
    width: usize,
    compact: bool,
) -> Page {
    let keys = &chrome.keys;
    let revision = view.revision;
    let mut rows = wrap(
        &chrome.crumb(&format!(
            "send back bundle r{revision} | pick the items to fix"
        )),
        width,
    );
    say(
        &mut rows,
        "Each picked item returns to taken with the same holder. Items you do not pick stay contributed.",
        width,
    );
    gap(&mut rows, compact);
    for (index, item) in view.items.iter().enumerate() {
        rows.push(pick_line(
            index == ask.cursor,
            ask.picked.contains(&index),
            &format!(
                "{} {} held by {} in {}",
                inert(&item.label, NAME_MAX),
                inert(&item.domain, NAME_MAX),
                inert(&item.holder, NAME_MAX),
                inert(&item.contribution, NAME_MAX),
            ),
            width,
        ));
    }
    gap(&mut rows, compact);
    rows.push(format!("Reason (up to {} KiB):", REASON_MAX_BYTES / 1024));
    if ask.reason.is_empty() {
        say(
            &mut rows,
            if ask.writing {
                "(write it now)"
            } else {
                "(not written yet)"
            },
            width,
        );
    } else {
        for line in ask.reason.split('\n') {
            rows.extend(wrap_hanging(
                &inert(line, REASON_MAX_BYTES),
                "  ",
                "  ",
                width,
            ));
        }
    }
    gap(&mut rows, compact);
    let holders: Vec<String> = ask
        .picked
        .iter()
        .filter_map(|index| view.items.get(*index))
        .map(|item| inert(&item.holder, NAME_MAX))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if holders.is_empty() {
        say(&mut rows, "Pick at least one item.", width);
    } else {
        say(
            &mut rows,
            &format!(
                "The reason names the holders of the picked items: {}. Their agents are woken with it, as with any message that names them.",
                holders.join(", ")
            ),
            width,
        );
    }
    say(
        &mut rows,
        "Your name goes on this and the whole room sees it.",
        width,
    );
    say(&mut rows, INERT_NOTE, width);

    let mut rail = Vec::new();
    if ask.writing {
        rail.push((keys.later.clone(), "Stop writing".to_owned()));
    } else {
        rail.push((keys.choose.clone(), "Pick".to_owned()));
        rail.push((keys.reason.clone(), "Write reason".to_owned()));
        if ask.can_send_back(view) {
            rail.push((keys.confirm.clone(), "Send back".to_owned()));
        }
        rail.push((keys.later.clone(), "Back".to_owned()));
    }
    Page {
        title: format!("Decision: Send back bundle r{revision}"),
        body: rows,
        rail,
    }
}

// ── Disagreement ────────────────────────────────────────────────────────────────────────────

/// The row in focus, the one chosen, and the operator's own words.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisagreementAsk {
    pub cursor: usize,
    pub chosen: Option<usize>,
    pub words: String,
    pub writing: bool,
}

/// What a disagreement decision may be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisagreementOutcome {
    /// The position at this index of the view, in arrival order.
    Pick(usize),
    OwnWords(String),
}

impl DisagreementAsk {
    /// One row for each position, then the row for the operator's own words.
    fn rows(view: &DisagreementView) -> usize {
        view.positions.len() + 1
    }

    pub fn up(&mut self) {
        if !self.writing {
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    pub fn down(&mut self, view: &DisagreementView) {
        if !self.writing {
            self.cursor = (self.cursor + 1).min(Self::rows(view) - 1);
        }
    }

    /// Choose the row in focus.
    pub fn choose(&mut self) {
        if !self.writing {
            self.chosen = Some(self.cursor);
        }
    }

    /// `t`: write the decision in the operator's own words (the row must be chosen first).
    pub fn start_writing(&mut self, view: &DisagreementView) {
        if self.chosen == Some(view.positions.len()) {
            self.writing = true;
        }
    }

    pub fn stop_writing(&mut self) {
        self.writing = false;
    }

    /// Add one character to the words; false when it would pass 240 bytes.
    pub fn type_char(&mut self, c: char) -> bool {
        if !self.writing || c.is_control() || self.words.len() + c.len_utf8() > OWN_WORDS_MAX_BYTES
        {
            return false;
        }
        self.words.push(c);
        true
    }

    pub fn backspace(&mut self) {
        if self.writing {
            self.words.pop();
        }
    }

    /// The decision the operator has made, once it is whole: a position, or words that are
    /// not blank.
    #[must_use]
    pub fn decision(&self, view: &DisagreementView) -> Option<DisagreementOutcome> {
        if self.writing {
            return None;
        }
        let chosen = self.chosen?;
        if chosen < view.positions.len() {
            return Some(DisagreementOutcome::Pick(chosen));
        }
        (chosen == view.positions.len() && !self.words.trim().is_empty())
            .then(|| DisagreementOutcome::OwnWords(self.words.trim().to_owned()))
    }
}

#[must_use]
pub fn disagreement_page(
    view: &DisagreementView,
    ask: &DisagreementAsk,
    chrome: &Chrome,
    width: usize,
    compact: bool,
) -> Page {
    let keys = &chrome.keys;
    let item = inert(&view.item_label, NAME_MAX);
    let mut rows = wrap(
        &chrome.crumb(&format!("decide disagreement | item {item}")),
        width,
    );
    if let Some(decided) = &view.decided {
        say(
            &mut rows,
            &format!(
                "That decision was already made by {}. Nothing was changed.",
                inert(&decided.who, NAME_MAX)
            ),
            width,
        );
        return Page {
            title: "Decision: Decide disagreement".to_owned(),
            body: rows,
            rail: vec![(keys.later.clone(), "Close".to_owned())],
        };
    }
    say(
        &mut rows,
        "Members posted different positions. You decide. No agent decides and nothing is voted. Positions are listed in the order they arrived.",
        width,
    );
    gap(&mut rows, compact);
    for (index, position) in view.positions.iter().enumerate() {
        let brief = &position.brief;
        let lead = format!(
            "{} ({}) ",
            if index == ask.cursor { ">" } else { " " },
            if ask.chosen == Some(index) { "x" } else { " " }
        );
        rows.push(fit(
            &format!(
                "{lead}{} {} {} {}",
                inert(&brief.label, NAME_MAX),
                inert(&brief.author, NAME_MAX),
                inert(&brief.time, NAME_MAX),
                brief.body_row(),
            ),
            width,
        ));
        rows.extend(wrap_hanging(
            &inert(&brief.summary, WORD_MAX),
            "      │ ",
            "      │ ",
            width,
        ));
    }
    let own = view.positions.len();
    rows.extend(choice_row(
        ask.cursor == own,
        ask.chosen == Some(own),
        &format!(
            "Neither: write the decision in your own words (up to {OWN_WORDS_MAX_BYTES} bytes)"
        ),
        width,
    ));
    if ask.chosen == Some(own) {
        rows.push(format!(
            "  Your words ({} of {OWN_WORDS_MAX_BYTES} bytes):",
            ask.words.len()
        ));
        if ask.words.is_empty() {
            rows.push(format!(
                "    {}",
                if ask.writing {
                    "(write it now)"
                } else {
                    "(not written yet)"
                }
            ));
        } else {
            rows.extend(wrap_hanging(
                &inert(&ask.words, OWN_WORDS_MAX_BYTES),
                "    ",
                "    ",
                width,
            ));
        }
    }
    gap(&mut rows, compact);
    if let Some(summary) = &view.summary {
        say(
            &mut rows,
            &format!(
                "Mediator's summary, {} (not a decision): {}",
                inert(&summary.time, NAME_MAX),
                inert(&summary.points_to, NAME_MAX)
            ),
            width,
        );
        gap(&mut rows, compact);
    }
    say(
        &mut rows,
        "Choosing a position records it as the outcome with your name on it. The room sees it. The members who posted positions are not woken by the decision.",
        width,
    );
    say(&mut rows, INERT_NOTE, width);

    let mut rail = Vec::new();
    if ask.writing {
        rail.push((keys.later.clone(), "Stop writing".to_owned()));
    } else {
        rail.push((keys.select.clone(), "Select".to_owned()));
        rail.push((keys.choose.clone(), "Choose".to_owned()));
        if ask.chosen == Some(own) {
            rail.push((keys.reason.clone(), "Write words".to_owned()));
        }
        if ask.decision(view).is_some() {
            rail.push((keys.confirm.clone(), "Decide".to_owned()));
        }
        rail.push((keys.read.clone(), "Read body".to_owned()));
        rail.push((keys.summary.clone(), "Summary".to_owned()));
        rail.push((keys.later.clone(), "Later".to_owned()));
    }
    Page {
        title: "Decision: Decide disagreement".to_owned(),
        body: rows,
        rail,
    }
}

// ── Paint ───────────────────────────────────────────────────────────────────────────────────

/// The rail as rows of at most `width` cells; a key and its words stay on one row.
#[must_use]
pub fn rail_rows(rail: &[(String, String)], width: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for (key, what) in rail {
        let item = format!("{} {what}", bracket(key));
        match rows.last_mut() {
            Some(row) if geom::cells(row) + 2 + geom::cells(&item) <= width => {
                row.push_str("  ");
                row.push_str(&item);
            }
            _ => rows.push(fit(&item, width)),
        }
    }
    rows
}

/// Paint `page` in `area`: a double border titled with the frame's name, the body from row
/// `scroll` (clamped), and the rail pinned to the bottom.
pub fn paint(page: &Page, scroll: usize, area: Rect, buf: &mut Buffer) {
    let block = Block::bordered()
        .border_type(BorderType::Double)
        .title(page.title.clone());
    let inner = block.inner(area);
    block.render(area, buf);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let rail = rail_rows(&page.rail, usize::from(inner.width));
    let rail_height = rail.len().min(usize::from(inner.height));
    let body_height = usize::from(inner.height) - rail_height;
    let start = scroll.min(page.body.len().saturating_sub(body_height));
    let body: Vec<Line<'_>> = page
        .body
        .iter()
        .skip(start)
        .take(body_height)
        .map(|row| Line::raw(row.as_str()))
        .collect();
    let body_area = Rect {
        height: u16::try_from(body_height).unwrap_or(u16::MAX),
        ..inner
    };
    Paragraph::new(body).render(body_area, buf);
    let rail_area = Rect {
        y: inner.y + inner.height - u16::try_from(rail_height).unwrap_or(u16::MAX),
        height: u16::try_from(rail_height).unwrap_or(u16::MAX),
        ..inner
    };
    let rail_lines: Vec<Line<'_>> = rail.iter().map(|row| Line::raw(row.as_str())).collect();
    Paragraph::new(rail_lines).render(rail_area, buf);
}

fn setup(area: Rect) -> (usize, bool) {
    (
        usize::from(area.width.saturating_sub(2)),
        area.height <= COMPACT_HEIGHT,
    )
}

/// Paint the conflict frame in `area`.
pub fn paint_conflict(
    view: &ConflictView,
    ask: &ConflictAsk,
    chrome: &Chrome,
    scroll: usize,
    area: Rect,
    buf: &mut Buffer,
) {
    let (width, compact) = setup(area);
    paint(
        &conflict_page(view, ask, chrome, width, compact),
        scroll,
        area,
        buf,
    );
}

/// Paint the bundle frame (either step) in `area`.
pub fn paint_bundle(
    view: &BundleView,
    ask: &BundleAsk,
    chrome: &Chrome,
    scroll: usize,
    area: Rect,
    buf: &mut Buffer,
) {
    let (width, compact) = setup(area);
    paint(
        &bundle_page(view, ask, chrome, width, compact),
        scroll,
        area,
        buf,
    );
}

/// Paint the disagreement frame in `area`.
pub fn paint_disagreement(
    view: &DisagreementView,
    ask: &DisagreementAsk,
    chrome: &Chrome,
    scroll: usize,
    area: Rect,
    buf: &mut Buffer,
) {
    let (width, compact) = setup(area);
    paint(
        &disagreement_page(view, ask, chrome, width, compact),
        scroll,
        area,
        buf,
    );
}

#[cfg(test)]
#[path = "decide_paint_tests.rs"]
mod tests;
