//! What the room page says of the approval fallback (Story 28.5, F6): which members allow it,
//! which calls wait, and where the room stands, in public facts only. A wait is shown by its
//! class and never by its call: the call is the waiting host's, and it reaches only the creator's
//! writer, through a review card.
//!
//! The bands tell the operator what is the case here, in four words that do not shade into one
//! another: open (the creator may answer), counting (every holder is waiting and the threshold
//! has not passed), nobody opted in, and protected (what waits cannot be answered from the room
//! at all). A creator that cannot be reached is the room's own `Standing` band.

use super::words::wrap;
use super::{Room, RoomDoor};
use crate::adapters::daemon::protocol::ClientFrame;
use crate::adapters::shared_room::{
    EntryHash, MemberStateView, MemberView, RoomId, RoomView, WaitClass,
};

/// The call-fallback profile.
const FIRST_VERSION: u16 = 7;

/// One ordinary wait of another member that the creator's writer may review.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FallbackWait {
    pub room: RoomId,
    pub wait: EntryHash,
    /// The member's agent and operator, as this host's view words them.
    pub machine: String,
    /// The request's public id.
    pub id: String,
}

fn current(view: &RoomView) -> impl Iterator<Item = &MemberView> {
    view.members
        .iter()
        .filter(|member| member.state == MemberStateView::Current)
}

/// Whether anyone but the creator allows the fallback.
fn someone_opted_in(view: &RoomView) -> bool {
    view.approvals.members.iter().any(|member| {
        member.on
            && member.peer != view.you
            && current(view).any(|found| found.peer == member.peer && !found.creator)
    })
}

/// The one-line note of a member's row, when the room has the fallback.
pub(super) fn member_note(view: &RoomView, member: &MemberView) -> Option<String> {
    if view.version < FIRST_VERSION || member.creator {
        return None;
    }
    let on = view
        .approvals
        .members
        .iter()
        .any(|setting| setting.peer == member.peer && setting.on);
    let mut counts = [0_usize; 3];
    for wait in view
        .approvals
        .waits
        .iter()
        .filter(|wait| wait.owner == member.peer && !wait.applied)
    {
        let slot = match wait.class {
            WaitClass::Ordinary => 0,
            WaitClass::Elevated => 1,
            WaitClass::Consent => 2,
        };
        counts[slot] += 1;
    }
    let mut note = String::from(if on {
        "creator may answer calls"
    } else {
        "calls stay on its own host"
    });
    for (count, word) in counts
        .iter()
        .zip(["waiting", "protected waiting", "consent waiting"])
    {
        if *count > 0 {
            note.push_str(&format!(", {count} {word}"));
        }
    }
    Some(note)
}

/// The sentences about the fallback this room page opens with, if the room has one.
pub(super) fn band_rows(view: &RoomView, width: usize) -> Vec<String> {
    if view.version < FIRST_VERSION || view.approvals.waits.is_empty() {
        return Vec::new();
    }
    let ordinary = view
        .approvals
        .waits
        .iter()
        .any(|wait| wait.class == WaitClass::Ordinary && !wait.applied);
    let text = if !someone_opted_in(view) {
        "Approvals: no member has turned the creator's fallback on, so waiting calls stay on their own hosts.".to_owned()
    } else if !ordinary {
        "Approvals: what waits is protected (elevated or consent). It is shown here and answered only on its own host.".to_owned()
    } else if view.approvals.deadlock_eligible {
        "Approvals: every holder has waited long enough. The creator may answer the waiting calls that allow it.".to_owned()
    } else if let Some(secs) = view.approvals.deadlock_secs {
        format!(
            "Approvals: every holder is waiting here, {} min. The creator may answer after 30 min.",
            secs / 60
        )
    } else {
        return Vec::new();
    };
    wrap(&text, width)
}

impl RoomDoor {
    /// The ordinary waits the creator's writer may review now: this client is the writer, this
    /// host's agent holds the creator's authority, this host has itself seen the condition for
    /// the whole threshold, and the owner turned the fallback on. Nothing here is the call.
    #[must_use]
    pub(crate) fn fallback_waits(&self) -> Vec<FallbackWait> {
        let Room::In(view) = &self.room else {
            return Vec::new();
        };
        let creates = current(view).any(|member| member.creator && member.peer == view.you);
        if !self.writer
            || !creates
            || view.version < FIRST_VERSION
            || !view.approvals.deadlock_eligible
        {
            return Vec::new();
        }
        view.approvals
            .waits
            .iter()
            .filter(|wait| {
                wait.class == WaitClass::Ordinary && !wait.applied && wait.owner != view.you
            })
            .filter(|wait| {
                view.approvals
                    .members
                    .iter()
                    .any(|setting| setting.peer == wait.owner && setting.on)
            })
            .filter_map(|wait| {
                let owner = current(view).find(|member| member.peer == wait.owner)?;
                Some(FallbackWait {
                    room: view.room,
                    wait: wait.entry,
                    machine: format!(
                        "{} ({})",
                        super::paint::name_of(owner),
                        super::paint::operator_of(owner)
                    ),
                    id: wait.id.clone(),
                })
            })
            .collect()
    }

    /// Queue a frame for the host to send. Only the writer sends.
    pub(crate) fn queue_frame(&mut self, frame: ClientFrame) {
        if self.writer {
            self.outbox.push(frame);
        }
    }
}
