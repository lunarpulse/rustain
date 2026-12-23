//! S-THREAD · peer conversation rows (Story 26.3, slice 6): the thread frame's own keys on
//! both hosts. The frame owns every key while it is on top: typed text and the field edits go
//! to the active peer's draft, `Tab` moves between Reply and Delivery, `Left`/`Right` choose
//! the Delivery, `Enter` is a newline and a send is `Ctrl+X Enter` (never a bare `Enter`), `Esc`
//! parks the draft and leaves. Text is never a command; no row sends without a stated act.

use super::model::{Binding, CommandId, Context, Key, bind};
use super::table_overlay::OverlayCmd;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConversationCmd {
    /// `Esc`, `Ctrl+C`: park the draft and leave the frame.
    Park,
    /// `Tab`: Reply ⇄ Delivery.
    Field,
    /// `Left`/`Right` on the Delivery row.
    Previous,
    Next,
    /// `Enter`: a newline in the draft.
    Newline,
    /// `Ctrl+X Enter`: send once.
    Send,
    /// `Up`/`Down`: the ask a reply answers.
    OlderAsk,
    NewerAsk,
    /// `Backspace`.
    Erase,
}

const fn c(keys: &'static [Key], command: ConversationCmd, label: &'static str) -> Binding {
    bind(
        Context::PeerThread,
        keys,
        CommandId::Conversation(command),
        label,
    )
}

#[rustfmt::skip]
pub const ROWS: &[Binding] = &[
    c(&[Key::Esc], ConversationCmd::Park, "Park").does("Park the draft and return to the frame beneath; the draft is kept"),
    c(&[Key::Ctrl('c')], ConversationCmd::Park, "").does("Park the draft and return to the frame beneath without cancelling work"),
    c(&[Key::Tab], ConversationCmd::Field, "Delivery").does("Move between the Reply field and the Delivery row"),
    c(&[Key::Left], ConversationCmd::Previous, "Choose").does("Choose the previous Delivery (steer, queue, interrupt, hold) while the Delivery row has the keys"),
    c(&[Key::Right], ConversationCmd::Next, "Choose").does("Choose the next Delivery (steer, queue, interrupt, hold) while the Delivery row has the keys"),
    c(&[Key::Enter], ConversationCmd::Newline, "Newline").does("Insert a newline into the draft; Enter never sends"),
    c(&[Key::Ctrl('x'), Key::Enter], ConversationCmd::Send, "Send").does("Send the draft to this peer once, with the chosen Delivery; the peer's policy still decides"),
    c(&[Key::Up], ConversationCmd::OlderAsk, "Ask").does("Select the previous ask waiting for a reply as the reply's target"),
    c(&[Key::Down], ConversationCmd::NewerAsk, "Ask").does("Select the next ask waiting for a reply as the reply's target"),
    c(&[Key::Backspace], ConversationCmd::Erase, "Erase").does("Delete the last character of the draft"),
    bind(Context::PeerThread, &[Key::Ctrl('q')], CommandId::Overlay(OverlayCmd::QuitRequest), "Quit").does("Ask to quit without closing the conversation; the draft is kept"),
];
