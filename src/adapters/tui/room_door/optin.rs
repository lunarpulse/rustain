//! The operator's own switch for the approval fallback (Story 28.5): the `f` key and its row in
//! the Actions list. The switch is off until the operator turns it on; the host judges it again.

use super::say::Expect;
use super::{Notice, Room, RoomDoor};
use crate::adapters::shared_room::{
    MemberStateView, PhaseView, RoomAction, RoomRefusal, RoomView, ViewAudience,
};

/// The first room version with the approval fallback.
const FIRST_VERSION: u16 = 7;

/// Whether the viewer's fallback is on: this host's own switch and the signed setting agree.
pub(super) fn fallback_on(view: &RoomView) -> bool {
    view.approvals.local
        && view
            .approvals
            .members
            .iter()
            .any(|member| member.peer == view.you && member.on)
}

/// The Actions row for the switch.
pub(super) fn fallback_label(view: &RoomView) -> &'static str {
    if fallback_on(view) {
        "Stop the approval fallback"
    } else {
        "Allow the approval fallback"
    }
}

impl RoomDoor {
    /// Why the switch cannot be changed now, in words; `None` when it can.
    pub(super) fn fallback_refusal(&self, view: &RoomView) -> Option<&'static str> {
        if !self.writer || view.audience == ViewAudience::Observer {
            Some("this client only watches")
        } else if view.version < FIRST_VERSION {
            Some("this room's version has no approval fallback")
        } else if !view
            .members
            .iter()
            .any(|member| member.peer == view.you && member.state == MemberStateView::Current)
            || !matches!(view.phase, PhaseView::Active)
        {
            Some("the room is read-only")
        } else {
            None
        }
    }

    /// `f`: turn the fallback on, or off, for this room.
    pub(super) fn fallback_key(&mut self) {
        let Room::In(view) = &self.room else {
            return;
        };
        if let Some(why) = self.fallback_refusal(view) {
            self.notice = Some(Notice::Plain(format!("Not available: {why}.")));
            return;
        }
        let on = !fallback_on(view);
        let room = view.room;
        self.act(
            RoomAction::SetFallbackPermission { room, on },
            Expect::Fallback { on },
        );
    }

    /// What the host answered to a change of the switch. `false` for any other answer.
    pub(super) fn fallback_answered(
        &mut self,
        expected: &Expect,
        refused: Option<RoomRefusal>,
    ) -> bool {
        let Expect::Fallback { on } = expected else {
            return false;
        };
        self.notice = Some(match refused {
            Some(reason) => Notice::Refused(reason),
            None if *on => Notice::Plain(
                "The approval fallback is on. If the whole room waits on absent operators for 30 minutes, the creator may allow once or deny your agent's ordinary approvals."
                    .to_owned(),
            ),
            None => Notice::Plain("The approval fallback is off.".to_owned()),
        });
        true
    }
}
