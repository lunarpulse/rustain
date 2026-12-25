//! What the operator does in a room beyond reading it (Story 28.1, slice 8): the Say draft,
//! leaving, removing a member, and the selection and Details of the record.
//!
//! The Say draft is the room's own. It is not the composer's draft: it lives in the door, so it
//! survives closing the door and the composer never sees it. Sending takes the text out of the
//! draft and puts it in flight; one send is in flight at a time, so a second press sends
//! nothing. The host answers each room frame in order, so the answer to a post is the next
//! room answer after it ([`Expect`]); a refusal puts the text back in the draft with the
//! reason, a view clears it.
//!
//! Leaving and removing ask first (a card in the Needs-you queue says what is lost and what
//! the others see); only the card's `y` sends the frame.

use super::lifecycle::{self, Succession};
use super::{Notice, Room, RoomDoor, paint};
use crate::adapters::daemon::protocol::ClientFrame;
use crate::adapters::shared_room::{
    MAX_CHAT_TEXT_LOCAL_BYTES, MemberStateView, RoomAction, RoomRefusal, RoomView,
};
use crate::adapters::tui::keymap::RoomCmd;
use crate::adapters::tui::room_record::Move;
use crate::domain::models::PeerId;

/// The operator's text for the room, apart from the composer's.
#[derive(Debug, Default)]
pub(super) struct Say {
    pub draft: String,
    /// The Say field is open and takes the typed text.
    pub writing: bool,
    /// The text of the post that is on its way.
    pub sending: Option<String>,
    /// Why the last post was refused, until the next one is typed.
    pub error: Option<String>,
}

/// What a room answer the host owes the door is the answer to.
#[derive(Debug)]
pub(super) enum Expect {
    /// A read of the room.
    Read,
    /// This post.
    Post(String),
    Leave,
    Remove,
    /// An appointment or the withdrawal of a co-operator.
    Coop,
}

/// A change the operator asked for that waits for its confirmation card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    /// Turn rooms off.
    TurnOff,
    /// Leave the room.
    Leave,
    /// The creator leaves for good, naming a successor or none (the room is archived).
    LeaveForGood(Succession),
    /// Remove this member from the room.
    Remove(PeerId),
}

impl RoomDoor {
    /// The room this session is in, if the daemon said so.
    pub(super) fn view(&self) -> Option<&RoomView> {
        match &self.room {
            Room::In(view) => Some(view),
            _ => None,
        }
    }

    /// Whether this agent is a current member of a room that is open, and this client may act
    /// for it.
    pub(super) fn acts(&self) -> bool {
        self.writer
            && self.view().is_some_and(|view| {
                lifecycle::active(view)
                    && view.audience != crate::adapters::shared_room::ViewAudience::Observer
                    && view
                        .members
                        .iter()
                        .any(|m| m.peer == view.you && m.state == MemberStateView::Current)
            })
    }

    pub(super) fn say_refusal(&mut self) {
        self.notice = Some(Notice::Refused(match self.view() {
            None => RoomRefusal::NotInRoom,
            Some(_) if !self.writer => RoomRefusal::NotWriter,
            Some(_) => RoomRefusal::NotCurrentMember,
        }));
    }

    /// Read the room again, and expect the answer.
    pub(super) fn read_room(&mut self) -> ClientFrame {
        self.expect.push_back(Expect::Read);
        ClientFrame::GetRoom
    }

    pub(super) fn act(&mut self, action: RoomAction, expect: Expect) {
        self.expect.push_back(expect);
        self.outbox.push(ClientFrame::RoomAct { action });
    }

    /// `r`: open the Say field on the draft there is.
    pub(super) fn start_say(&mut self) {
        if self.acts() {
            self.say.writing = true;
            self.say.error = None;
            self.notice = None;
        } else {
            self.say_refusal();
        }
    }

    /// One key while the Say field is open.
    pub(super) fn say_key(&mut self, cmd: RoomCmd) {
        match cmd {
            // Park the draft: it stays, the field closes.
            RoomCmd::Close => self.say.writing = false,
            RoomCmd::Char(c) => self.type_say(c),
            RoomCmd::Toggle => self.type_say(' '),
            RoomCmd::Backspace => {
                self.say.draft.pop();
            }
            RoomCmd::Submit => self.send_say(),
            _ => {}
        }
    }

    fn type_say(&mut self, c: char) {
        if !c.is_control() && self.say.draft.len() + c.len_utf8() <= MAX_CHAT_TEXT_LOCAL_BYTES {
            self.say.draft.push(c);
            self.say.error = None;
        }
    }

    /// Send the draft once. An empty draft sends nothing and says so; a post already on its way
    /// is not sent twice.
    fn send_say(&mut self) {
        if self.say.sending.is_some() {
            return;
        }
        if self.say.draft.trim().is_empty() {
            self.notice = Some(Notice::Plain("There is nothing to send yet.".to_owned()));
            return;
        }
        if !self.acts() {
            self.say.writing = false;
            self.say_refusal();
            return;
        }
        let text = std::mem::take(&mut self.say.draft);
        self.say.writing = false;
        self.say.sending = Some(text.clone());
        self.act(RoomAction::Post { text: text.clone() }, Expect::Post(text));
    }

    /// The answer to the post that was in flight.
    pub(super) fn post_answered(&mut self, text: &str, refused: Option<RoomRefusal>) {
        self.say.sending = None;
        let Some(reason) = refused else {
            self.say.error = None;
            return;
        };
        // The text comes back; what was typed since stays after it.
        let typed = std::mem::take(&mut self.say.draft);
        self.say.draft = if typed.is_empty() {
            text.to_owned()
        } else {
            format!("{text}\n{typed}")
        };
        self.say.error = Some(reason.words().to_owned());
    }

    /// `L`: ask before leaving. A creator of a room that knows succession names a successor
    /// first; a creator of an older room cannot leave here, and is told.
    pub(super) fn ask_leave(&mut self) {
        if self.ask_leave_for_good() {
            return;
        }
        let creator = self
            .view()
            .is_some_and(|view| view.members.iter().any(|m| m.creator && m.peer == view.you));
        if creator {
            self.notice = Some(Notice::CreatorLeave);
        } else if self.can_leave() {
            self.ask = Some(Ask::Leave);
        } else {
            self.say_refusal();
        }
    }

    /// `x`: ask before removing the selected member.
    pub(super) fn ask_remove(&mut self) {
        let Some(view) = self.view() else {
            return self.say_refusal();
        };
        let you_create = lifecycle::manager(view);
        let not_manager = if self.succession_known(view) {
            RoomRefusal::NotCreatorOrCoop
        } else {
            RoomRefusal::NotCreator
        };
        let target = if self.members_open {
            paint::removable(view, self.selected)
        } else {
            None
        };
        if let Some(notice) = self.manage_notice().filter(|_| self.acts() && you_create) {
            self.notice = Some(notice);
            return;
        }
        let notice = match (self.acts(), you_create, target) {
            (true, true, Some(peer)) => {
                self.ask = Some(Ask::Remove(peer));
                return;
            }
            (true, false, _) => Notice::Refused(not_manager),
            (true, true, None) => Notice::Plain(
                "Open the members block and select the member to remove. The creator cannot be removed."
                    .to_owned(),
            ),
            (false, ..) => Notice::Refused(if self.writer {
                RoomRefusal::NotCurrentMember
            } else {
                RoomRefusal::NotWriter
            }),
        };
        self.notice = Some(notice);
    }

    /// Whether this client may act for a current member of the room it holds.
    pub(crate) fn can_act(&self) -> bool {
        self.acts()
    }

    /// `target` as a card names it: its declared name and operator, and that you introduced it,
    /// when it is a current member the creator may remove.
    pub(crate) fn member_label(&self, target: &PeerId) -> Option<String> {
        let view = self.view()?;
        let member = view
            .members
            .iter()
            .find(|member| member.peer == *target && member.state == MemberStateView::Current)?;
        let mut tags = vec![crate::adapters::tui::room_record::declared(
            &member.operator_label,
        )];
        if member.introduced_by.as_ref() == Some(&view.you) {
            tags.push("introduced by you".to_owned());
        }
        Some(format!(
            "{} ({})",
            crate::adapters::tui::room_record::member_name(member),
            tags.join(", ")
        ))
    }

    /// The confirmation card was answered yes: send the leave.
    pub(crate) fn send_leave(&mut self) {
        if self.can_leave() {
            self.act(RoomAction::Leave, Expect::Leave);
        }
    }

    /// The confirmation card was answered yes: send the removal.
    pub(crate) fn send_remove(&mut self, target: PeerId) {
        if self.acts() {
            self.act(RoomAction::Remove { target }, Expect::Remove);
        }
    }

    /// A change that waits for its card, once.
    pub(crate) fn take_ask(&mut self) -> Option<Ask> {
        self.ask.take()
    }

    /// `j` and `k` on the record.
    pub(super) fn move_entry(&mut self, direction: Move) {
        if let Room::In(view) = &self.room {
            self.cursor.select(view, direction);
        }
    }

    /// `d`: open or close the Details of the selected post.
    pub(super) fn toggle_details(&mut self) {
        let done = match &self.room {
            Room::In(view) => self.cursor.toggle_details(view),
            _ => false,
        };
        if !done {
            self.notice = Some(Notice::Plain(
                "Select a message first: there is none to show details for.".to_owned(),
            ));
        }
    }

    /// `Enter` on the record: fold or open the catch-up card; a post has nothing to open.
    pub(super) fn open_selected(&mut self) {
        let done = match &self.room {
            Room::In(view) => self.cursor.toggle_card(view),
            _ => false,
        };
        if !done {
            self.notice = Some(Notice::Plain(
                "Nothing to open on this entry. Details shows more of a message.".to_owned(),
            ));
        }
    }

    /// The reader leaves the record: what is in it now is no longer new.
    pub(super) fn looked(&mut self) {
        if let Room::In(view) = &self.room {
            self.cursor.looked_now(view);
        }
    }

    /// What the host answered to a leave or a removal this door asked for.
    pub(super) fn act_answered(&mut self, expected: &Expect, refused: Option<RoomRefusal>) {
        match (expected, refused) {
            (Expect::Leave, Some(RoomRefusal::CreatorCannotLeave)) => {
                self.notice = Some(Notice::CreatorLeave);
            }
            (Expect::Leave | Expect::Remove | Expect::Coop, Some(reason)) => {
                self.notice = Some(Notice::Refused(reason));
            }
            _ => {}
        }
    }
}
