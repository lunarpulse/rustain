//! The Work block of a room (Story 28.3): the items posted to it, who holds each, and what the
//! operator may do about them. Everything here reads the view the host sent: an item's state
//! and holder are the fold's, never this client's.
//!
//! There is no Take key. An agent takes by itself, and the record says so. The operator posts
//! items (`p`, the creator or the mediator), releases the one its own agent holds (`R`, asked
//! twice), and names a mediator for the whole room or for one item (`M`). A take that was
//! refused is told to the taker's operator alone, from the record's void evidence.

use super::paint::{Sheet, name_of, rail};
use super::say::Expect;
use super::words::{inert, wrap};
use super::{Notice, Room, RoomDoor};
use crate::adapters::shared_room::{
    DiscussionView, EntryKind, ItemStateView, ItemView, Kind, MemberStateView, NewItem, Profile,
    RoomAction, RoomRefusal, RoomView,
};
use crate::adapters::tui::decision_queue::INERT_AFTER_PAINT;
use crate::adapters::tui::keymap::{KeyHints, RoomCmd};
use crate::adapters::tui::room_record::declared;
use crate::adapters::tui::text_geometry as geom;
use crate::domain::models::PeerId;

/// Bytes of an item's title and domain.
const MAX_TITLE_BYTES: usize = 100;
const MAX_DOMAIN_BYTES: usize = 40;

/// Whether rooms of `version` have items: the profile's answer, never a version number here.
pub(super) fn profile_has_items(version: u16) -> bool {
    Profile::for_genesis(version).is_ok_and(|profile| profile.has(Kind::Item))
}

/// The two fields of the item form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ItemField {
    Domain,
    Title,
}

/// The Post item form: what was typed, held until Enter posts it.
#[derive(Debug)]
pub(super) struct ItemForm {
    pub domain: String,
    pub title: String,
    pub on: ItemField,
    pub error: Option<String>,
    /// The frame is out and unanswered.
    pub posting: bool,
}

impl ItemForm {
    pub(super) fn new(domain: String) -> Self {
        Self {
            domain,
            title: String::new(),
            on: ItemField::Title,
            error: None,
            posting: false,
        }
    }

    fn field(&mut self) -> (&mut String, usize) {
        match self.on {
            ItemField::Domain => (&mut self.domain, MAX_DOMAIN_BYTES),
            ItemField::Title => (&mut self.title, MAX_TITLE_BYTES),
        }
    }
}

/// `#4f2a` text of an item, kept to one safe word.
pub(super) fn item_label(item: &ItemView) -> String {
    declared(&item.label)
}

/// What an item's state says, without the holder's name.
fn state_word(item: &ItemView) -> &'static str {
    match item.state {
        ItemStateView::Open => "open",
        ItemStateView::Taken => "taken",
        ItemStateView::Contributed => "contributed",
    }
}

/// The distinct domains the room's members declared, in the order of the roster.
fn domains(view: &RoomView) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for member in view
        .members
        .iter()
        .filter(|member| member.state == MemberStateView::Current)
    {
        let domain = declared(&member.domain);
        if !seen.contains(&domain) {
            seen.push(domain);
        }
    }
    seen
}

/// The names of the domains, for the form's hint.
pub(super) fn domain_hint(view: &RoomView) -> String {
    domains(view).join(", ")
}

impl RoomDoor {
    /// Whether the room this door holds has items.
    pub(super) fn items_known(&self, view: &RoomView) -> bool {
        (self.items)(view.version)
    }

    /// Whether the viewer may post items: the creator, or the mediator of the room.
    fn may_post_items(&self, view: &RoomView) -> bool {
        self.can_act()
            && view
                .members
                .iter()
                .any(|member| member.peer == view.you && (member.creator || member.mediator))
    }

    /// Whether the viewer is the creator and may name a mediator.
    fn may_name_mediator(&self, view: &RoomView) -> bool {
        self.can_act()
            && view
                .members
                .iter()
                .any(|member| member.peer == view.you && member.creator)
    }

    /// Whether `R` has something to release: the selected item is held by this agent.
    pub(super) fn releasable<'a>(&self, view: &'a RoomView) -> Option<&'a ItemView> {
        if !self.work_open || !self.can_act() {
            return None;
        }
        view.items.get(self.work_sel).filter(|item| {
            item.state == ItemStateView::Taken && item.holder.as_ref() == Some(&view.you)
        })
    }

    /// Whether the rail may offer `p`.
    pub(super) fn can_post_items(&self) -> bool {
        match &self.room {
            Room::In(view) => self.items_known(view) && self.may_post_items(view),
            _ => false,
        }
    }

    /// `w`: open or fold the Work block; opening it folds the members block.
    pub(super) fn work_key(&mut self) {
        let Room::In(view) = &self.room else {
            return;
        };
        if !self.items_known(view) {
            return;
        }
        self.work_open = !self.work_open;
        if self.work_open {
            self.members_open = false;
            self.work_sel = self.work_sel.min(view.items.len().saturating_sub(1));
        }
        self.confirm_release = None;
    }

    /// One step of the selection inside the Work block.
    pub(super) fn work_move(&mut self, forward: bool) {
        let last = match &self.room {
            Room::In(view) => view.items.len().saturating_sub(1),
            _ => 0,
        };
        self.work_sel = if forward {
            (self.work_sel + 1).min(last)
        } else {
            self.work_sel.saturating_sub(1)
        };
        self.confirm_release = None;
    }

    /// `Enter` on an item row: go to the latest contribution on it in the record.
    pub(super) fn work_open_item(&mut self) {
        let Room::In(view) = &self.room else {
            return;
        };
        let Some(item) = view.items.get(self.work_sel) else {
            return;
        };
        let latest = view
            .contributions
            .iter()
            .filter(|work| work.item == item.entry)
            .max_by_key(|work| (work.at_ms, work.entry))
            .map(|work| work.entry);
        match latest {
            Some(entry) => {
                let key = crate::adapters::tui::room_record::EntryKey::Contribution(entry);
                self.cursor.select_entry(view, &key);
                self.work_open = false;
            }
            None => {
                self.notice = Some(Notice::Plain(format!(
                    "{} has no contribution yet.",
                    item_label(item)
                )));
            }
        }
    }

    /// `p`: open the form that posts an item.
    pub(super) fn post_item_key(&mut self) {
        let Room::In(view) = &self.room else {
            return;
        };
        if !self.items_known(view) {
            return;
        }
        if !self.may_post_items(view) {
            self.notice = Some(Notice::Plain(
                "Only the creator or the mediator posts items.".to_owned(),
            ));
            return;
        }
        let first = domains(view).into_iter().next().unwrap_or_default();
        self.item_form = Some(ItemForm::new(first));
    }

    /// One key while the item form is open.
    pub(super) fn item_form_key(&mut self, cmd: RoomCmd) {
        let Some(form) = &mut self.item_form else {
            return;
        };
        if form.posting {
            if cmd == RoomCmd::Close {
                self.item_form = None;
            }
            return;
        }
        match cmd {
            RoomCmd::Close => self.item_form = None,
            RoomCmd::NextField | RoomCmd::PrevField => {
                form.on = match form.on {
                    ItemField::Domain => ItemField::Title,
                    ItemField::Title => ItemField::Domain,
                };
            }
            RoomCmd::Backspace => {
                form.field().0.pop();
                form.error = None;
            }
            RoomCmd::Toggle => type_into(form, ' '),
            RoomCmd::Char(c) => type_into(form, c),
            RoomCmd::Submit => self.post_item(),
            _ => {}
        }
    }

    fn post_item(&mut self) {
        let Some(form) = &mut self.item_form else {
            return;
        };
        let (domain, title) = (form.domain.trim().to_owned(), form.title.trim().to_owned());
        if domain.is_empty() || title.is_empty() {
            form.error = Some("An item needs a domain and a title.".to_owned());
            return;
        }
        form.posting = true;
        form.error = None;
        self.act(
            RoomAction::PostItems {
                items: vec![NewItem { domain, title }],
            },
            Expect::Items,
        );
    }

    /// `R`: release the item this agent holds. The first press asks, the second one (after the
    /// inert interval, so a held key never confirms) sends.
    pub(super) fn release_key(&mut self) {
        let Room::In(view) = &self.room else {
            return;
        };
        if self.releasable(view).is_none() && self.stop_release() {
            return;
        }
        let Room::In(view) = &self.room else {
            return;
        };
        let Some(item) = self.releasable(view) else {
            self.notice = Some(Notice::Plain(
                "Nothing to release here. Open the work items and select an item your agent holds."
                    .to_owned(),
            ));
            return;
        };
        let (entry, label) = (item.entry, item_label(item));
        let now = self.now_ms();
        let inert_ms = u64::try_from(INERT_AFTER_PAINT.as_millis()).unwrap_or(u64::MAX);
        match self.confirm_release {
            Some((armed, at)) if armed == entry => {
                if now.saturating_sub(at) >= inert_ms {
                    self.confirm_release = None;
                    self.act(RoomAction::Release { item: entry }, Expect::Release);
                }
            }
            _ => {
                self.confirm_release = Some((entry, now));
                self.notice = Some(Notice::Plain(format!(
                    "Release {label}? It is open again for any agent of its domain. Its discussion and the contributions stay. Press R again to release it."
                )));
            }
        }
    }

    /// `M`: name the selected member mediator. From the Work block it first picks the item the
    /// naming is for, then asks for the member in the members block.
    pub(super) fn mediator_key(&mut self) {
        let Room::In(view) = &self.room else {
            return;
        };
        if !self.may_name_mediator(view) {
            self.notice = Some(Notice::Plain(
                "Only the creator names a mediator.".to_owned(),
            ));
            return;
        }
        if self.work_open {
            let Some(item) = view.items.get(self.work_sel) else {
                return;
            };
            let label = item_label(item);
            self.mediator_item = Some(item.entry);
            self.work_open = false;
            self.members_open = true;
            self.notice = Some(Notice::Plain(format!(
                "Select the member who mediates {label} and press M."
            )));
            return;
        }
        if !self.members_open {
            self.notice = Some(Notice::Plain(
                "Open the members block and select the member, then press M. From the work items, M names a mediator for one item."
                    .to_owned(),
            ));
            return;
        }
        let item = self.mediator_item.take();
        let target = view
            .members
            .get(self.selected)
            .filter(|member| member.state == MemberStateView::Current)
            .map(|member| member.peer.clone());
        match target {
            Some(member) => self.act(RoomAction::Mediator { member, item }, Expect::Mediator),
            None => {
                self.notice = Some(Notice::Plain(
                    "Select a current member in the members block.".to_owned(),
                ));
            }
        }
    }

    /// The Post item form as a sheet: its two fields, what the title is for, and who may post.
    pub(super) fn item_form_sheet(&self, form: &ItemForm, keys: &KeyHints, width: usize) -> Sheet {
        let Room::In(view) = &self.room else {
            return Sheet {
                title: "Post item",
                head: Vec::new(),
                foot: Vec::new(),
                body: Vec::new(),
                focus: None,
                focus_end: None,
                rail: Vec::new(),
            };
        };
        let box_of = |text: &str, on: bool| {
            let shown = if on {
                format!("{text}_")
            } else {
                text.to_owned()
            };
            format!(
                "[{}]",
                geom::clip_tail(&shown, width.saturating_sub(12).clamp(8, 60))
            )
        };
        let mut head = Vec::new();
        if form.posting {
            head.push("Posting...".to_owned());
        }
        if let Some(error) = &form.error {
            head.extend(wrap(error, width));
        }
        let mut body = vec![format!("Room > {} > Post item", inert(&view.name, 40))];
        body.push(String::new());
        let hint = format!(
            "Domain  {}  This room has: {}. You can type another.",
            box_of(&form.domain, form.on == ItemField::Domain),
            domain_hint(view)
        );
        let mut focus = body.len();
        body.extend(wrap(&hint, width));
        if form.on == ItemField::Title {
            focus = body.len();
        }
        body.push(format!(
            "Title   {}",
            box_of(&form.title, form.on == ItemField::Title)
        ));
        body.push(format!(
            "        {} of {MAX_TITLE_BYTES} bytes",
            form.title.len()
        ));
        body.push(String::new());
        body.extend(wrap(
            "The title is what the holder's agent receives about this item. Give more detail in the item's discussion: name the holder once it takes it.",
            width,
        ));
        body.push(String::new());
        body.extend(wrap(
            "Nobody is assigned. An agent of this domain takes the item by itself, and the first take wins.",
            width,
        ));
        body.push(String::new());
        let power = if view
            .members
            .iter()
            .any(|member| member.peer == view.you && member.creator)
        {
            "creator"
        } else {
            "mediator"
        };
        body.extend(wrap(
            &format!("You can post items because you are the {power}."),
            width,
        ));
        Sheet {
            title: "Post item",
            head,
            foot: Vec::new(),
            body,
            focus: Some(focus),
            focus_end: None,
            rail: vec![rail(
                keys,
                &[
                    (RoomCmd::Submit, "Post item"),
                    (RoomCmd::NextField, "Next field"),
                    (RoomCmd::Close, "Cancel"),
                ],
            )],
        }
    }

    /// What the host answered to a work act this door asked for.
    pub(super) fn work_answered(
        &mut self,
        expected: &Expect,
        refused: Option<RoomRefusal>,
    ) -> bool {
        match (expected, refused) {
            (Expect::Items, None) => self.item_form = None,
            (Expect::Items, Some(reason)) => {
                if let Some(form) = &mut self.item_form {
                    form.posting = false;
                    form.error = Some(reason.words().to_owned());
                }
            }
            (Expect::Release | Expect::Mediator, Some(reason)) => {
                self.notice = Some(Notice::Refused(reason));
            }
            (Expect::Release, None) => {
                self.notice = Some(Notice::Plain(
                    "Released. The item is open again; its discussion and contributions stay."
                        .to_owned(),
                ));
            }
            (Expect::Mediator, None) => {
                self.notice = Some(Notice::Plain("Mediator named.".to_owned()));
            }
            (Expect::Discussion { proposal, .. }, Some(reason)) => {
                // Refused: the proposal is still asked about.
                self.answered.remove(proposal);
                self.notice = Some(Notice::Refused(reason));
            }
            (Expect::Discussion { kept, .. }, None) => {
                self.notice = Some(Notice::Plain(if *kept {
                    "You kept the discussion open. The room sees it.".to_owned()
                } else {
                    "You closed the discussion. The room sees it.".to_owned()
                }));
            }
            (expected, refused) => return self.spend_answered(expected, refused),
        }
        true
    }
}

fn type_into(form: &mut ItemForm, c: char) {
    if c.is_control() {
        return;
    }
    let (text, limit) = form.field();
    if text.len() + c.len_utf8() <= limit {
        text.push(c);
    }
    form.error = None;
}

/// The Work lines of the room sheet: one summary line when the block is folded, the block
/// itself when open. Empty for a room without items.
pub(super) fn work_rows(
    door: &RoomDoor,
    view: &RoomView,
    width: usize,
) -> (Vec<String>, Option<usize>) {
    if !door.items_known(view) {
        return (Vec::new(), None);
    }
    let mut rows = Vec::new();
    let mut focus = None;
    let holder = |item: &ItemView| {
        item.holder.as_ref().map_or_else(String::new, |peer| {
            let name = name_of_peer(view, peer);
            if *peer == view.you {
                format!("{name} (you)")
            } else {
                name
            }
        })
    };
    if door.work_open {
        rows.push("WORK ITEMS".to_owned());
        if view.items.is_empty() {
            rows.push("  No items yet.".to_owned());
        }
        for (index, item) in view.items.iter().enumerate() {
            let marker = if index == door.work_sel { "> " } else { "  " };
            if index == door.work_sel {
                focus = Some(rows.len());
            }
            let state = match item.state {
                ItemStateView::Open => "open".to_owned(),
                ItemStateView::Taken => format!("taken by {}", holder(item)),
                ItemStateView::Contributed => format!("contributed by {}", holder(item)),
            };
            let closed = match item.discussion {
                DiscussionView::Open => "",
                DiscussionView::Closed => ", discussion closed",
                DiscussionView::ClosedLength => ", discussion closed (30 messages)",
                DiscussionView::ClosedBudget => ", discussion closed (room budget)",
            };
            // A contribution of this item that conflicts with another and waits for a decision.
            let conflicting = if view
                .contributions
                .iter()
                .any(|work| work.item == item.entry && work.conflicting)
            {
                ", conflicting"
            } else {
                ""
            };
            rows.push(format!(
                "{marker}{}  {}  {state}{closed}{conflicting}  \"{}\"",
                item_label(item),
                declared(&item.domain),
                inert(&item.title, 100),
            ));
        }
        rows.push(String::new());
    } else if !view.items.is_empty() {
        let parts: Vec<String> = view
            .items
            .iter()
            .map(|item| {
                format!(
                    "{} {} {}",
                    item_label(item),
                    declared(&item.domain),
                    state_word(item)
                )
            })
            .collect();
        rows.extend(wrap(&format!("Work  {}", parts.join(", ")), width));
    }
    (rows, focus)
}

fn name_of_peer(view: &RoomView, peer: &PeerId) -> String {
    view.members
        .iter()
        .find(|member| member.peer == *peer)
        .map_or_else(|| "an agent".to_owned(), name_of)
}

/// The refusals of this agent's takes, from the record's own evidence, said to its operator
/// only: which item, and who holds it.
pub(super) fn take_refusals(view: &RoomView) -> Vec<String> {
    view.voids
        .iter()
        .filter(|void| void.kind == EntryKind::Take && void.author == view.you)
        .filter_map(|void| {
            let entry = void.item?;
            let item = view.items.iter().find(|item| item.entry == entry)?;
            let label = item_label(item);
            let held = match (&item.state, &item.holder) {
                (ItemStateView::Open, _) | (_, None) => String::new(),
                (_, Some(holder)) => {
                    let name = name_of_peer(view, holder);
                    let operator = view
                        .members
                        .iter()
                        .find(|member| member.peer == *holder)
                        .map(|member| declared(&member.operator_label))
                        .unwrap_or_default();
                    format!(" {label} is held by {name} ({operator}).")
                }
            };
            Some(format!("Your agent's take of {label} was refused.{held}"))
        })
        .collect()
}
