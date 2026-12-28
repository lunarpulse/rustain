//! Shared-room rows: the door that opens a room, the form that creates one, the two decision
//! frames of the rooms switch and of an invite, and the words every hint of them paints.
//!
//! Rooms live in the daemon, so every row but the leader's own is attached-only. The door and
//! its form own every key while they are on top (no Global, leader menu or window row reaches
//! them except `Ctrl+X` and the quit guard, declared here like the tour card does); the two
//! decision frames are children of `Decision`, which keeps `Esc` (later), `Ctrl+C`, `Ctrl+Q`
//! and `c`. A row that acts is unavailable in a read-only client, which sees the room without
//! its actions. The commands are the ones `RoomDoor::on_key` takes; text typed into a field
//! arrives as [`RoomCmd::Char`] and is not a row.

use std::sync::LazyLock;

use super::model::{AvailCtx, Availability, Binding, CommandId, Context, HelpCat, Host, Key, bind};
use super::resolve::table;
use super::table::{CLOSE_WINDOW_FIRST, GlobalCmd, LeaderCmd};
use super::table_overlay::OverlayCmd;

/// What a room key asks the door to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RoomCmd {
    /// `Ctrl+X o`: open the door (the room, or the door to turn rooms on and create one).
    Open,
    /// `Esc`, `Ctrl+C`: close the door, or leave the form for it.
    Close,
    /// `t`: turn rooms on (opens the confirmation).
    TurnOn,
    /// `T`: turn rooms off (opens the confirmation).
    TurnOff,
    /// `y` on the rooms-switch frame: write the setting.
    Confirm,
    /// `n` on the rooms-switch frame: keep the setting as it is.
    Keep,
    /// `n` on the door: open the new-room form.
    New,
    /// `m`: open or fold the members block.
    Members,
    /// `i`: invite an agent paired with you, or invite the selected member again.
    Invite,
    /// `Tab`: the next field of the form.
    NextField,
    /// `Shift+Tab`: the previous field of the form.
    PrevField,
    /// `Up`, `k`: select the previous row or picker entry.
    Up,
    /// `Down`, `j`: select the next row or picker entry.
    Down,
    /// `Space`: pick or unpick the focused picker entry.
    Toggle,
    /// `Enter`: act on the selected row, or create the room and invite.
    Submit,
    /// `y` on an invite: accept it.
    Accept,
    /// `n` on an invite: decline it.
    Decline,
    /// `Esc` on a decision frame: decide nothing, the item stays counted. The row is the
    /// parent frame's; the command exists so a hint can name its key.
    Later,
    /// `d`: show or hide the details of the selected entry.
    Details,
    /// `l`: on an invite, set your limit; at the door, change your own limit for the room.
    Limit,
    /// `f`: on an invite, choose whether the room's creator may answer your agent's ordinary
    /// approvals when the whole room is stuck; at the door, turn that on or off for the room.
    Fallback,
    /// `r`: write to the room; the text goes in the Say draft, apart from the composer.
    Say,
    /// `L`: leave the room, after a confirmation.
    Leave,
    /// `x`: remove the selected member, after a confirmation (the creator only).
    Remove,
    /// `u`: share the catch-up summary with your agent.
    Share,
    /// `W`: take back an accepted answer that still waits for the inviter (twice: the second
    /// press confirms).
    Withdraw,
    /// `o`: make the selected member a co-operator, or withdraw the role (the creator only).
    Coop,
    /// `a`: the actions of the room, each with the reason it cannot be used now.
    Actions,
    /// `w`: open or fold the Work block.
    Work,
    /// `p`: post an item to the room (the creator, or the mediator).
    PostItem,
    /// `R`: release the item your agent holds, after a second press.
    Release,
    /// `M`: name the selected member mediator, for the room or for one item.
    Mediator,
    /// `b` on a bundle frame: open the send-back step (Story 28.4).
    SendBack,
    /// `t` on a bundle or disagreement frame: write the reason or the words.
    Reason,
    /// `r` on a decision frame: fetch the body of the contribution it shows.
    Read,
    /// `m` on a disagreement frame: show the mediator's summary.
    Summary,
    /// A printable character typed into a form field.
    Char(char),
    /// `Backspace` in a form field.
    Backspace,
}

/// Which of the two door-owned key sets is live: what [`RoomDoor`](crate::adapters::tui::room_door::RoomDoor)
/// reports while it is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomPane {
    /// The door, its members block and the room view.
    Door,
    /// The new-room form and any field of it: printable keys are text.
    Form,
}

impl RoomPane {
    /// The keymap context whose rows answer the keys of this pane.
    pub const fn context(self) -> Context {
        match self {
            RoomPane::Door => Context::RoomDoor,
            RoomPane::Form => Context::RoomForm,
        }
    }
}

/// The one sentence a client that is not attached to a daemon answers `Ctrl+X o` with.
pub const STANDALONE: &str = "Rooms live in the daemon, so a standalone rustain has none. Attach to a daemon to open the door.";
/// Why an acting row is dead in a client that only watches.
pub const READ_ONLY: &str = "This client only watches. Another client holds the writer, so the room is shown without actions.";

/// The leader row: an attached session opens the door unless a window lies beneath it. A
/// standalone session runs the row too and answers [`STANDALONE`], so its menu paints the
/// chord like every other and the answer is one sentence, not a dead key.
pub fn door_availability(c: &AvailCtx) -> Availability {
    if c.host == Host::Attached && c.frame_origin {
        Availability::Unavailable(CLOSE_WINDOW_FIRST)
    } else {
        Availability::Available
    }
}

fn writer_only(c: &AvailCtx) -> Availability {
    if c.read_only {
        Availability::Unavailable(READ_ONLY)
    } else {
        Availability::Available
    }
}

const fn d(keys: &'static [Key], cmd: RoomCmd, label: &'static str) -> Binding {
    bind(Context::RoomDoor, keys, CommandId::Room(cmd), label).attached()
}

const fn f(keys: &'static [Key], cmd: RoomCmd, label: &'static str) -> Binding {
    bind(Context::RoomForm, keys, CommandId::Room(cmd), label).attached()
}

const fn on(keys: &'static [Key], cmd: RoomCmd, label: &'static str) -> Binding {
    bind(Context::RoomsOn, keys, CommandId::Room(cmd), label).attached()
}

const fn inv(keys: &'static [Key], cmd: RoomCmd, label: &'static str) -> Binding {
    bind(Context::RoomInvite, keys, CommandId::Room(cmd), label).attached()
}

const LEADER_OPEN: &[Key] = &[Key::Char('o')];

/// The leader row of the door, placed in the menu by `table.rs`.
#[rustfmt::skip]
pub const fn leader_row() -> Binding {
    // "Shared room", so the menu cannot confuse it with Mission Control's Room (`r`).
    bind(Context::Leader, LEADER_OPEN, CommandId::Leader(LeaderCmd::Rooms), "Shared room")
        .avail(door_availability)
        .help(HelpCat::Chords, "Ctrl+X, O", "Rooms: open the room, or the door to turn rooms on and create one (attached sessions)")
        .does("Open the room, or the door to turn rooms on and create one; a standalone session answers that rooms live in the daemon")
        .witness("Rooms live in the daemon")
}

#[rustfmt::skip]
pub const ROWS: &[Binding] = &[
    // ── the door: not in a room, rooms off, or the room itself ──
    d(&[Key::Ctrl('c')], RoomCmd::Close, "").does("Close the room and return to the session; the composer draft is kept"),
    d(&[Key::Esc], RoomCmd::Close, "Back").does("Close the room and return to the session; the composer draft is kept"),
    d(&[Key::Char('t')], RoomCmd::TurnOn, "Turn on").avail(writer_only).does("Turn rooms on: opens the confirmation that writes the setting"),
    d(&[Key::Char('T')], RoomCmd::TurnOff, "Turn off").avail(writer_only).does("Turn rooms off once your agent is in no room: opens the confirmation"),
    d(&[Key::Char('n')], RoomCmd::New, "New room").avail(writer_only).does("Open the form for a new room"),
    d(&[Key::Char('m')], RoomCmd::Members, "Members").does("Open or fold the members block"),
    d(&[Key::Char('i')], RoomCmd::Invite, "Invite").avail(writer_only).does("Invite an agent paired with you, or invite the selected member again"),
    d(&[Key::Char('d')], RoomCmd::Details, "Details").does("Show or hide the details of the selected entry"),
    d(&[Key::Char('r')], RoomCmd::Say, "Say").avail(writer_only).does("Write to the room in the Say draft, which is kept apart from the composer; Enter sends it, Esc parks it"),
    d(&[Key::Char('L')], RoomCmd::Leave, "Leave").avail(writer_only).does("Leave the room after a confirmation; a creator names a successor first, or none (the room is archived), and in a room of an older version cannot leave"),
    d(&[Key::Char('x')], RoomCmd::Remove, "Remove").avail(writer_only).does("Remove the selected member after a confirmation (the creator or a co-operator)"),
    d(&[Key::Char('o')], RoomCmd::Coop, "Co-operator").avail(writer_only).does("Make the selected member a co-operator, or withdraw the role (the creator only)"),
    d(&[Key::Char('w')], RoomCmd::Work, "Work items").does("Open or fold the work items: each item with its domain, its state and its holder. There is no Take key: an agent takes by itself"),
    d(&[Key::Char('p')], RoomCmd::PostItem, "Post item").avail(writer_only).does("Post an item to the room: a domain and a title of at most 100 bytes (the creator, or the mediator)"),
    d(&[Key::Char('R')], RoomCmd::Release, "Release").avail(writer_only).does("Release the item your agent holds, reopen the selected closed discussion you opened, or release a wake hold on your agent: the first press asks, the second one acts; a released item is open again and its discussion and contributions stay"),
    d(&[Key::Char('l')], RoomCmd::Limit, "Limit").avail(writer_only).does("Change your own limit for the room: spend stays, the new limit counts from your agent's next model request, and everyone in the room sees it"),
    d(&[Key::Char('M')], RoomCmd::Mediator, "Mediator").avail(writer_only).does("Name the selected member mediator of the room; from the work items, first pick the item the naming is for (the creator only)"),
    d(&[Key::Char('a')], RoomCmd::Actions, "Actions").does("List what can be done in the room, with the reason for each thing that cannot be done now"),
    d(&[Key::Char('u')], RoomCmd::Share, "Share").avail(writer_only).does("Share the selected summary (or, on the catch-up card, the room's summaries) with your agent, or stop sharing: your agent reads only what names it or what you share"),
    d(&[Key::Char('W')], RoomCmd::Withdraw, "Withdraw").avail(writer_only).does("Take back your answer to an invite while it waits for the inviter to confirm it; press again to confirm"),
    d(&[Key::Char('f')], RoomCmd::Fallback, "Fallback").avail(writer_only).does("Allow your room's creator to answer your agent's ordinary tool approvals when the whole room has been stuck for 30 minutes, or stop that; off until you turn it on"),
    d(&[Key::Up], RoomCmd::Up, "Select").does("Select the previous entry, member or picker row"),
    d(&[Key::Char('k')], RoomCmd::Up, "").does("Select the previous entry, member or picker row"),
    d(&[Key::Down], RoomCmd::Down, "Select").does("Select the next entry, member or picker row"),
    d(&[Key::Char('j')], RoomCmd::Down, "").does("Select the next entry, member or picker row"),
    d(&[Key::Enter], RoomCmd::Submit, "Act").avail(writer_only).does("Act on the selected row; the verb is painted on the row"),
    bind(Context::RoomDoor, &[Key::Ctrl('x')], CommandId::Global(GlobalCmd::OpenLeader), "menu").attached().does("Open the menu above the room"),
    bind(Context::RoomDoor, &[Key::Ctrl('q')], CommandId::Overlay(OverlayCmd::QuitRequest), "Quit").attached().does("Ask to quit without closing the room"),
    // ── the new-room form: printable keys are text, `Space` picks ──
    f(&[Key::Ctrl('c')], RoomCmd::Close, "").does("Leave the form without creating a room"),
    f(&[Key::Esc], RoomCmd::Close, "Cancel").does("Leave the form without creating a room; in the Say field, close the name list, then park the draft"),
    f(&[Key::Tab], RoomCmd::NextField, "Next field").does("Move to the next field of the form; in the Say field, pick the highlighted name from the list opened by @"),
    f(&[Key::ShiftTab], RoomCmd::PrevField, "Previous field").does("Move to the previous field of the form"),
    f(&[Key::Up], RoomCmd::Up, "").does("Focus the previous agent in the picker; in the Say name list, the previous name"),
    f(&[Key::Down], RoomCmd::Down, "").does("Focus the next agent in the picker; in the Say name list, the next name"),
    f(&[Key::Char(' ')], RoomCmd::Toggle, "Pick").does("Pick or unpick the focused agent; in a text field a space is typed"),
    f(&[Key::Enter], RoomCmd::Submit, "Create").does("Create the room and invite the picked agents; in the Say field, send the message"),
    f(&[Key::Backspace], RoomCmd::Backspace, "").does("Delete the last character of the focused field"),
    bind(Context::RoomForm, &[Key::Ctrl('x')], CommandId::Global(GlobalCmd::OpenLeader), "menu").attached().does("Open the menu above the form"),
    bind(Context::RoomForm, &[Key::Ctrl('q')], CommandId::Overlay(OverlayCmd::QuitRequest), "Quit").attached().does("Ask to quit without leaving the form"),
    // ── the rooms switch confirmation (decision frame) ──
    on(&[Key::Char('y')], RoomCmd::Confirm, "Confirm").does("Do what the frame asks: write the rooms setting, leave the room or remove the member; it takes effect at once"),
    on(&[Key::Char('n')], RoomCmd::Keep, "Keep").does("Change nothing"),
    on(&[Key::Up], RoomCmd::Up, "Choose").does("Move to the previous successor in the list of the creator's leave"),
    on(&[Key::Down], RoomCmd::Down, "Choose").does("Move to the next successor in the list of the creator's leave"),
    on(&[Key::Char(' ')], RoomCmd::Toggle, "Choose").does("Choose the successor in focus (or none: the room is archived) in the creator's leave; on a conflict, bundle or disagreement frame, choose or pick the row in focus"),
    on(&[Key::Char('b')], RoomCmd::SendBack, "Send back").does("On a bundle frame: pick the items to return to their holders and say why; nothing is sent until the reason is written and the choice is confirmed"),
    on(&[Key::Char('t')], RoomCmd::Reason, "Write").does("Write the reason of a send-back, or your own words for a disagreement; every key is text until Esc"),
    on(&[Key::Char('r')], RoomCmd::Read, "Read").does("Fetch the body of the first contribution a decision frame shows that is not fetched yet; the body is read in the room"),
    on(&[Key::Char('m')], RoomCmd::Summary, "Summary").does("Show the mediator's summary of a disagreement: an input, never a decision"),
    // ── an invite to a room (decision frame) ──
    inv(&[Key::Char('y')], RoomCmd::Accept, "Accept").does("Accept the invite with the limit shown; the inviter's machine then confirms"),
    inv(&[Key::Char('n')], RoomCmd::Decline, "Decline").does("Decline the invite: nothing is joined"),
    inv(&[Key::Char('l')], RoomCmd::Limit, "Limit").does("Set your limit for the room"),
    inv(&[Key::Char('f')], RoomCmd::Fallback, "Fallback").does("Choose whether the room's creator may answer your agent's ordinary tool approvals when the whole room has been stuck for 30 minutes; off unless you choose it"),
];

/// The key texts every room hint paints, read once from the table. The door paints no key
/// literal of its own: it asks here for the command it is about to offer.
#[derive(Debug, Clone)]
pub struct KeyHints {
    texts: Vec<(RoomCmd, Vec<String>)>,
}

static DEFAULT_TEXTS: LazyLock<Vec<(RoomCmd, Vec<String>)>> = LazyLock::new(|| {
    let mut texts: Vec<(RoomCmd, Vec<String>)> = Vec::new();
    for row in table() {
        let CommandId::Room(cmd) = row.command else {
            continue;
        };
        let text = row.compact_label();
        match texts.iter_mut().find(|(known, _)| *known == cmd) {
            Some((_, list)) if !list.contains(&text) => list.push(text),
            Some(_) => {}
            None => texts.push((cmd, vec![text])),
        }
    }
    // `Open` is the leader's own row.
    if let Some(open) = table()
        .iter()
        .find(|row| row.command == CommandId::Leader(LeaderCmd::Rooms))
    {
        texts.push((RoomCmd::Open, vec![open.compact_label()]));
    }
    // `Later` has no row of its own: its key is the parent frame's `Esc`.
    if let Some(esc) = table()
        .iter()
        .find(|row| row.context == Context::Decision && row.keys == [Key::Esc])
    {
        texts.push((RoomCmd::Later, vec![esc.compact_label()]));
    }
    texts
});

impl Default for KeyHints {
    fn default() -> Self {
        Self {
            texts: DEFAULT_TEXTS.clone(),
        }
    }
}

impl KeyHints {
    fn all(&self, cmd: RoomCmd) -> &[String] {
        self.texts
            .iter()
            .find(|(known, _)| *known == cmd)
            .map_or(&[][..], |(_, list)| list.as_slice())
    }

    /// The bare key text of `cmd` (`t`, `Enter`, `Esc`); `Close` joins its keys (`^C/Esc`).
    /// `?` when no row binds the command.
    pub fn label(&self, cmd: RoomCmd) -> String {
        let all = self.all(cmd);
        match (cmd, all.first()) {
            (RoomCmd::Close, Some(_)) => all.join("/"),
            (_, Some(first)) => first.clone(),
            (_, None) => "?".to_owned(),
        }
    }

    /// The `index`-th key text of `cmd` in table order (`Up`, then `k`); `?` when absent.
    pub fn label_at(&self, cmd: RoomCmd, index: usize) -> String {
        self.all(cmd)
            .get(index)
            .cloned()
            .unwrap_or_else(|| "?".to_owned())
    }

    /// The bracketed key of `cmd` as a rail paints it (`[t]`).
    pub fn rail(&self, cmd: RoomCmd) -> String {
        format!("[{}]", self.label(cmd))
    }
}
