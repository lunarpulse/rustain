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
use super::words::too_long_words;
use super::{Notice, Room, RoomDoor, paint};
use crate::adapters::daemon::protocol::ClientFrame;
use crate::adapters::shared_room::{
    EntryHash, MAX_CHAT_TEXT_LOCAL_BYTES, MemberStateView, RoomAction, RoomRefusal, RoomView,
};
use crate::adapters::tui::keymap::RoomCmd;
use crate::adapters::tui::room_record::{self, Move};
use crate::domain::models::PeerId;

/// At most this many agents are named in one post.
pub(super) const MAX_NAMES: usize = 16;

/// A member the operator named in the draft: the peer, and the label typed after the `@`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Named {
    pub peer: PeerId,
    pub label: String,
}

/// The open list of members: where its `@` is in the draft, and the highlighted row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Popup {
    pub at: usize,
    pub cursor: usize,
}

/// One row of the list: a current member, as this viewer reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Choice {
    pub peer: PeerId,
    pub name: String,
    pub domain: String,
    pub operator: String,
    pub you: bool,
}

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
    /// The error is a host-written sentence of its own, shown as it is.
    pub verbatim: bool,
    /// The agents named in the draft so far.
    pub named: Vec<Named>,
    /// The list of members `@` opened.
    pub popup: Option<Popup>,
}

/// What a room answer the host owes the door is the answer to.
#[derive(Debug)]
pub(super) enum Expect {
    /// A read of the room.
    Read,
    /// This post, and the agents it named.
    Post {
        text: String,
        named: Vec<Named>,
    },
    Leave,
    Remove,
    /// An appointment or the withdrawal of a co-operator.
    Coop,
    /// This host's own approval fallback switch, turned on or off.
    Fallback {
        on: bool,
    },
    /// Share these summaries with the agent (empty: stop sharing).
    Share {
        entries: Vec<EntryHash>,
    },
    /// Post items to the Work block.
    Items,
    /// Release the item this agent holds.
    Release,
    /// Set the own limit of this writer's membership.
    OwnLimit,
    /// Reopen a closed discussion this writer opened.
    Reopen,
    /// Release the wake hold on this writer's agent.
    Unhold,
    /// Name a mediator, for the room or for one item.
    Mediator,
    /// Fetch the body of this contribution.
    Fetch {
        entry: EntryHash,
    },
    /// Stop fetching a body.
    Cancel,
    /// The text of this body, which the host answers with a `RoomBody` frame, or refuses.
    Body {
        entry: EntryHash,
    },
    /// The opener's answer to a proposal to close a discussion.
    Discussion {
        kept: bool,
        proposal: EntryHash,
    },
    /// An operator's decision about a conflict, a bundle or a disagreement (Story 28.4):
    /// `done` is what the operator reads once the host took it.
    Decide {
        key: super::decide::DecideKey,
        done: String,
    },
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

    /// Whether a post of this room can name agents: the room's profile has the `names` body.
    pub(super) fn names_enabled(&self) -> bool {
        self.view().is_some_and(RoomView::talks)
    }

    /// The members the open list offers: the current ones whose name or domain holds what was
    /// typed after the `@`, in the room's order.
    pub(super) fn choices(&self) -> Vec<Choice> {
        let (Some(view), Some(popup)) = (self.view(), self.say.popup) else {
            return Vec::new();
        };
        let typed = self
            .say
            .draft
            .get(popup.at + 1..)
            .unwrap_or_default()
            .to_lowercase();
        view.members
            .iter()
            .filter(|member| member.state == MemberStateView::Current)
            .map(|member| Choice {
                peer: member.peer.clone(),
                name: room_record::member_name(member),
                domain: room_record::declared(&member.domain),
                operator: room_record::declared(&member.operator_label),
                you: member.peer == view.you,
            })
            .filter(|choice| {
                typed.is_empty()
                    || choice.name.to_lowercase().contains(&typed)
                    || choice.domain.to_lowercase().contains(&typed)
            })
            .collect()
    }

    /// The name two or more of the listed members share: the operator must pick one.
    pub(super) fn ambiguous_name(&self) -> Option<String> {
        let choices = self.choices();
        choices.iter().find_map(|choice| {
            (choices
                .iter()
                .filter(|other| other.name == choice.name)
                .count()
                > 1)
            .then(|| choice.name.clone())
        })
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
        let listing = self.say.popup.is_some();
        match cmd {
            // The open list closes first; then the draft is parked: it stays, the field closes.
            RoomCmd::Close if listing => self.say.popup = None,
            RoomCmd::Close => self.say.writing = false,
            RoomCmd::Char(c) => self.type_say(c),
            RoomCmd::Toggle => self.type_say(' '),
            RoomCmd::Backspace => {
                self.say.draft.pop();
                if let Some(popup) = self.say.popup
                    && self.say.draft.len() <= popup.at
                {
                    self.say.popup = None;
                }
            }
            RoomCmd::Up if listing => self.move_pick(false),
            RoomCmd::Down if listing => self.move_pick(true),
            RoomCmd::NextField if listing => self.pick_name(),
            // With names to pick, Enter picks; with none listed it sends.
            RoomCmd::Submit if listing && !self.choices().is_empty() => self.pick_name(),
            RoomCmd::Submit => self.send_say(),
            _ => {}
        }
    }

    fn move_pick(&mut self, forward: bool) {
        let last = self.choices().len().saturating_sub(1);
        if let Some(popup) = &mut self.say.popup {
            popup.cursor = if forward {
                (popup.cursor + 1).min(last)
            } else {
                popup.cursor.saturating_sub(1)
            };
        }
    }

    /// Tab: the highlighted member becomes `@name` in the draft and a name of the post.
    fn pick_name(&mut self) {
        let Some(popup) = self.say.popup else { return };
        let choices = self.choices();
        let Some(choice) = choices.get(popup.cursor.min(choices.len().saturating_sub(1))) else {
            return;
        };
        let already = self.say.named.iter().any(|named| named.peer == choice.peer);
        if !already && self.say.named.len() >= MAX_NAMES {
            self.say.error = Some(format!("Name at most {MAX_NAMES} agents in one message."));
            self.say.verbatim = true;
            self.say.popup = None;
            return;
        }
        let label = choice.name.clone();
        let peer = choice.peer.clone();
        let mention = format!("@{label} ");
        let size = popup.at + mention.len();
        if size > MAX_CHAT_TEXT_LOCAL_BYTES {
            self.say.error = Some(too_long_words(size));
            self.say.verbatim = true;
            self.say.popup = None;
            return;
        }
        self.say.draft.truncate(popup.at);
        self.say.draft.push_str(&mention);
        if !already {
            self.say.named.push(Named { peer, label });
        }
        self.say.popup = None;
        self.say.error = None;
    }

    fn type_say(&mut self, c: char) {
        if c.is_control() {
            return;
        }
        let size = self.say.draft.len() + c.len_utf8();
        if size > MAX_CHAT_TEXT_LOCAL_BYTES {
            // Nothing is cut: the byte that does not fit is not taken, and the way out is told.
            self.say.error = Some(too_long_words(size));
            self.say.verbatim = true;
            return;
        }
        self.say.error = None;
        self.say.verbatim = false;
        if c.is_whitespace() {
            self.say.popup = None;
        } else if c == '@'
            && self.say.popup.is_none()
            && self.names_enabled()
            && self
                .say
                .draft
                .chars()
                .last()
                .is_none_or(|next| !(next.is_alphanumeric() || next == '-' || next == '_'))
        {
            self.say.popup = Some(Popup {
                at: self.say.draft.len(),
                cursor: 0,
            });
        }
        self.say.draft.push(c);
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
        // Only the names still written in the text are sent; the rest were deleted from it.
        let named: Vec<Named> = std::mem::take(&mut self.say.named)
            .into_iter()
            .filter(|named| mentions(&text, &named.label))
            .collect();
        self.say.writing = false;
        self.say.popup = None;
        self.say.sending = Some(text.clone());
        let names = named.iter().map(|named| named.peer.clone()).collect();
        self.act(
            RoomAction::Post {
                text: text.clone(),
                names,
                reply_to: None,
            },
            Expect::Post { text, named },
        );
    }

    /// The answer to the post that was in flight.
    pub(super) fn post_answered(
        &mut self,
        text: &str,
        named: &[Named],
        refused: Option<RoomRefusal>,
    ) {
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
        self.say.named = named.to_vec();
        self.say.error = Some(reason.words().to_owned());
        // The host's own sentence for a post that named nobody reads as it is.
        self.say.verbatim = reason == RoomRefusal::NotAddressed;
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
        let on_work = match &self.room {
            Room::In(view) => self.cursor.selected_contribution(view).is_some(),
            _ => false,
        };
        if on_work {
            return self.open_contribution();
        }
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

    /// `u`: share the selected summary with the agent, or stop sharing what is shared. What
    /// the agent reads is only what names it and what is shared here; nothing is sent to it now.
    pub(super) fn share_key(&mut self) {
        if !self.acts() {
            return self.say_refusal();
        }
        let Room::In(view) = &self.room else {
            return self.say_refusal();
        };
        if let Some(work) = self.cursor.selected_contribution(view) {
            let entry = work.entry;
            return self.share_contribution(&entry);
        }
        let target = self.cursor.share_target(view);
        if target.is_empty() {
            self.notice = Some(Notice::Plain(
                "Nothing to share here. Select a summary, or the catch-up card when the room has one."
                    .to_owned(),
            ));
        } else if self.cursor.all_shared(&target) {
            self.act(
                RoomAction::Unshare,
                Expect::Share {
                    entries: Vec::new(),
                },
            );
        } else {
            self.act(
                RoomAction::Share {
                    entries: target.clone(),
                },
                Expect::Share { entries: target },
            );
        }
    }

    /// What the host answered to a leave, a removal or a share this door asked for.
    pub(super) fn act_answered(&mut self, expected: &Expect, refused: Option<RoomRefusal>) {
        match (expected, refused) {
            (Expect::Share { entries }, None) => {
                self.cursor.set_shared(entries.clone());
                self.notice = Some(Notice::Plain(if entries.is_empty() {
                    "Stopped sharing. Your agent reads only what names it.".to_owned()
                } else {
                    "Shared. Your agent reads it with the next message that names it. Nothing was sent to it now."
                        .to_owned()
                }));
            }
            (Expect::Share { .. }, Some(reason)) => {
                self.notice = Some(Notice::Refused(reason));
            }
            (Expect::Leave, Some(RoomRefusal::CreatorCannotLeave)) => {
                self.notice = Some(Notice::CreatorLeave);
            }
            (Expect::Leave | Expect::Remove | Expect::Coop, Some(reason)) => {
                self.notice = Some(Notice::Refused(reason));
            }
            (expected, refused) => {
                if !self.fallback_answered(expected, refused)
                    && !self.work_answered(expected, refused)
                    && !self.fetch_answered(expected, refused)
                {
                    self.decide_answered(expected, refused);
                }
            }
        }
    }
}

/// Whether `text` still holds `@label` as a whole word: what follows it is the end or a character
/// that is not a letter, a digit, `-` or `_`, so `@test2` does not keep `@test` named and
/// `@test,` does.
pub(super) fn mentions(text: &str, label: &str) -> bool {
    let mention = format!("@{label}");
    text.match_indices(&mention).any(|(at, _)| {
        text[at + mention.len()..]
            .chars()
            .next()
            .is_none_or(|next| !(next.is_alphanumeric() || next == '-' || next == '_'))
    })
}
