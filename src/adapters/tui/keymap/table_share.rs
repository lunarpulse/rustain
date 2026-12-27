//! The share door's rows (Story 26.4, slice S1): the writer's frame for guest links.
//!
//! `/share` opens it in an attached client. It owns every key while it is on top, like the
//! room door: no Global, leader or window row reaches it except `Ctrl+X` and the quit guard,
//! declared here. A row that acts is unavailable in a read-only client, which sees the links
//! without its actions. The door opens only from the `/share` command, so no row of it is a
//! leader chord.

use super::model::{AvailCtx, Availability, Binding, CommandId, Context, Key, bind};
use super::resolve::table;
use super::table::GlobalCmd;
use super::table_card::CardCmd;
use super::table_overlay::OverlayCmd;

/// What a share-door key asks the door to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShareCmd {
    /// `Esc`, `Ctrl+C`: close the door, which forgets any link it showed.
    Close,
    /// `t`: turn sharing on in the operator's settings.
    TurnOn,
    /// `T`: turn sharing off.
    TurnOff,
    /// `v`: mint a link that lets the other host read this session.
    MintView,
    /// `c`: mint a link that lets the other host read and steer this session.
    MintControl,
    /// `d`: choose whether the next control link may also answer ordinary dialogs.
    Dialogs,
    /// `Up`, `k`: select the previous link.
    Up,
    /// `Down`, `j`: select the next link.
    Down,
    /// `x`: revoke the selected link (twice: the second press confirms).
    Revoke,
    /// `y`: copy the link just minted.
    Copy,
    /// `r`: read the state again.
    Refresh,
}

/// What a key of the session reader asks it to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReaderCmd {
    /// `Esc`, `Ctrl+C`: close the reader and tell the daemon.
    Close,
    /// `Up`, `k`: scroll back one line.
    Up,
    /// `Down`, `j`: scroll forward one line.
    Down,
    /// `PgUp`: scroll back a page.
    PageUp,
    /// `PgDn`: scroll forward a page.
    PageDown,
    /// `Home`: the oldest row kept.
    Top,
    /// `End`: the newest row, and follow the live feed again.
    Bottom,
    /// `r`: ask again after a failed first load, or reconnect now after a break.
    Retry,
    /// `d`: open the oldest dialog the host's agent waits on (a control link with the dialogs
    /// option).
    Decide,
    /// `s`: write to the watched session in the Say field (a control link only).
    Say,
    /// `x`: ask to stop the turn the agent is running now (a control link only).
    Stop,
    /// `y`: confirm the stop asked for.
    ConfirmStop,
    /// `Enter` in the Say field: send the text.
    SaySend,
    /// `Esc` in the Say field: park the draft and return to reading.
    SayPark,
    /// `Tab` in the Say field: choose when the watched agent reads it.
    Delivery,
    /// `Backspace` in the Say field.
    Backspace,
}

/// Why an acting row is dead in a client that only watches.
pub const READ_ONLY: &str = "This client only watches. Another client holds the writer, so links cannot be listed or changed here.";

fn writer_only(c: &AvailCtx) -> Availability {
    if c.read_only {
        Availability::Unavailable(READ_ONLY)
    } else {
        Availability::Available
    }
}

/// The key text of the row that binds `command` in `context` and has a label of its own: the
/// first row of a command with two keys is often the unlabelled `Ctrl+C` alias.
#[must_use]
pub fn labelled_key(context: Context, command: CommandId) -> String {
    table()
        .iter()
        .find(|row| row.context == context && row.command == command && !row.label.is_empty())
        .map_or_else(|| "?".to_owned(), |row| row.compact_label())
}

const fn q(keys: &'static [Key], cmd: CardCmd, label: &'static str) -> Binding {
    bind(Context::ServerQuestion, keys, CommandId::Card(cmd), label).attached()
}

const fn y(keys: &'static [Key], cmd: ReaderCmd, label: &'static str) -> Binding {
    bind(Context::ShareSay, keys, CommandId::Reader(cmd), label).attached()
}

const fn r(keys: &'static [Key], cmd: ReaderCmd, label: &'static str) -> Binding {
    bind(Context::ShareReader, keys, CommandId::Reader(cmd), label).attached()
}

const fn s(keys: &'static [Key], cmd: ShareCmd, label: &'static str) -> Binding {
    bind(Context::ShareDoor, keys, CommandId::Share(cmd), label).attached()
}

#[rustfmt::skip]
pub const ROWS: &[Binding] = &[
    s(&[Key::Ctrl('c')], ShareCmd::Close, "").does("Close the share door and return to the session; a link it showed is forgotten and cannot be shown again"),
    s(&[Key::Esc], ShareCmd::Close, "Back").does("Close the share door and return to the session; a link it showed is forgotten and cannot be shown again"),
    s(&[Key::Char('t')], ShareCmd::TurnOn, "Turn on").avail(writer_only).does("Turn sharing on in your own settings; nothing is shared until you mint a link"),
    s(&[Key::Char('T')], ShareCmd::TurnOff, "Turn off").avail(writer_only).does("Turn sharing off: every link ends and the other host sees the session end"),
    s(&[Key::Char('v')], ShareCmd::MintView, "View link").avail(writer_only).does("Mint a link that lets one paired host read this session; the link is shown once"),
    s(&[Key::Char('w')], ShareCmd::MintControl, "Control link").avail(writer_only).does("Mint a link that lets one paired host read and steer this session; the link is shown once"),
    s(&[Key::Char('d')], ShareCmd::Dialogs, "Dialogs").avail(writer_only).does("Choose whether the next control link may also answer ordinary permission dialogs; consent and elevated decisions are never shared"),
    s(&[Key::Up], ShareCmd::Up, "Select").does("Select the previous link"),
    s(&[Key::Char('k')], ShareCmd::Up, "").does("Select the previous link"),
    s(&[Key::Down], ShareCmd::Down, "Select").does("Select the next link"),
    s(&[Key::Char('j')], ShareCmd::Down, "").does("Select the next link"),
    s(&[Key::Char('x')], ShareCmd::Revoke, "Revoke").avail(writer_only).does("Revoke the selected link and no other; press again to confirm"),
    s(&[Key::Char('y')], ShareCmd::Copy, "Copy").does("Copy the link just minted to the clipboard of this terminal; it is never written to a file"),
    s(&[Key::Char('r')], ShareCmd::Refresh, "Refresh").avail(writer_only).does("Read the state of sharing and its links again"),
    bind(Context::ShareDoor, &[Key::Ctrl('x')], CommandId::Global(GlobalCmd::OpenLeader), "menu").attached().does("Open the menu above the share door"),
    bind(Context::ShareDoor, &[Key::Ctrl('q')], CommandId::Overlay(OverlayCmd::QuitRequest), "Quit").attached().does("Ask to quit without closing the share door"),
    // ── the session reader: a paired host's session, read here ──
    r(&[Key::Ctrl('c')], ReaderCmd::Close, "").does("Close the reader and return to your own session; the other host is told you left"),
    r(&[Key::Esc], ReaderCmd::Close, "Close").does("Close the reader and return to your own session; the other host is told you left"),
    r(&[Key::Up], ReaderCmd::Up, "Scroll").does("Scroll back one line; the reader stops following the live feed"),
    r(&[Key::Char('k')], ReaderCmd::Up, "").does("Scroll back one line; the reader stops following the live feed"),
    r(&[Key::Down], ReaderCmd::Down, "").does("Scroll forward one line"),
    r(&[Key::Char('j')], ReaderCmd::Down, "").does("Scroll forward one line"),
    r(&[Key::PageUp], ReaderCmd::PageUp, "Page").does("Scroll back one page"),
    r(&[Key::PageDown], ReaderCmd::PageDown, "").does("Scroll forward one page"),
    r(&[Key::Home], ReaderCmd::Top, "Oldest").does("Jump to the oldest row the reader kept"),
    r(&[Key::End], ReaderCmd::Bottom, "Latest").does("Jump to the newest row and follow the live feed again"),
    r(&[Key::Char('s')], ReaderCmd::Say, "Say").avail(writer_only).does("Write to the watched session in the Say field (a control link only); the host's own policy still decides what happens to it"),
    r(&[Key::Char('x')], ReaderCmd::Stop, "Stop").avail(writer_only).does("Ask to stop the turn the watched agent is running now (a control link only); nothing stops until you confirm"),
    r(&[Key::Char('y')], ReaderCmd::ConfirmStop, "Confirm").avail(writer_only).does("Confirm the stop you asked for: it ends only the turn that was running when you asked, and does nothing if that turn is over"),
    r(&[Key::Char('d')], ReaderCmd::Decide, "Decide").avail(writer_only).does("Open the oldest dialog of the host's agent that waits for your answer (a control link with the dialogs option); the exact call is shown to you alone"),
    r(&[Key::Char('r')], ReaderCmd::Retry, "Retry").avail(writer_only).does("Ask again after a failed first load, or reconnect now after a break; the reader keeps what it already shows"),
    bind(Context::ShareReader, &[Key::Ctrl('x')], CommandId::Global(GlobalCmd::OpenLeader), "menu").attached().does("Open the menu above the reader"),
    bind(Context::ShareReader, &[Key::Ctrl('q')], CommandId::Overlay(OverlayCmd::QuitRequest), "Quit").attached().does("Ask to quit without closing the reader"),
    // ── the Say field of a control link: printable keys are text ──
    y(&[Key::Ctrl('c')], ReaderCmd::SayPark, "").does("Park the draft and return to reading; the draft is kept"),
    y(&[Key::Esc], ReaderCmd::SayPark, "Park").does("Park the draft and return to reading; the draft is kept"),
    y(&[Key::Enter], ReaderCmd::SaySend, "Send").avail(writer_only).does("Send the text to the watched session through your paired conversation; it is handed over, not delivered, and its receipt shows above"),
    y(&[Key::Tab], ReaderCmd::Delivery, "Delivery").does("Choose when the watched agent reads it: at its next step, after its current turn, or by interrupting (which its host must separately allow)"),
    y(&[Key::Backspace], ReaderCmd::Backspace, "").does("Delete the last character of the draft"),
    bind(Context::ShareSay, &[Key::Ctrl('x')], CommandId::Global(GlobalCmd::OpenLeader), "menu").attached().does("Open the menu above the Say field"),
    bind(Context::ShareSay, &[Key::Ctrl('q')], CommandId::Overlay(OverlayCmd::QuitRequest), "Quit").attached().does("Ask to quit without parking the draft"),
    // ── a server question offered to a control link: pick one of the offered answers ──
    q(&[Key::Up], CardCmd::Up, "Select").does("Select the previous offered answer"),
    q(&[Key::Char('k')], CardCmd::Up, "").does("Select the previous offered answer"),
    q(&[Key::Down], CardCmd::Down, "").does("Select the next offered answer"),
    q(&[Key::Char('j')], CardCmd::Down, "").does("Select the next offered answer"),
    q(&[Key::Enter], CardCmd::Confirm, "Choose").avail(writer_only).does("Answer with the selected offered answer: it is sent as the server's own id for it, and the card closes when the host says the dialog is over"),
];
