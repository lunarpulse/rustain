//! The share door's rows (Story 26.4, slice S1): the writer's frame for guest links.
//!
//! `/share` opens it in an attached client. It owns every key while it is on top, like the
//! room door: no Global, leader or window row reaches it except `Ctrl+X` and the quit guard,
//! declared here. A row that acts is unavailable in a read-only client, which sees the links
//! without its actions. The door opens only from the `/share` command, so no row of it is a
//! leader chord.

use super::model::{AvailCtx, Availability, Binding, CommandId, Context, Key, bind};
use super::table::GlobalCmd;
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

/// Why an acting row is dead in a client that only watches.
pub const READ_ONLY: &str = "This client only watches. Another client holds the writer, so the links are shown without actions.";

fn writer_only(c: &AvailCtx) -> Availability {
    if c.read_only {
        Availability::Unavailable(READ_ONLY)
    } else {
        Availability::Available
    }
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
    s(&[Key::Char('r')], ShareCmd::Refresh, "Refresh").does("Read the state of sharing and its links again"),
    bind(Context::ShareDoor, &[Key::Ctrl('x')], CommandId::Global(GlobalCmd::OpenLeader), "menu").attached().does("Open the menu above the share door"),
    bind(Context::ShareDoor, &[Key::Ctrl('q')], CommandId::Overlay(OverlayCmd::QuitRequest), "Quit").attached().does("Ask to quit without closing the share door"),
];
