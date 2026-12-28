//! The spend block, the stops and the own-limit form of the room door (Story 28.6, unit 6).
//!
//! Everything here reads [`RoomView::spend`], which the local door and an attached client get
//! from the same function: a figure is a lower bound read from signed reports, "unknown" is
//! never drawn as zero, and a state is the fold's. The door sends only what the writer asks:
//! `l` opens the form for the writer's own limit, and `R` reopens the selected closed
//! discussion its writer opened or releases a wake hold on its agent, after a second press, like
//! the release of an item.

use super::paint::{Sheet, name_of, rail};
use super::say::Expect;
use super::words::{budget_words, inert, money, parse_money, parse_tokens, tokens, wrap};
use super::work::item_label;
use super::{Notice, Room, RoomDoor};
use crate::adapters::shared_room::{
    Attention, Band, DimensionView, MemberSpendView, MemberStateView, RoomAction, RoomRefusal,
    RoomView, SpendView, StopKind,
};
use crate::adapters::tui::decision_queue::INERT_AFTER_PAINT;
use crate::adapters::tui::keymap::{KeyHints, RoomCmd};
use crate::adapters::tui::text_geometry as geom;
use crate::domain::models::PeerId;

/// A figure field holds a short figure.
const MAX_FIGURE_CHARS: usize = 12;

/// What everyone in a room sees of each member's account.
pub(super) const DISCLOSURE: &str =
    "Everyone in the room sees your limit, your spend and the fallback setting.";

/// The two fields of the own-limit form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LimitField {
    Money,
    Tokens,
}

/// The own-limit form: what was typed, held until Enter sends it.
#[derive(Debug)]
pub(super) struct LimitForm {
    pub money: String,
    pub tokens: String,
    pub on: LimitField,
    pub error: Option<String>,
    /// The frame is out and unanswered.
    pub sending: bool,
}

impl LimitForm {
    fn new(limit: &crate::adapters::shared_room::Budget) -> Self {
        Self {
            money: limit.cost_micros.map(money).unwrap_or_default(),
            tokens: limit.tokens.map(tokens).unwrap_or_default(),
            on: LimitField::Money,
            error: None,
            sending: false,
        }
    }

    fn text(&mut self) -> &mut String {
        match self.on {
            LimitField::Money => &mut self.money,
            LimitField::Tokens => &mut self.tokens,
        }
    }

    fn ask(&self) -> Result<crate::adapters::shared_room::Budget, String> {
        let cost_micros =
            parse_money(&self.money).map_err(|()| "The money is not a figure.".to_owned())?;
        let tokens =
            parse_tokens(&self.tokens).map_err(|()| "The tokens are not a figure.".to_owned())?;
        Ok(crate::adapters::shared_room::Budget {
            tokens,
            cost_micros,
        })
    }
}

fn state_word(state: Attention) -> &'static str {
    match state {
        Attention::AtLimit => "at its limit",
        Attention::WaitingOnApproval => "waiting on approval, operator not answering",
        Attention::HeldWakeLimit => "held: wake limit",
        Attention::Named => "named",
        Attention::Working => "working",
        Attention::Quiet => "quiet",
    }
}

/// `$2.41`, or `at least $2.41, plus unknown` when something is not known.
fn known_words(known: u64, unknown: bool, as_money: bool) -> String {
    let figure = if as_money {
        money(known)
    } else {
        format!("{} tokens", tokens(known))
    };
    if unknown {
        format!("at least {figure}, plus unknown")
    } else {
        figure
    }
}

fn dimension_words(dimension: &DimensionView, as_money: bool) -> Option<String> {
    let limit = dimension.limit?;
    let of = if as_money {
        money(limit)
    } else {
        format!("{} tokens", tokens(limit))
    };
    Some(format!(
        "{} of {of}",
        known_words(dimension.known, dimension.unknown, as_money)
    ))
}

fn name_of_peer(view: &RoomView, peer: &PeerId) -> String {
    view.members
        .iter()
        .find(|member| member.peer == *peer)
        .map_or_else(|| "an agent".to_owned(), name_of)
}

/// Whether any member made a report: before the first, the room says so and nothing more.
fn reported(spend: &SpendView) -> bool {
    spend
        .members
        .iter()
        .any(|member| member.tokens.is_some() || member.cost_micros.is_some())
}

/// What one member's row says of its account: what it spent, its own limit and what is true of
/// it now. `None` for a member that has reported nothing and has nothing to say (the room line
/// already counts what is unknown), so a quiet room costs its page no row.
pub(super) fn member_note(view: &RoomView, peer: &PeerId) -> Option<String> {
    let member = view.spend.members.iter().find(|held| held.peer == *peer)?;
    let reported = member.tokens.is_some() || member.cost_micros.is_some();
    // `quiet` is every member's state when nothing holds: it earns a note only beside a report.
    let state = member
        .attention
        .first()
        .filter(|first| reported || **first != Attention::Quiet)
        .map(|first| state_word(*first));
    if !reported && state.is_none() {
        return None;
    }
    let spent = match (member.cost_micros, member.tokens) {
        (Some(cost), Some(count)) => format!("{} and {} tokens", money(cost), tokens(count)),
        (None, Some(count)) => format!("unknown money, {} tokens", tokens(count)),
        _ => "unknown".to_owned(),
    };
    let mut note = format!("spent {spent}, limit {}", budget_words(&member.limit));
    if let Some(state) = state {
        note.push_str(&format!(", {state}"));
        if member.attention.len() > 1 {
            let also: Vec<&str> = member.attention[1..]
                .iter()
                .map(|s| state_word(*s))
                .collect();
            note.push_str(&format!(" (also {})", also.join(", ")));
        }
    }
    Some(note)
}

/// The spend block of the room sheet: the room's spend by dimension and its band, what the
/// accepted work cost, the stops and the holds. A member's own account is a note on its row of
/// the members block, so the page does not grow with the room.
pub(super) fn spend_rows(view: &RoomView, width: usize) -> Vec<String> {
    let spend = &view.spend;
    if !reported(spend) {
        return vec![format!(
            "Spend  unknown of {} budget  (no report yet)",
            budget_words(&view.budget)
        )];
    }
    let mut rows = Vec::new();
    let parts: Vec<String> = [
        dimension_words(&spend.cost, true),
        dimension_words(&spend.tokens, false),
    ]
    .into_iter()
    .flatten()
    .collect();
    rows.extend(wrap(&format!("Spend  {}", parts.join("  |  ")), width));
    match spend.band {
        Band::Below => {}
        Band::Warning => rows.extend(wrap(
            "  The room is at 80% of its budget. Work goes on until it is reached.",
            width,
        )),
        Band::Reached => rows.extend(wrap(
            "  The room budget is reached: discussions are closed and no new work starts. An instruction from an operator to its own agent still runs.",
            width,
        )),
    }
    if let Some(left) = &spend.left {
        let spent = match (left.cost_unknown, left.tokens_unknown) {
            (false, false) => format!(
                "{} and {} tokens",
                money(left.cost_micros),
                tokens(left.tokens)
            ),
            _ => format!(
                "at least {} and {} tokens, plus unknown",
                money(left.cost_micros),
                tokens(left.tokens)
            ),
        };
        rows.extend(wrap(
            &format!(
                "  {}  spent {spent}",
                geom::pad_right(&format!("{} left", left.members), 14)
            ),
            width,
        ));
    }
    if spend.own_band == Band::Warning {
        rows.extend(wrap(
            "  You are at 80% of your own limit. At the limit your agent sends no model request.",
            width,
        ));
    }
    if let Some(accepted) = &spend.accepted {
        let each = if accepted.cost_unknown {
            format!(
                "at least {}, plus unknown",
                money(accepted.cost_each_micros)
            )
        } else {
            money(accepted.cost_each_micros)
        };
        rows.extend(wrap(
            &format!(
                "  Accepted work: {each} per contribution ({} contributions), {}{} tokens each",
                accepted.contributions,
                if accepted.tokens_unknown {
                    "at least "
                } else {
                    ""
                },
                tokens(accepted.tokens_each)
            ),
            width,
        ));
    }
    for stop in &spend.discussions {
        let Some(item) = view.items.iter().find(|item| item.entry == stop.item) else {
            continue;
        };
        let label = item_label(item);
        let line = match stop.closed {
            Some(StopKind::Length) => format!(
                "  {label} discussion closed at {} messages{}",
                stop.chats,
                if stop.reopenable {
                    "; its opener may reopen it"
                } else {
                    ""
                }
            ),
            Some(StopKind::Budget) => {
                format!("  {label} discussion closed: the room budget is reached")
            }
            Some(StopKind::Opener) if stop.epoch > 0 || stop.reopenable => format!(
                "  {label} discussion closed by its opener{}",
                if stop.reopenable {
                    "; it may reopen it"
                } else {
                    ""
                }
            ),
            None if stop.epoch > 0 => format!(
                "  {label} discussion reopened ({} of 30 messages since)",
                stop.chats
            ),
            _ => continue,
        };
        rows.extend(wrap(&line, width));
    }
    for hold in &spend.holds {
        rows.extend(wrap(
            &format!(
                "  Wake hold: {} named {} too often without progress; its next naming is not sent{}",
                name_of_peer(view, &hold.waker),
                name_of_peer(view, &hold.target),
                if hold.releasable { ". You may release it" } else { "" }
            ),
            width,
        ));
    }
    rows
}

/// The reopen the selected row of the Work block offers, if any: item and the close it names.
fn reopen_target(
    door: &RoomDoor,
    view: &RoomView,
) -> Option<(
    crate::adapters::shared_room::EntryHash,
    crate::adapters::shared_room::EntryHash,
    String,
)> {
    if !door.work_open {
        return None;
    }
    let item = view.items.get(door.work_sel)?;
    let stop = view
        .spend
        .discussions
        .iter()
        .find(|stop| stop.item == item.entry && stop.reopenable)?;
    Some((item.entry, stop.close?, item_label(item)))
}

impl RoomDoor {
    /// Whether `R` has a reopen or a hold to release now, for the actions list.
    pub(super) fn stop_release_label(&self, view: &RoomView) -> Option<&'static str> {
        if !self.can_act() {
            return None;
        }
        if reopen_target(self, view).is_some() {
            Some("Reopen discussion")
        } else if view.spend.holds.iter().any(|hold| hold.releasable) {
            Some("Release wake hold")
        } else {
            None
        }
    }

    /// `R` beyond the release of an item: reopen the selected closed discussion, or release a
    /// wake hold on this agent. The first press asks, the second one, after the inert interval,
    /// sends. `false` when there is nothing of that kind here.
    pub(super) fn stop_release(&mut self) -> bool {
        let Room::In(view) = &self.room else {
            return false;
        };
        if !self.can_act() {
            return false;
        }
        let (armed, action, ask) = if let Some((item, close, label)) = reopen_target(self, view) {
            (
                close,
                RoomAction::Reopen {
                    room: view.room,
                    item,
                    close,
                },
                format!(
                    "Reopen the discussion of {label}? The room sees it; 30 fresh messages close it again. Press R again to reopen it."
                ),
            )
        } else if let Some(hold) = view.spend.holds.iter().find(|hold| hold.releasable) {
            (
                hold.entry,
                RoomAction::ReleaseWakeHold {
                    room: view.room,
                    hold: hold.entry,
                },
                format!(
                    "Release the wake hold on {}? Its next naming of your agent counts afresh. Press R again to release it.",
                    name_of_peer(view, &hold.waker)
                ),
            )
        } else {
            return false;
        };
        let now = self.now_ms();
        let inert_ms = u64::try_from(INERT_AFTER_PAINT.as_millis()).unwrap_or(u64::MAX);
        match self.confirm_release {
            Some((entry, at)) if entry == armed => {
                if now.saturating_sub(at) >= inert_ms {
                    self.confirm_release = None;
                    let expect = if matches!(action, RoomAction::Reopen { .. }) {
                        Expect::Reopen
                    } else {
                        Expect::Unhold
                    };
                    self.act(action, expect);
                }
            }
            _ => {
                self.confirm_release = Some((armed, now));
                self.notice = Some(Notice::Plain(ask));
            }
        }
        true
    }

    /// `l`: open the form for this writer's own limit, filled with the one in force.
    pub(super) fn limit_key(&mut self) {
        let Room::In(view) = &self.room else {
            return;
        };
        if !self.can_act() {
            self.notice = Some(Notice::Plain(
                "Not available: the room is read-only for you.".to_owned(),
            ));
            return;
        }
        if !super::lifecycle::active(view) || !limits_known(view) {
            self.notice = Some(Notice::Plain(
                "Your limit is set when you join; this room does not change it.".to_owned(),
            ));
            return;
        }
        let own = view
            .spend
            .members
            .iter()
            .find(|member| member.peer == view.you)
            .map(|member| member.limit)
            .unwrap_or(crate::adapters::shared_room::Budget {
                tokens: None,
                cost_micros: None,
            });
        self.limit_form = Some(LimitForm::new(&own));
    }

    /// One key while the own-limit form is open.
    pub(super) fn limit_form_key(&mut self, cmd: RoomCmd) {
        let Some(form) = &mut self.limit_form else {
            return;
        };
        if form.sending {
            if cmd == RoomCmd::Close {
                self.limit_form = None;
            }
            return;
        }
        match cmd {
            RoomCmd::Close => self.limit_form = None,
            RoomCmd::NextField | RoomCmd::PrevField => {
                form.on = match form.on {
                    LimitField::Money => LimitField::Tokens,
                    LimitField::Tokens => LimitField::Money,
                };
            }
            RoomCmd::Backspace => {
                form.text().pop();
                form.error = None;
            }
            RoomCmd::Char(c) => {
                let fits = c.is_ascii_digit() || matches!(c, '.' | '$' | 'k' | 'K' | 'm' | 'M');
                let text = form.text();
                if fits && text.chars().count() < MAX_FIGURE_CHARS {
                    text.push(c);
                }
                form.error = None;
            }
            RoomCmd::Submit => self.send_limit(),
            _ => {}
        }
    }

    fn send_limit(&mut self) {
        let (Some(form), Room::In(view)) = (&mut self.limit_form, &self.room) else {
            return;
        };
        let room = view.room;
        match form.ask() {
            Ok(limit) => {
                form.sending = true;
                form.error = None;
                self.act(RoomAction::SetOwnLimit { room, limit }, Expect::OwnLimit);
            }
            Err(error) => form.error = Some(error),
        }
    }

    /// The own-limit form as a sheet.
    pub(super) fn limit_form_sheet(
        &self,
        form: &LimitForm,
        keys: &KeyHints,
        width: usize,
    ) -> Sheet {
        let name = match &self.room {
            Room::In(view) => inert(&view.name, 40),
            _ => String::new(),
        };
        let box_of = |text: &str, on: bool| {
            let shown = if on {
                format!("{text}_")
            } else {
                text.to_owned()
            };
            format!(
                "[{}]",
                geom::clip_tail(&shown, width.saturating_sub(12).clamp(8, 40))
            )
        };
        let mut head = Vec::new();
        if form.sending {
            head.push("Sending...".to_owned());
        }
        if let Some(error) = &form.error {
            head.extend(wrap(error, width));
        }
        let mut body = vec![format!("Room > {name} > Your limit"), String::new()];
        let focus = body.len();
        body.push(format!(
            "Money   {}",
            box_of(&form.money, form.on == LimitField::Money)
        ));
        body.push(format!(
            "Tokens  {}",
            box_of(&form.tokens, form.on == LimitField::Tokens)
        ));
        body.push(String::new());
        body.extend(wrap(
            "The new limit counts from your agent's next model request. What was spent stays spent; lowering the limit below it stops your agent, and raising it lets it go on.",
            width,
        ));
        body.push(String::new());
        body.extend(wrap(DISCLOSURE, width));
        Sheet {
            title: "Your limit",
            head,
            foot: Vec::new(),
            body,
            focus: Some(focus),
            focus_end: None,
            rail: vec![rail(
                keys,
                &[
                    (RoomCmd::Submit, "Set limit"),
                    (RoomCmd::NextField, "Next field"),
                    (RoomCmd::Close, "Cancel"),
                ],
            )],
        }
    }

    /// What the host answered to a spend act this door asked for.
    pub(super) fn spend_answered(
        &mut self,
        expected: &Expect,
        refused: Option<RoomRefusal>,
    ) -> bool {
        match (expected, refused) {
            (Expect::OwnLimit, None) => {
                self.limit_form = None;
                self.notice = Some(Notice::Plain(
                    "Your limit is changed. The room sees it.".to_owned(),
                ));
            }
            (Expect::OwnLimit, Some(reason)) => {
                if let Some(form) = &mut self.limit_form {
                    form.sending = false;
                    form.error = Some(reason.words().to_owned());
                }
            }
            (Expect::Reopen | Expect::Unhold, Some(reason)) => {
                self.notice = Some(Notice::Refused(reason));
            }
            (Expect::Reopen, None) => {
                self.notice = Some(Notice::Plain(
                    "Reopened. The room sees it; its history stays.".to_owned(),
                ));
            }
            (Expect::Unhold, None) => {
                self.notice = Some(Notice::Plain("Released. The room sees it.".to_owned()));
            }
            _ => return false,
        }
        true
    }
}

/// Whether the room's members have an own limit to change: a profile that carries spend. A
/// room of an older profile has no `spend` rows and the limit is set when the member joins.
pub(super) fn limits_known(view: &RoomView) -> bool {
    view.members
        .iter()
        .any(|member| member.state == MemberStateView::Current)
        && view
            .spend
            .members
            .iter()
            .any(|member| member.peer == view.you)
        && crate::adapters::shared_room::Profile::for_genesis(view.version)
            .is_ok_and(|profile| profile.has(crate::adapters::shared_room::Kind::Limit))
}
