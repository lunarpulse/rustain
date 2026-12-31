//! The room after its creator (Story 28.8): co-operators, the Actions list, the state bands,
//! the creator's leave with a successor, and the read-only copies.
//!
//! Everything here reads the view the host sent and nothing else: who holds which role, the
//! phase of the room, whether the viewer acts for an absent creator, the removals the fold
//! restored. A band is a sentence about the record or about presence; none of it grants the
//! door anything, and every act is asked of the host, which judges it on its own copy.

use super::paint::{self, MemberRow, Sheet};
use super::say::{Ask, Expect};
use super::words::{inert, wrap};
use super::{Notice, Room, RoomDoor, Toast};
use crate::adapters::shared_room::{
    MemberStateView, MemberView, PhaseView, RoomAction, RoomView, Standing, ViewAudience,
    has_attendance,
};
use crate::adapters::tui::keymap::KeyHints;
use crate::adapters::tui::keymap::table_room::RoomCmd;
use crate::domain::models::PeerId;

/// One way out of the creator's leave: a current member to take over, or none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuccessorOption {
    /// `None`: nobody takes over and the room becomes a read-only archive.
    pub peer: Option<PeerId>,
    pub who: String,
    pub note: String,
}

/// The list the creator chooses from, with the row in focus and the row chosen. Nothing is
/// chosen until the operator says so: leaving never picks for them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Succession {
    pub options: Vec<SuccessorOption>,
    pub cursor: usize,
    pub chosen: Option<usize>,
}

impl Succession {
    /// Every current member but the viewer, then the way to name nobody.
    fn of(view: &RoomView) -> Self {
        let mut options: Vec<SuccessorOption> = view
            .members
            .iter()
            .filter(|member| member.state == MemberStateView::Current && member.peer != view.you)
            .map(|member| SuccessorOption {
                peer: Some(member.peer.clone()),
                who: paint::name_of(member),
                note: format!(
                    "{}, {}",
                    paint::operator_of(member),
                    if member.coop { "co-operator" } else { "member" }
                ),
            })
            .collect();
        options.push(SuccessorOption {
            peer: None,
            who: "No successor".to_owned(),
            note: "archive the room".to_owned(),
        });
        Self {
            options,
            cursor: 0,
            chosen: None,
        }
    }

    pub fn up(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn down(&mut self) {
        self.cursor = (self.cursor + 1).min(self.options.len().saturating_sub(1));
    }

    /// Choose the row in focus.
    pub fn choose(&mut self) {
        self.chosen = Some(self.cursor);
    }

    /// What was chosen: `Some(None)` is "no successor".
    #[must_use]
    pub fn successor(&self) -> Option<Option<PeerId>> {
        self.chosen
            .and_then(|at| self.options.get(at))
            .map(|option| option.peer.clone())
    }
}

/// Whether the room is open to acts: not archived and not ended.
pub(super) fn active(view: &RoomView) -> bool {
    matches!(view.phase, PhaseView::Active)
}

/// The default of the door's question "does a room of this version have co-operators, a
/// successor and an archive": the host's own answer, from the profile.
pub(super) fn profile_has_attendance(version: u16) -> bool {
    has_attendance(version)
}

fn current<'a>(view: &'a RoomView, peer: &PeerId) -> Option<&'a MemberView> {
    view.members
        .iter()
        .find(|member| member.peer == *peer && member.state == MemberStateView::Current)
}

/// Whether the viewer holds the creator's authority now.
pub(super) fn you_create(view: &RoomView) -> bool {
    current(view, &view.you).is_some_and(|member| member.creator)
}

/// Whether the viewer is a co-operator now.
pub(super) fn you_coop(view: &RoomView) -> bool {
    current(view, &view.you).is_some_and(|member| member.coop)
}

/// The creator or a co-operator: the two who invite and remove.
pub(super) fn manager(view: &RoomView) -> bool {
    you_create(view) || you_coop(view)
}

fn unattended(view: &RoomView) -> bool {
    matches!(view.standing, Standing::Unattended)
}

/// Whether this host watched the member fail to answer. The host lists nobody for a room of a
/// profile without attendance, so a room of an older version never shows it.
pub(super) fn unreachable(view: &RoomView, member: &MemberView) -> bool {
    member.state == MemberStateView::Current
        && member.peer != view.you
        && view.unreachable.contains(&member.peer)
}

/// The member who holds (or last held) the creator's authority.
fn creator_of(view: &RoomView) -> Option<&MemberView> {
    view.members
        .iter()
        .filter(|member| member.creator)
        .max_by_key(|member| member.state == MemberStateView::Current)
}

fn creator_name(view: &RoomView) -> String {
    creator_of(view).map_or_else(|| "The creator".to_owned(), paint::operator_of)
}

/// The sentence the right edge of the title row carries for a room that is closed.
pub(super) fn closed_word(view: &RoomView) -> Option<&'static str> {
    match view.phase {
        PhaseView::Active => None,
        PhaseView::Archived { .. } => Some("archived"),
        PhaseView::Ended => Some("ended"),
    }
}

/// The band rows of the room: acting, unattended, archived or ended, and what was restored.
pub(super) fn band_rows(view: &RoomView, width: usize) -> Vec<String> {
    let creator = creator_name(view);
    let mut rows: Vec<String> = Vec::new();
    match view.phase {
        PhaseView::Archived { .. } => {
            rows.extend(wrap(
                &format!("Archived: {creator} left without a successor. This room is read-only."),
                width,
            ));
            rows.extend(wrap(
                "Pending invites were void when the room was archived.",
                width,
            ));
        }
        PhaseView::Ended => rows.extend(wrap(
            "Ended: no members remain. Your copy of the record is read-only.",
            width,
        )),
        PhaseView::Active => match view.standing {
            Standing::Unattended => rows.extend(wrap(
                &format!(
                    "Unattended: {creator} (creator) is not reachable from here, and no co-operator is. Invites and removals wait until {creator} is back."
                ),
                width,
            )),
            Standing::Acting => rows.extend(wrap(
                &format!(
                    "Acting: {creator} (creator) is not reachable from here. {}",
                    if view.members.iter().any(|m| m.peer == view.you && m.coop) {
                        "You act for the room."
                    } else {
                        "A co-operator acts for the room."
                    }
                ),
                width,
            )),
            Standing::Normal => {}
        },
    }
    for restored in &view.restored {
        let name_of = |peer: &PeerId| {
            view.members
                .iter()
                .find(|member| member.peer == *peer)
                .map_or_else(|| "A member".to_owned(), paint::operator_of)
        };
        rows.extend(wrap(
            &format!(
                "Restored: the removal of {} was void. {} (co-operator) made it while {creator} withdrew that role at the same time.",
                name_of(&restored.member),
                name_of(&restored.removed_by),
            ),
            width,
        ));
    }
    rows
}

/// The note a member row carries for the role it holds below the creator.
pub(super) fn role_note(member: &MemberView) -> Option<&'static str> {
    (member.coop && !member.creator).then_some("co-operator")
}

/// What `o` does on the selected row: the member and whether the role is made (`true`) or
/// withdrawn. Only the creator, only on a current member that is not the creator.
pub(super) fn coop_target(view: &RoomView, selected: usize) -> Option<(PeerId, bool)> {
    if !you_create(view) {
        return None;
    }
    match paint::member_rows(view).into_iter().nth(selected)? {
        MemberRow::Member(member)
            if member.state == MemberStateView::Current && !member.creator =>
        {
            Some((member.peer.clone(), !member.coop))
        }
        _ => None,
    }
}

/// The word the rail gives `o` on the selected row.
pub(super) fn coop_label(view: &RoomView, selected: usize) -> Option<&'static str> {
    coop_target(view, selected).map(|(_, make)| {
        if make {
            "Make co-operator"
        } else {
            "Withdraw co-operator"
        }
    })
}

/// A row of the Actions list: what it does, and why it cannot be used now.
struct ActionRow {
    label: &'static str,
    cmd: Option<RoomCmd>,
    why: Option<&'static str>,
}

impl RoomDoor {
    /// Whether the room has co-operators, a successor and an archive. A room of an older
    /// version keeps the creator's leave refused, in its old words, and its invites and
    /// removals answered by the host alone.
    pub(super) fn succession_known(&self, view: &RoomView) -> bool {
        (self.attendance)(view.version)
    }

    /// Whether the viewer is a current member and this client writes for it.
    fn member_writer(&self, view: &RoomView) -> bool {
        self.writer && view.audience != ViewAudience::Observer && current(view, &view.you).is_some()
    }

    /// Whether this client may leave for the viewer's agent: a current member, written for by
    /// this connection. A room that is archived or ended can still be left, to free the session.
    pub(crate) fn can_leave(&self) -> bool {
        self.view().is_some_and(|view| self.member_writer(view))
    }

    /// Why an invite or a removal cannot be made now, in words; `None` when it can.
    fn manage_refusal(&self, view: &RoomView) -> Option<&'static str> {
        if !self.writer || view.audience == ViewAudience::Observer {
            Some("this client only watches")
        } else if current(view, &view.you).is_none() || !active(view) {
            Some("the room is read-only")
        } else if unattended(view) {
            // Nobody holds the authority in an unattended room, so this is the true reason for
            // every member, not "only the creator or a co-operator".
            Some("the room is unattended")
        } else if !manager(view) {
            Some("only the creator or a co-operator")
        } else {
            None
        }
    }

    /// The same refusal as the notice a key leaves.
    pub(super) fn manage_notice(&self) -> Option<Notice> {
        let Room::In(view) = &self.room else {
            return None;
        };
        // A room of an older version has no co-operators and no unattended state: the host
        // alone answers an invite or a removal there, as it always did.
        if !self.succession_known(view) {
            return None;
        }
        self.manage_refusal(view)
            .map(|why| Notice::Plain(format!("Not available: {why}.")))
    }

    fn action_rows(&self, view: &RoomView) -> Vec<ActionRow> {
        let manage = self.manage_refusal(view);
        let creator_only = |only: &'static str| {
            if !you_create(view) {
                Some(only)
            } else if !(self.member_writer(view) && active(view)) {
                Some("the room is read-only")
            } else {
                None
            }
        };
        let leave = if !self.member_writer(view) {
            Some("the room is read-only for you")
        } else if you_create(view) && !self.succession_known(view) {
            Some("a creator cannot leave a room of this version")
        } else {
            None
        };
        vec![
            ActionRow {
                label: "Invite an agent...",
                cmd: Some(RoomCmd::Invite),
                why: manage,
            },
            ActionRow {
                label: "Remove a member...",
                cmd: Some(RoomCmd::Remove),
                why: manage,
            },
            ActionRow {
                label: "Make or withdraw a co-operator...",
                cmd: Some(RoomCmd::Coop),
                why: creator_only("only the creator makes co-operators"),
            },
            ActionRow {
                label: "Room settings: budget, topic",
                cmd: None,
                why: Some(
                    creator_only("only the creator changes these")
                        .unwrap_or("not changed from this screen yet"),
                ),
            },
            ActionRow {
                label: "Leave the room...",
                cmd: Some(RoomCmd::Leave),
                why: leave,
            },
            ActionRow {
                label: super::optin::fallback_label(view),
                cmd: Some(RoomCmd::Fallback),
                why: self.fallback_refusal(view),
            },
            ActionRow {
                label: "Change your own limit...",
                cmd: Some(RoomCmd::Limit),
                why: if !self.member_writer(view) || !active(view) {
                    Some("the room is read-only for you")
                } else if !super::spend::limits_known(view) {
                    Some("this room sets your limit when you join")
                } else {
                    None
                },
            },
        ]
    }

    /// `a`: open the Actions list, or close it.
    pub(super) fn open_actions(&mut self) {
        if matches!(self.room, Room::In(_)) {
            self.actions = Some(0);
        }
    }

    /// One key while the Actions list is open.
    pub(super) fn actions_key(&mut self, cmd: RoomCmd) {
        let Room::In(view) = &self.room else {
            self.actions = None;
            return;
        };
        let rows = self.action_rows(view);
        let at = self.actions.unwrap_or(0);
        match cmd {
            RoomCmd::Close => self.actions = None,
            RoomCmd::Up => self.actions = Some(at.saturating_sub(1)),
            RoomCmd::Down => self.actions = Some((at + 1).min(rows.len().saturating_sub(1))),
            RoomCmd::Submit => {
                let Some(row) = rows.get(at) else { return };
                let (why, chosen) = (row.why, row.cmd);
                self.actions = None;
                if let Some(why) = why {
                    self.notice = Some(Notice::Plain(format!("Not available: {why}.")));
                    return;
                }
                match chosen {
                    Some(RoomCmd::Leave) => self.ask_leave(),
                    Some(RoomCmd::Fallback) => self.fallback_key(),
                    Some(RoomCmd::Limit) => self.limit_key(),
                    Some(RoomCmd::Invite) => {
                        self.members_open = true;
                        self.notice = Some(Notice::Plain(
                            "Select an invite that is over in the members block to invite that agent again."
                                .to_owned(),
                        ));
                    }
                    Some(_) => {
                        self.members_open = true;
                        self.notice = Some(Notice::Plain(
                            "Select the member in the members block.".to_owned(),
                        ));
                    }
                    None => {}
                }
            }
            _ => {}
        }
    }

    /// The Actions list as a sheet.
    pub(super) fn actions_sheet(
        &self,
        view: &RoomView,
        keys: &KeyHints,
        width: usize,
        selected: usize,
    ) -> Sheet {
        let rows = self.action_rows(view);
        let mut body = Vec::new();
        let mut focus = None;
        for (index, row) in rows.iter().enumerate() {
            let marker = if index == selected { "> " } else { "  " };
            if index == selected {
                focus = Some(body.len());
            }
            let line = match row.why {
                Some(why) => format!("{marker}{:<36}unavailable: {why}", row.label),
                None => format!("{marker}{}", row.label),
            };
            body.extend(wrap(&line, width));
        }
        body.push(String::new());
        body.extend(wrap(
            "Items an action cannot use show why, in words, instead of disappearing.",
            width,
        ));
        body.extend(wrap(super::spend::DISCLOSURE, width));
        let rail = vec![
            paint::rail(
                keys,
                &[(RoomCmd::Submit, "Choose"), (RoomCmd::Close, "Back")],
            ),
            format!(
                "[{}/{}] Select",
                keys.label_at(RoomCmd::Down, 1),
                keys.label_at(RoomCmd::Up, 1)
            ),
        ];
        Sheet {
            title: "Room actions",
            head: vec![format!("Room > {} > Actions", inert(&view.name, 40))],
            foot: Vec::new(),
            body,
            focus,
            focus_end: None,
            rail,
        }
    }

    /// `o`: make the selected member a co-operator, or withdraw the role.
    pub(super) fn coop_key(&mut self) {
        let notice = match &self.room {
            Room::In(view) if !self.member_writer(view) || !active(view) => {
                Notice::Plain("Not available: the room is read-only.".to_owned())
            }
            Room::In(view) if !you_create(view) => {
                Notice::Plain("Only the creator makes or withdraws co-operators.".to_owned())
            }
            Room::In(view) => match self.members_open.then(|| coop_target(view, self.selected)) {
                Some(Some((member, make))) => {
                    let action = if make {
                        RoomAction::Appoint { member }
                    } else {
                        RoomAction::Withdraw { member }
                    };
                    self.act(action, Expect::Coop);
                    return;
                }
                _ => Notice::Plain(
                    "Open the members block and select a member that is not the creator."
                        .to_owned(),
                ),
            },
            _ => Notice::Plain("This session is in no room.".to_owned()),
        };
        self.notice = Some(notice);
    }

    /// `L` by a creator of a room that knows succession: ask whom to leave it to.
    pub(super) fn ask_leave_for_good(&mut self) -> bool {
        let Room::In(view) = &self.room else {
            return false;
        };
        if !(you_create(view) && self.succession_known(view)) {
            return false;
        }
        if self.member_writer(view) && active(view) {
            self.ask = Some(Ask::LeaveForGood(Succession::of(view)));
        } else {
            self.say_refusal();
        }
        true
    }

    /// The confirmation card was answered yes: leave for good, naming `successor` or none.
    pub(crate) fn send_leave_for_good(&mut self, successor: Option<PeerId>) {
        if self.acts() {
            self.act(RoomAction::LeaveForGood { successor }, Expect::Leave);
        }
    }

    /// The new view makes the viewer the creator when it was not: said once, as a toast.
    pub(super) fn succeeded(&mut self, new: &RoomView) {
        let was = match &self.room {
            Room::In(old) => !you_create(old),
            _ => false,
        };
        if was && you_create(new) {
            self.toasts.push(Toast::Succeeded {
                room: inert(&new.name, 40),
            });
        }
    }
}
