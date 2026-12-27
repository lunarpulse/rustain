//! Story 28.4, unit D7a: what a key does in the conflict, bundle and disagreement frames.
//!
//! The frames themselves, and the small state their keys move, are
//! [`room_door::decide_paint`](crate::adapters::tui::room_door::decide_paint). This file maps a
//! command to a [`Step`]: a change of the frame, the way out that decides nothing, or the one
//! thing the frame may ask for ([`Sent`]). It sends nothing: the host judges the ask on its own
//! record, and D7b turns a [`Sent`] into the frame that goes on the wire. `Later` writes
//! nothing, and a frame whose subject was already decided or replaced can only be closed.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::adapters::tui::keymap::table_room::RoomCmd;
use crate::adapters::tui::room_door::decide_paint::{
    BundleAsk, BundleStep, BundleView, ConflictAsk, ConflictOption, ConflictView, DisagreementAsk,
    DisagreementOutcome, DisagreementView, Page,
};
use crate::adapters::tui::theme::Theme;

/// What the frame asks the host for. Each is one decision, made once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sent {
    Conflict(ConflictOption),
    AcceptBundle,
    /// The indexes of the picked items (ascending, into the view's items) and the reason.
    SendBack {
        items: Vec<usize>,
        reason: String,
    },
    Disagreement(DisagreementOutcome),
}

/// The result of one command on a frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// The command means nothing here, now.
    Nothing,
    /// The frame's own state changed: paint it again.
    Changed,
    /// `Esc`: decide nothing, and the item stays counted.
    Later,
    Send(Sent),
}

fn changed<T: PartialEq + Clone>(ask: &mut T, act: impl FnOnce(&mut T)) -> Step {
    let before = ask.clone();
    act(ask);
    if *ask == before {
        Step::Nothing
    } else {
        Step::Changed
    }
}

/// A command on the conflict frame: move, choose, decide the option chosen.
pub fn conflict_command(view: &ConflictView, ask: &mut ConflictAsk, cmd: RoomCmd) -> Step {
    if view.decided.is_some() {
        return if cmd == RoomCmd::Later {
            Step::Later
        } else {
            Step::Nothing
        };
    }
    match cmd {
        RoomCmd::Up => changed(ask, ConflictAsk::up),
        RoomCmd::Down => changed(ask, |ask| ask.down(view)),
        RoomCmd::Toggle => changed(ask, ConflictAsk::choose),
        RoomCmd::Confirm => ask
            .decision(view)
            .map_or(Step::Nothing, |option| Step::Send(Sent::Conflict(option))),
        RoomCmd::Later => Step::Later,
        _ => Step::Nothing,
    }
}

/// A command on the bundle frame. While the reason is being written every key is text, so
/// only `Esc` is a command; send-back is opened with [`BundleAsk::open_send_back`].
pub fn bundle_command(view: &BundleView, ask: &mut BundleAsk, cmd: RoomCmd) -> Step {
    if ask.writing {
        return if cmd == RoomCmd::Later {
            ask.stop_writing();
            Step::Changed
        } else {
            Step::Nothing
        };
    }
    if view.replaced_by.is_some() {
        return if cmd == RoomCmd::Later {
            Step::Later
        } else {
            Step::Nothing
        };
    }
    match cmd {
        RoomCmd::Up => changed(ask, BundleAsk::up),
        RoomCmd::Down => changed(ask, |ask| ask.down(view)),
        RoomCmd::Toggle => changed(ask, BundleAsk::toggle),
        RoomCmd::Confirm => match ask.step {
            BundleStep::Overview if ask.can_accept(view) => Step::Send(Sent::AcceptBundle),
            BundleStep::SendBack if ask.can_send_back(view) => Step::Send(Sent::SendBack {
                items: ask
                    .picked
                    .iter()
                    .copied()
                    .filter(|index| *index < view.items.len())
                    .collect(),
                reason: ask.reason.trim().to_owned(),
            }),
            _ => Step::Nothing,
        },
        RoomCmd::Later => match ask.step {
            BundleStep::Overview => Step::Later,
            BundleStep::SendBack => {
                ask.back();
                Step::Changed
            }
        },
        _ => Step::Nothing,
    }
}

/// A command on the disagreement frame. While the words are being written every key is text.
pub fn disagreement_command(
    view: &DisagreementView,
    ask: &mut DisagreementAsk,
    cmd: RoomCmd,
) -> Step {
    if ask.writing {
        return if cmd == RoomCmd::Later {
            ask.stop_writing();
            Step::Changed
        } else {
            Step::Nothing
        };
    }
    if view.decided.is_some() {
        return if cmd == RoomCmd::Later {
            Step::Later
        } else {
            Step::Nothing
        };
    }
    match cmd {
        RoomCmd::Up => changed(ask, DisagreementAsk::up),
        RoomCmd::Down => changed(ask, |ask| ask.down(view)),
        RoomCmd::Toggle => changed(ask, DisagreementAsk::choose),
        RoomCmd::Confirm => ask.decision(view).map_or(Step::Nothing, |outcome| {
            Step::Send(Sent::Disagreement(outcome))
        }),
        RoomCmd::Later => Step::Later,
        _ => Step::Nothing,
    }
}

/// The words of a page as the queue paints them: the crumb row in bold, the rest plain.
#[must_use]
pub fn lines(page: &Page, theme: &Theme) -> Vec<Line<'static>> {
    let normal = Style::default().fg(theme.colors.fg_primary);
    let head = normal.add_modifier(Modifier::BOLD);
    page.body
        .iter()
        .enumerate()
        .map(|(index, row)| {
            Line::from(Span::styled(
                row.clone(),
                if index == 0 { head } else { normal },
            ))
        })
        .collect()
}
