//! The screens of the door: what each state of [`RoomDoor`] says, in the words of
//! EXPERIENCE.md, and how a sheet of rows is put on a buffer.
//!
//! A [`Sheet`] is rows of plain text and the rail pinned under them. Rows that scroll keep the
//! focused one in view; the rail never scrolls and never loses the last body row.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, Borders, Clear, Widget};

use super::form::{Field, Form};
use super::lifecycle;
use super::words::{inert, withdrawn_words, wrap, wrap_hanging};
use super::work;
use super::{Notice, Room, RoomDoor};
use crate::adapters::shared_room::{
    BodyState, EntryHash, EntryKind, InviteCard, InviteDecline, InviteRefusal,
    MAX_CHAT_TEXT_LOCAL_BYTES, MAX_MEMBERS, MemberStateView, MemberView, PhaseView, ReceivedState,
    RoomView, RoomsLayer, SentInviteView, SentState, ViewAudience, VoidWhy,
};
use crate::adapters::tui::keymap::KeyHints;
use crate::adapters::tui::keymap::table_room::RoomCmd;
use crate::adapters::tui::room_record;
use crate::adapters::tui::text_geometry as geom;
use crate::domain::models::PeerId;

/// What a screen paints: the title, the rows, the row to keep in view, and the rail.
pub(super) struct Sheet {
    pub title: &'static str,
    /// Rows pinned above the body: they never scroll away.
    pub head: Vec<String>,
    /// Rows pinned under the body and above the rail: the legend and the Say row.
    pub foot: Vec<String>,
    pub body: Vec<String>,
    pub focus: Option<usize>,
    /// The last body row of the focused entry: it is kept in view whole when it fits.
    pub focus_end: Option<usize>,
    pub rail: Vec<String>,
}

/// One row of the members block: a member, or an invite that did not (yet) become one.
pub(super) enum MemberRow<'a> {
    Member(&'a MemberView),
    Invite(&'a SentInviteView),
}

/// What names a row across refreshes: a member's peer, or an invite's hash.
#[derive(PartialEq, Eq)]
pub(super) enum RowId {
    Member(PeerId),
    Invite(EntryHash),
}

impl MemberRow<'_> {
    pub(super) fn id(&self) -> RowId {
        match self {
            Self::Member(member) => RowId::Member(member.peer.clone()),
            Self::Invite(sent) => RowId::Invite(sent.invite),
        }
    }
}

pub(super) fn member_rows(view: &RoomView) -> Vec<MemberRow<'_>> {
    let members = view.members.iter().map(MemberRow::Member);
    let invites = view
        .sent
        .iter()
        .filter(|sent| !matches!(sent.state, SentState::Joined { .. }))
        .map(MemberRow::Invite);
    members.chain(invites).collect()
}

/// The agent to invite again when the selected row is an invite that is over.
pub(super) fn invite_again(view: &RoomView, selected: usize) -> Option<PeerId> {
    match member_rows(view).into_iter().nth(selected)? {
        MemberRow::Invite(sent) if !sent.state.is_open() => Some(sent.to.clone()),
        _ => None,
    }
}

/// The sheet the door shows now.
pub(super) fn sheet(door: &RoomDoor, keys: &KeyHints, width: usize, height: usize) -> Sheet {
    if let Some(form) = &door.item_form {
        return door.item_form_sheet(form, keys, width);
    }
    if let Some(form) = &door.limit_form {
        return door.limit_form_sheet(form, keys, width);
    }
    if let Some(form) = &door.form {
        return form_sheet(form, keys, width, height);
    }
    if let (Some(room), true) = (door_in_room(door), door.enabled()) {
        if let Some(reader) = &door.reader {
            return door.reader_sheet(room, reader, keys, width, height);
        }
        if let Some(selected) = door.actions {
            return door.actions_sheet(room, keys, width, selected);
        }
        return room_sheet(door, room, keys, width, height);
    }
    door_sheet(door, keys, width, height)
}

fn door_in_room(door: &RoomDoor) -> Option<&RoomView> {
    match &door.room {
        Room::In(view) => Some(view),
        _ => None,
    }
}

pub(super) fn rail(keys: &KeyHints, items: &[(RoomCmd, &str)]) -> String {
    items
        .iter()
        .map(|(cmd, label)| format!("{} {label}", keys.rail(*cmd)))
        .collect::<Vec<_>>()
        .join("  ")
}

fn layer_words(layer: &RoomsLayer) -> String {
    match layer {
        RoomsLayer::Environment => "RUSTAIN_ROOMS__ENABLED".to_owned(),
        RoomsLayer::Override => "-c rooms.enabled".to_owned(),
        RoomsLayer::ExplicitFile { path: Some(path) } => {
            format!("--config-file {}", inert(path, 300))
        }
        RoomsLayer::ExplicitFile { path: None } => "--config-file".to_owned(),
        RoomsLayer::Default | RoomsLayer::User => "the user config file".to_owned(),
    }
}

fn decisions_waiting(count: usize) -> String {
    format!(
        "{count} decision{} waiting for the writer",
        if count == 1 { "" } else { "s" }
    )
}

/// The door when this session is in no room, or rooms are off, or nothing is known yet.
fn door_sheet(door: &RoomDoor, keys: &KeyHints, width: usize, height: usize) -> Sheet {
    let mut body = vec!["Room".to_owned()];
    let back = rail(keys, &[(RoomCmd::Close, "Back")]);
    let Some(switch) = &door.switch else {
        return Sheet {
            title: "Room",
            head: Vec::new(),
            foot: Vec::new(),
            body,
            focus: None,
            focus_end: None,
            rail: vec![back],
        };
    };
    if let Some(Notice::NotSaved { enable, path }) = &door.notice {
        let (state, wanted, value) = if *enable {
            ("off", "on", "true")
        } else {
            ("on", "off", "false")
        };
        let mut text = format!("Could not save the setting. Rooms are still {state}.");
        if !path.is_empty() {
            text.push_str(&format!(
                " To turn them {wanted} yourself, set enabled = {value} under [rooms] in {}, then restart rustain.",
                inert(path, 300)
            ));
        }
        body.extend(wrap(&text, width));
        return Sheet {
            title: "Room",
            head: Vec::new(),
            foot: Vec::new(),
            body,
            focus: None,
            focus_end: None,
            rail: vec![back],
        };
    }
    if let Some(card) = door
        .cards
        .iter()
        .find(|card| card.state == ReceivedState::Waiting)
        && !door_in_room_known(door)
    {
        return waiting_sheet(door, card, keys, width, height);
    }
    let higher = !matches!(switch.layer, RoomsLayer::Default | RoomsLayer::User);
    if higher {
        let state = if switch.enabled { "on" } else { "off" };
        body.extend(wrap(
            &format!(
                "Rooms are {state}, set by {}. Change it there, then restart rustain.",
                layer_words(&switch.layer)
            ),
            width,
        ));
        body.push(String::new());
    }
    if let Some(notice) = &door.notice {
        body.extend(wrap(&notice_text(notice), width));
        body.push(String::new());
    }
    let mut actions: Vec<(RoomCmd, &str)> = Vec::new();
    if !switch.enabled {
        if !higher {
            body.extend(wrap(
                "Rooms are off. Your rustain neither creates rooms nor receives invites.",
                width,
            ));
            body.push(String::new());
        }
        body.extend(wrap(
            "A room lets several teammates' agents work on one ticket together.",
            width,
        ));
        body.extend(wrap("You decide for your agent in every step.", width));
        if door.may_switch() {
            actions.push((RoomCmd::TurnOn, "Turn on"));
        }
    } else {
        match &door.room {
            Room::None => {
                body.extend(wrap("You are not in a room.", width));
                body.push(String::new());
                body.extend(wrap(
                    "A room is invite-only. You create it and invite agents paired with yours.",
                    width,
                ));
                if door.writer {
                    actions.push((RoomCmd::New, "New room"));
                }
                if door.may_switch() {
                    actions.push((RoomCmd::TurnOff, "Turn off"));
                }
            }
            Room::Refused(reason) => body.extend(wrap(reason.words(), width)),
            Room::Unknown | Room::In(_) => {}
        }
    }
    if !door.writer && door.waiting > 0 {
        body.push(String::new());
        body.push(decisions_waiting(door.waiting));
    }
    let mut rail_rows = Vec::new();
    if !actions.is_empty() {
        rail_rows.push(rail(keys, &actions));
    }
    rail_rows.push(back);
    Sheet {
        title: "Room",
        head: Vec::new(),
        foot: Vec::new(),
        body,
        focus: None,
        focus_end: None,
        rail: rail_rows,
    }
}

/// What a notice says, in its own words.
fn notice_text(notice: &Notice) -> String {
    match notice {
        Notice::InRoom(room) => format!("You are in \"{}\". Leave it first.", inert(room, 40)),
        Notice::InOtherSession(room) => format!(
            "Your agent is in \"{}\" in another session. Leave it there first.",
            inert(room, 40)
        ),
        Notice::Refused(reason) => reason.words().to_owned(),
        Notice::InviteRefused { who, reason } => {
            format!("{} was not invited. {}", room_record::declared(who), reason.words())
        }
        Notice::Withdrawn(room) => withdrawn_words(room),
        Notice::Plain(text) => text.clone(),
        Notice::CreatorLeave => "A creator cannot leave in this version. A creator leaves only by naming a successor or by archiving the room, and this version of the room has neither. Nothing was changed. Nobody can remove the creator either.".to_owned(),
        Notice::NotSaved { .. } => String::new(),
    }
}

fn door_in_room_known(door: &RoomDoor) -> bool {
    matches!(door.room, Room::In(_))
}

/// An accepted invite the inviter has not confirmed yet (C03), and the way to take the answer
/// back.
fn waiting_sheet(
    door: &RoomDoor,
    card: &InviteCard,
    keys: &KeyHints,
    width: usize,
    height: usize,
) -> Sheet {
    let inviter = card
        .inviter
        .alias
        .as_deref()
        .map_or_else(|| "the inviter".to_owned(), |alias| inert(alias, 40));
    let room = inert(&card.room_name, 40);
    // Blank rows are for rooms that have the height.
    let gap = |body: &mut Vec<String>| {
        if height >= 22 {
            body.push(String::new());
        }
    };
    let mut body = vec!["Room".to_owned()];
    body.extend(wrap(
        &format!("Joining {room}: accepted, waiting for {inviter} to confirm."),
        width,
    ));
    let mut rail_rows = Vec::new();
    if door.confirm_withdraw.is_some() {
        body.extend(wrap(
            &format!(
                "Withdraw your answer? If {inviter} already confirmed it, rustain leaves the room for you."
            ),
            width,
        ));
        rail_rows.push(rail(
            keys,
            &[
                (RoomCmd::Withdraw, "Withdraw"),
                (RoomCmd::Close, "Keep waiting"),
            ],
        ));
    } else {
        let waits = format!("Your answer still waits for {inviter}.");
        if door.writer {
            body.push(between(
                &waits,
                &format!("{} Withdraw", keys.rail(RoomCmd::Withdraw)),
                width,
            ));
        } else {
            body.extend(wrap(&waits, width));
        }
        rail_rows.push(rail(keys, &[(RoomCmd::Close, "Back")]));
    }
    gap(&mut body);
    body.extend(wrap(
        &format!(
            "{inviter}'s machine completes the join, and it is not reachable from here. Your \
             acceptance is kept. If {inviter}'s machine receives it more than 24 hours after the \
             invite, it is refused as expired and you will see why."
        ),
        width,
    ));
    gap(&mut body);
    body.extend(wrap(
        "Nothing from this room has reached your agent.",
        width,
    ));
    Sheet {
        title: "Room",
        head: Vec::new(),
        foot: Vec::new(),
        body,
        focus: None,
        focus_end: None,
        rail: rail_rows,
    }
}

pub(super) fn name_of(member: &MemberView) -> String {
    room_record::member_name(member)
}

pub(super) fn operator_of(member: &MemberView) -> String {
    room_record::declared(&member.operator_label)
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// `a, b and c`.
fn list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

fn between(left: &str, right: &str, width: usize) -> String {
    let used = geom::cells(left) + geom::cells(right);
    if used < width {
        format!("{left}{}{right}", " ".repeat(width - used))
    } else {
        format!("{left} {right}")
    }
}

fn is_you(view: &RoomView, member: &MemberView) -> bool {
    member.peer == view.you
}

/// What a sent invite says, in the words of the members block.
fn invite_state(view: &RoomView, sent: &SentInviteView, time: Option<String>) -> String {
    let at = time.map(|time| format!(" at {time}")).unwrap_or_default();
    let words = match sent.state {
        SentState::Sending => "invited, not delivered yet".to_owned(),
        SentState::Offered => "invited, waiting".to_owned(),
        SentState::RoomsOff => "rooms off on their side".to_owned(),
        SentState::NewerRustain => "needs a newer rustain".to_owned(),
        SentState::Declined(InviteDecline::Declined) => "declined".to_owned(),
        SentState::Declined(InviteDecline::Unpriced) => {
            "declined: no known price for a money budget".to_owned()
        }
        SentState::Joined { .. } => "joined".to_owned(),
        SentState::Refused(InviteRefusal::RoomFull) => {
            "accepted, but joining was refused: the room is full".to_owned()
        }
        SentState::Refused(InviteRefusal::TooManyMemberships) => {
            "accepted, but joining was refused: the room has used every membership it can ever have"
                .to_owned()
        }
        SentState::Refused(InviteRefusal::Expired) | SentState::Expired => {
            "invite expired after 24 h".to_owned()
        }
        SentState::Refused(InviteRefusal::TermsChanged) => {
            "accepted, but joining was refused: the terms changed".to_owned()
        }
        SentState::Refused(_) => "accepted, but joining was refused".to_owned(),
        SentState::Voided(_) => format!("invite void: {}", void_reason(view, sent)),
    };
    format!("{words}{at}")
}

fn void_reason(view: &RoomView, sent: &SentInviteView) -> &'static str {
    let found = view
        .voids
        .iter()
        .find(|void| void.entry == sent.invite && void.kind == EntryKind::Invite);
    match found.map(|void| void.why) {
        Some(VoidWhy::TermsChanged {
            topic: true,
            budget: true,
        }) => "the budget and the topic changed",
        Some(VoidWhy::TermsChanged { topic: true, .. }) => "the topic changed",
        Some(VoidWhy::TermsChanged { budget: true, .. }) => "the budget changed",
        _ => "the room's terms changed",
    }
}

fn invite_label(sent: &SentInviteView) -> String {
    sent.alias
        .as_deref()
        .map_or_else(|| "paired agent".to_owned(), room_record::declared)
}

/// The chip line: up to four names, then `+N`.
fn chips(view: &RoomView) -> String {
    let mut chips: Vec<String> = Vec::new();
    for member in view
        .members
        .iter()
        .filter(|member| member.state == MemberStateView::Current)
    {
        let mut chip = name_of(member);
        if is_you(view, member) {
            chip.push_str(" (you)");
        } else if lifecycle::unreachable(view, member) {
            chip.push_str(" (not reachable)");
        } else if member
            .introduced_by
            .as_ref()
            .is_some_and(|by| *by != view.you)
        {
            chip.push_str(" (introduced)");
        }
        chips.push(chip);
    }
    for sent in view
        .sent
        .iter()
        .filter(|sent| !matches!(sent.state, SentState::Joined { .. }))
    {
        let word = match sent.state {
            SentState::Sending | SentState::Offered => "invited",
            SentState::RoomsOff => "rooms off",
            SentState::NewerRustain => "needs update",
            SentState::Declined(_) => "declined",
            SentState::Refused(InviteRefusal::RoomFull) => "full",
            SentState::Refused(_) => "refused",
            SentState::Expired => "expired",
            SentState::Voided(_) => "void",
            SentState::Joined { .. } => continue,
        };
        chips.push(format!("{} ({word})", invite_label(sent)));
    }
    let shown = chips.len().min(4);
    let mut line = chips[..shown].join(", ");
    if chips.len() > shown {
        line.push_str(&format!(" +{}", chips.len() - shown));
    }
    line
}

fn current_members(view: &RoomView) -> Vec<&MemberView> {
    view.members
        .iter()
        .filter(|member| member.state == MemberStateView::Current)
        .collect()
}

fn member_row_text(view: &RoomView, member: &MemberView, marker: &str) -> String {
    let you = if is_you(view, member) { " (you)" } else { "" };
    let mut text = format!(
        "{marker}{}{}  {}{you}",
        geom::pad_right(&name_of(member), 9),
        geom::pad_right(&format!("[{}]", inert(&member.domain, 12)), 12),
        operator_of(member),
    );
    let mut notes: Vec<String> = Vec::new();
    if !view.talks() && member.creator {
        // A room of the first profile has no mediator entry: its page keeps the old words.
        notes.push("creator, mediator, integrator".to_owned());
    } else if view.talks() && (member.creator || member.mediator) {
        let mut roles = Vec::new();
        if member.creator {
            roles.push("creator");
        }
        if member.mediator {
            roles.push("mediator");
        }
        if member.creator {
            roles.push("integrator");
        }
        notes.push(roles.join(", "));
    } else if let Some(role) = lifecycle::role_note(member) {
        notes.push(role.to_owned());
    }
    if !member.creator
        && let Some(by) = &member.introduced_by
        && !is_you(view, member)
        && *by != view.you
        && let Some(introducer) = view.members.iter().find(|other| other.peer == *by)
    {
        notes.push(format!("introduced by {}", operator_of(introducer)));
    }
    if lifecycle::unreachable(view, member) {
        notes.push("not reachable from here".to_owned());
    }
    if let Some(note) = super::fallback::member_note(view, member) {
        notes.push(note);
    }
    if member.state == MemberStateView::Current
        && let Some(note) = super::spend::member_note(view, &member.peer)
    {
        notes.push(note);
    }
    match member.state {
        MemberStateView::Current => {}
        MemberStateView::Left => notes.push("left the room".to_owned()),
        MemberStateView::Removed => notes.push("removed from the room".to_owned()),
    }
    if !notes.is_empty() {
        text.push_str("  ");
        text.push_str(&notes.join(", "));
    }
    text
}

/// Where this host's own agent stands in the room.
fn my_state(view: &RoomView) -> Option<MemberStateView> {
    view.members
        .iter()
        .find(|member| member.peer == view.you)
        .map(|member| member.state)
}

fn room_sheet(
    door: &RoomDoor,
    view: &RoomView,
    keys: &KeyHints,
    width: usize,
    height: usize,
) -> Sheet {
    let current = current_members(view);
    let creator = view.members.iter().find(|member| member.creator);
    let you_create = creator.is_some_and(|member| is_you(view, member));
    let mine = my_state(view);
    let former = matches!(mine, Some(MemberStateView::Left | MemberStateView::Removed));
    // A copy that was left or removed, and a client that only watches, read and act on nothing.
    let read_only = former
        || !door.writer
        || view.audience == ViewAudience::Observer
        || !lifecycle::active(view);
    let created = match mine {
        Some(MemberStateView::Removed) => "removed".to_owned(),
        Some(MemberStateView::Left) => "left".to_owned(),
        // The first membership is the one that made the room, whoever holds the creator's
        // authority now.
        _ if you_create
            && view
                .members
                .first()
                .is_some_and(|member| is_you(view, member)) =>
        {
            "you created it".to_owned()
        }
        _ if you_create => "you are the creator".to_owned(),
        _ => view.members.first().map_or_else(String::new, |member| {
            format!("{} created it", operator_of(member))
        }),
    };
    let right = if let Some(word) = lifecycle::closed_word(view) {
        word.to_owned()
    } else if current.len() > 1 && !former {
        format!("{} | {created}", plural(current.len(), "member", "members"))
    } else {
        created
    };
    let mut head = vec![between(
        &format!("Room > {}", inert(&view.name, 40)),
        &right,
        width,
    )];
    head.extend(wrap(&inert(&view.topic, 100), width));
    let fold = format!(
        "{} {}",
        keys.rail(RoomCmd::Members),
        if door.members_open { "Fold" } else { "Members" }
    );
    let chips = if matches!(view.phase, PhaseView::Ended) {
        "No members remain.".to_owned()
    } else {
        chips(view)
    };
    head.push(between(&chips, &fold, width));
    match mine {
        Some(MemberStateView::Removed) => head.extend(wrap(
            &format!(
                "Removed: {} removed your agent. This copy is read-only.",
                creator.map_or_else(|| "the creator".to_owned(), operator_of)
            ),
            width,
        )),
        Some(MemberStateView::Left) => head.extend(wrap(
            "Left: you left this room. This copy is read-only.",
            width,
        )),
        _ => {}
    }
    head.extend(lifecycle::band_rows(view, width));
    head.extend(super::fallback::band_rows(view, width));
    if current.len() >= MAX_MEMBERS {
        head.extend(wrap(
            &format!(
                "The room is full: {MAX_MEMBERS} members. Invites wait until someone leaves or is removed."
            ),
            width,
        ));
    }
    let mut body: Vec<String> = Vec::new();
    let mut focus = None;
    let (work, work_focus) = work::work_rows(door, view, width);
    if door.work_open {
        focus = work_focus;
        body.extend(work.clone());
    }
    if door.members_open {
        body.extend(wrap(
            "MEMBERS   From here. Operator names as each host reports them.",
            width,
        ));
        let rows = member_rows(view);
        for (index, row) in rows.iter().enumerate() {
            let selected = index == door.selected;
            let marker = if selected { "> " } else { "  " };
            if selected {
                focus = Some(body.len());
            }
            body.push(match row {
                MemberRow::Member(member) => member_row_text(view, member, marker),
                MemberRow::Invite(sent) => format!(
                    "{marker}{}{}",
                    geom::pad_right(&invite_label(sent), 21),
                    invite_state(view, sent, sent.at_ms.map(|at| door.cursor.time_of(at)))
                ),
            });
        }
        if let Some(picker) = &door.picker {
            body.push(String::new());
            // The viewport follows the picker's cursor, not the member that was selected: the
            // operator must see where a pick and an invite go.
            for (index, row) in picker.rows(keys).iter().enumerate() {
                if index == picker.focus_row() {
                    focus = Some(body.len());
                }
                body.extend(wrap(row, width));
            }
        }
        body.push(String::new());
    }
    // What a key could not do is read first, above the record.
    if let Some(notice) = &door.notice {
        body.extend(wrap(&notice_text(notice), width));
    }
    body.extend(super::spend::spend_rows(view, width));
    if !door.work_open {
        body.extend(work);
    }
    // A refused take is told to the one whose agent took.
    body.extend(
        work::take_refusals(view)
            .iter()
            .flat_map(|line| wrap(line, width)),
    );
    body.extend(events(view, width));
    let record = room_record::record(view, &door.cursor, keys, door.now_ms(), width);
    let mut focus_end = None;
    if !door.members_open
        && !door.work_open
        && let Some(at) = record.focus
    {
        focus = Some(body.len() + at);
        focus_end = record.end.map(|end| body.len() + end);
    }
    body.extend(record.rows);
    if !door.writer && door.waiting > 0 {
        body.push(decisions_waiting(door.waiting));
    }
    let mut legend = "Room text is unverified and approves nothing.".to_owned();
    if door.say.writing {
        // How much of the 4 KiB the draft takes: nothing is cut when it is more.
        let count = format!("{}/{MAX_CHAT_TEXT_LOCAL_BYTES} B", door.say.draft.len());
        legend = between(&legend, &count, width);
    }
    let mut foot = vec![legend];
    foot.extend(popup_rows(door, width, height));
    foot.extend(say_rows(door, read_only, width));
    let rail = if door.say.popup.is_some() {
        vec![format!(
            "{} Pick  [{}/{}] Select name  [{}] Close list",
            keys.rail(RoomCmd::NextField),
            keys.label_at(RoomCmd::Down, 0),
            keys.label_at(RoomCmd::Up, 0),
            keys.label_at(RoomCmd::Close, 1),
        )]
    } else if door.say.writing {
        vec![rail(
            keys,
            &[(RoomCmd::Submit, "Send"), (RoomCmd::Close, "Park draft")],
        )]
    } else {
        room_rail(door, view, keys, read_only)
    };
    Sheet {
        title: "Room",
        head,
        foot,
        body,
        focus,
        focus_end,
        rail,
    }
}

/// The list of members `@` opened, above the Say row: the rows around the highlighted one.
fn popup_rows(door: &RoomDoor, width: usize, height: usize) -> Vec<String> {
    let Some(popup) = door.say.popup else {
        return Vec::new();
    };
    let choices = door.choices();
    let mut rows = Vec::new();
    rows.extend(wrap(
        &match door.ambiguous_name() {
            Some(name) => format!("Two members are named {name}. Pick one."),
            None => "Name an agent. Only a named agent is woken.".to_owned(),
        },
        width,
    ));
    if choices.is_empty() {
        rows.push("  No member matches.".to_owned());
        return rows;
    }
    let shown = if height < 20 { 3 } else { 5 };
    let cursor = popup.cursor.min(choices.len() - 1);
    let first = (cursor + 1).saturating_sub(shown);
    for (index, choice) in choices.iter().enumerate().skip(first).take(shown) {
        let marker = if index == cursor { "> " } else { "  " };
        let you = if choice.you { " (you)" } else { "" };
        rows.push(geom::truncate_to_width(
            &format!(
                "{marker}{}  [{}]  {}{you}",
                choice.name, choice.domain, choice.operator
            ),
            width,
        ));
    }
    rows
}

/// The Say row, or the sentence that says there is none.
fn say_rows(door: &RoomDoor, read_only: bool, width: usize) -> Vec<String> {
    if read_only {
        return wrap(
            "Read-only. Posting, taking, inviting and accepting are off.",
            width,
        );
    }
    let say = &door.say;
    let mut rows = Vec::new();
    if let Some(error) = &say.error {
        rows.extend(wrap(
            &if say.verbatim {
                error.clone()
            } else {
                format!("Not sent: {error} Your draft is kept.")
            },
            width,
        ));
    }
    // A draft longer than the row shows its end, and a mark says its beginning is not shown.
    let tail = |text: &str, room: usize| {
        if geom::cells(text) <= room {
            text.to_owned()
        } else {
            format!("…{}", geom::clip_tail(text, room.saturating_sub(1)))
        }
    };
    rows.push(if say.sending.is_some() {
        "Sending...".to_owned()
    } else if say.writing {
        let flat = say.draft.replace('\n', " ");
        format!("Say: {}_", tail(&flat, width.saturating_sub(7)))
    } else if say.draft.is_empty() && door.names_enabled() {
        "Say to the room. Name an agent with @ to wake it.".to_owned()
    } else if say.draft.is_empty() {
        "Say to the room.".to_owned()
    } else {
        let flat = say.draft.replace('\n', " ");
        format!(
            "Say (draft kept): {}",
            tail(&flat, width.saturating_sub(18))
        )
    });
    rows
}

/// The two rail rows of the room: what the selected row can do now, then how to move.
fn room_rail(door: &RoomDoor, view: &RoomView, keys: &KeyHints, read_only: bool) -> Vec<String> {
    let mut actions: Vec<(RoomCmd, &str)> = Vec::new();
    if door.work_open {
        if !view.items.is_empty() {
            actions.push((RoomCmd::Submit, "Open"));
        }
    } else if !door.members_open {
        if door.cursor.on_card(view) {
            actions.push((RoomCmd::Submit, "Show or fold"));
        } else if door.cursor.on_post(view) {
            actions.push((RoomCmd::Details, "Details"));
        } else if let Some(work) = door.cursor.selected_contribution(view) {
            // What Enter does on a contribution depends on where its body stands.
            match work.body {
                BodyState::NotFetched => actions.push((RoomCmd::Submit, "Fetch body")),
                BodyState::Fetching => {
                    let waited = door
                        .cursor
                        .fetch_started(&work.entry)
                        .map_or(0, |at| door.now_ms().saturating_sub(at) / 1000);
                    if waited >= room_record::FETCH_PATIENCE_SECS {
                        actions.push((RoomCmd::Submit, "Retry fetch"));
                    } else {
                        actions.push((RoomCmd::Close, "Cancel fetch"));
                    }
                }
                BodyState::Matches => actions.push((RoomCmd::Submit, "Read body")),
                BodyState::Unavailable | BodyState::Mismatch => {
                    actions.push((RoomCmd::Submit, "Retry fetch"));
                }
                BodyState::Unsupported => {}
            }
            if !read_only && work.body == BodyState::Matches {
                actions.push((RoomCmd::Share, "Share with my agent"));
            }
        }
    }
    if !read_only && !door.members_open && !door.work_open {
        let target = door.cursor.share_target(view);
        if !target.is_empty() {
            actions.push((
                RoomCmd::Share,
                if door.cursor.all_shared(&target) {
                    "Stop sharing"
                } else {
                    "Share with my agent"
                },
            ));
        }
    }
    if !read_only {
        actions.push((RoomCmd::Say, "Say"));
    }
    if !read_only && door.members_open {
        if invite_again(view, door.selected).is_some() {
            actions.push((RoomCmd::Invite, "Invite again"));
        } else if lifecycle::you_create(view) {
            actions.push((RoomCmd::Invite, "Invite"));
        }
        if lifecycle::manager(view) && removable(view, door.selected).is_some() {
            actions.push((RoomCmd::Remove, "Remove"));
        }
        if let Some(label) = lifecycle::coop_label(view, door.selected) {
            actions.push((RoomCmd::Coop, label));
        }
    }
    if door.items_known(view) {
        if door.releasable(view).is_some() {
            actions.push((RoomCmd::Release, "Release"));
        } else if let Some(label) = door.stop_release_label(view) {
            actions.push((RoomCmd::Release, label));
        }
        if door.work_open && lifecycle::you_create(view) {
            actions.push((RoomCmd::Mediator, "Mediator of item"));
        }
        actions.push((
            RoomCmd::Work,
            if door.work_open {
                "Fold items"
            } else {
                "Work items"
            },
        ));
        if door.can_post_items() {
            actions.push((RoomCmd::PostItem, "Post item"));
        }
    }
    if !read_only && super::spend::limits_known(view) {
        actions.push((RoomCmd::Limit, "Your limit"));
    }
    if !read_only {
        actions.push((RoomCmd::Actions, "Actions"));
    }
    actions.push((
        RoomCmd::Members,
        if door.members_open {
            "Fold members"
        } else {
            "Members"
        },
    ));
    if door.can_leave() {
        actions.push((RoomCmd::Leave, "Leave"));
    }
    let mut second = format!(
        "[{}/{}] Select {}  ",
        keys.label_at(RoomCmd::Down, 1),
        keys.label_at(RoomCmd::Up, 1),
        if door.members_open {
            "member"
        } else if door.work_open {
            "item"
        } else {
            "entry"
        }
    );
    second.push_str(&rail(keys, &[(RoomCmd::Close, "Back")]));
    vec![rail(keys, &actions), second]
}

/// The member the selected row names, when the creator may remove it.
pub(super) fn removable(view: &RoomView, selected: usize) -> Option<PeerId> {
    match member_rows(view).into_iter().nth(selected)? {
        MemberRow::Member(member)
            if !member.creator && member.state == MemberStateView::Current =>
        {
            Some(member.peer.clone())
        }
        _ => None,
    }
}

/// Set-up events: who joined, who was invited, and joins that were refused.
fn events(view: &RoomView, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let others: Vec<&MemberView> = current_members(view)
        .into_iter()
        .filter(|member| !member.creator)
        .collect();
    let you_create = view
        .members
        .iter()
        .any(|member| member.creator && is_you(view, member));
    if you_create {
        let invited: Vec<String> = view.sent.iter().map(invite_label).collect();
        if !invited.is_empty() {
            rows.push(format!("  Room set up: you invited {}", list(&invited)));
        }
    }
    if !others.is_empty() {
        let joined: Vec<String> = others
            .iter()
            .map(|member| {
                if is_you(view, member) {
                    "you".to_owned()
                } else {
                    operator_of(member)
                }
            })
            .collect();
        rows.push(format!("  Room set up: {} joined", list(&joined)));
    }
    // The earlier joins are folded into the line above; the latest one is spelled out.
    if let Some(member) = others.last() {
        let introduced = member
            .introduced_by
            .as_ref()
            .is_some_and(|by| *by != view.you)
            && !is_you(view, member);
        let who = if is_you(view, member) {
            "you".to_owned()
        } else {
            format!(
                "{} ({}{})",
                name_of(member),
                operator_of(member),
                if introduced { ", introduced" } else { "" }
            )
        };
        rows.push(format!("  {who} joined with its own limit"));
    }
    for sent in &view.sent {
        if let SentState::Refused(InviteRefusal::RoomFull) = sent.state {
            rows.push(format!(
                "  {} accepted, but joining was refused: the room is full.",
                invite_label(sent)
            ));
        }
    }
    rows.into_iter()
        .flat_map(|row| wrap_hanging(row.trim_start(), "  ", "  ", width))
        .collect()
}

fn figure(text: &str, width: usize, caret: bool) -> String {
    let mut shown = text.to_owned();
    if caret {
        shown.push('_');
    }
    let shown = geom::clip_tail(&shown, width).to_owned();
    geom::pad_right(&shown, width)
}

/// A figure in a box that grows to hold every digit typed: a number is never shown by its tail.
fn grown(text: &str, least: usize, caret: bool) -> String {
    let width = least.max(geom::cells(text) + usize::from(caret));
    figure(text, width, caret)
}

fn form_sheet(form: &Form, keys: &KeyHints, width: usize, height: usize) -> Sheet {
    let at = |field: Field| form.on == field;
    let value_width = width.saturating_sub(14).clamp(8, 56);
    let roomy = height >= 22;
    let mut body = vec!["Room > New room".to_owned()];
    // What is happening, or what went wrong, stays pinned in sight whichever field has the
    // focus.
    let mut head = Vec::new();
    if form.creating {
        head.push("Creating...".to_owned());
    }
    if let Some(error) = &form.error {
        head.extend(wrap(error, width));
    }
    if roomy {
        body.push(String::new());
    }
    let mut focus = 0;
    if at(Field::Name) {
        focus = body.len();
    }
    body.push(format!(
        "Name        [{}]",
        figure(&form.name, value_width.min(40), at(Field::Name))
    ));
    if at(Field::Topic) {
        focus = body.len();
    }
    body.push(format!(
        "Topic       [{}]",
        figure(&form.topic, value_width, at(Field::Topic))
    ));
    for (label, note, money, tokens, money_at, tokens_at) in [
        (
            "Budget",
            "All agents' spend together.",
            &form.budget_money,
            &form.budget_tokens,
            Field::BudgetMoney,
            Field::BudgetTokens,
        ),
        (
            "Your limit",
            "Only your agent stops there.",
            &form.limit_money,
            &form.limit_tokens,
            Field::LimitMoney,
            Field::LimitTokens,
        ),
    ] {
        let line = format!(
            "{}$[{}] and tokens [{}]",
            geom::pad_right(label, 12),
            grown(money, 6, at(money_at)),
            grown(tokens, 7, at(tokens_at)),
        );
        if at(money_at) || at(tokens_at) {
            focus = body.len();
        }
        if geom::cells(&line) + 2 + geom::cells(note) <= width {
            body.push(format!("{line}  {note}"));
        } else {
            body.push(line);
            body.push(format!("{}{note}", " ".repeat(12)));
        }
    }
    if roomy {
        body.push(String::new());
    }
    body.push("Invite agents paired with you (an invite expires after 24 hours):".to_owned());
    match &form.peers {
        None => body.push("Looking for paired agents...".to_owned()),
        Some(peers) if peers.is_empty() => body.push("No agent is paired with you yet.".to_owned()),
        Some(peers) => {
            for (index, peer) in peers.iter().enumerate() {
                let here = at(Field::Picker) && index == form.cursor;
                if here {
                    focus = body.len();
                }
                body.push(format!(
                    "{}[{}] {}  remote",
                    if here { "> " } else { "  " },
                    if form.picked.get(index).copied().unwrap_or(false) {
                        "x"
                    } else {
                        " "
                    },
                    geom::pad_right(&inert(&peer.alias, 24), 8),
                ));
            }
        }
    }
    if roomy {
        body.push(String::new());
        body.extend(wrap(
            "You will be the creator, and your agent the mediator. Nobody else sees the room \
             until they accept. Each invited operator sees what you wrote above, sets their own \
             limit, and accepts or declines. Everyone in the room sees your limit, your spend \
             and the fallback setting.",
            width,
        ));
    } else {
        body.extend(wrap(
            "You will be the creator. Nobody else sees the room until they accept. Everyone in \
             the room sees your limit, your spend and the fallback setting.",
            width,
        ));
    }
    let create = match form.picked_count() {
        0 => "Create".to_owned(),
        count => format!("Create and invite {count}"),
    };
    let first = format!(
        "{} {create}  {} Next field  {} Pick  {} Cancel",
        keys.rail(RoomCmd::Submit),
        keys.rail(RoomCmd::NextField),
        keys.rail(RoomCmd::Toggle),
        keys.rail(RoomCmd::Close),
    );
    Sheet {
        title: "New room",
        head,
        foot: Vec::new(),
        body,
        focus: Some(focus),
        focus_end: None,
        rail: vec![
            first,
            format!(
                "[{}/{}] Select agent",
                keys.label_at(RoomCmd::Down, 1),
                keys.label_at(RoomCmd::Up, 1)
            ),
        ],
    }
}

/// Put `sheet` on `buf` inside a titled box: the head pinned on top, the rail pinned at the
/// bottom, the foot above it, and the body scrolling in between with the focused row in view.
/// The body keeps at least one row: when the box is too small the foot and then the head give
/// way, never the body or the rail.
pub(super) fn render(area: Rect, buf: &mut Buffer, sheet: &Sheet) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    Clear.render(area, buf);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" Inspector: {} ", sheet.title));
    let inner = block.inner(area);
    block.render(area, buf);
    let width = usize::from(inner.width);
    let height = usize::from(inner.height);
    // A rail item is never cut: items that do not fit one row go on the next.
    let rail: Vec<String> = sheet
        .rail
        .iter()
        .flat_map(|row| pack_items(row, width))
        .collect();
    let rail_rows = rail.len().min(height.saturating_sub(1));
    let (head, _) = expand(&sheet.head, None, width);
    let (foot, _) = expand(&sheet.foot, None, width);
    let spare = height - rail_rows;
    let foot_rows = foot.len().min(spare.saturating_sub(1));
    let head_rows = head.len().min(spare.saturating_sub(foot_rows + 1));
    let room = spare - foot_rows - head_rows;
    // A row wider than the box wraps under its own indent; nothing is cut without a mark.
    let (body, focus) = expand(&sheet.body, sheet.focus, width);
    // The focused entry is shown whole when it fits. When it is taller than the body it starts
    // on the first row and its last row says how many rows are below.
    let end = sheet.focus_end.map(|end| {
        let upto = sheet.body.get(..=end).unwrap_or(&sheet.body);
        expand(upto, None, width).0.len().saturating_sub(1)
    });
    let mut cut_below = 0;
    let first = match (focus, end) {
        (Some(start), Some(end)) if end + 1 - start.min(end) > room => {
            cut_below = end + 2 - (start + room);
            start
        }
        (Some(_), Some(end)) if end >= room => end + 1 - room,
        (Some(focus), _) if focus >= room => focus + 1 - room,
        _ => 0,
    };
    let plain = Style::default();
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let mut y = inner.y;
    let mut put = |buf: &mut Buffer, text: &str, style: Style| {
        buf.set_stringn(inner.x, y, text, width, style);
        y += 1;
    };
    for text in head.iter().take(head_rows) {
        put(buf, text, plain);
    }
    let mark = format!("  … {cut_below} more rows below. A taller window shows them.");
    let take = if cut_below > 0 {
        room.saturating_sub(1)
    } else {
        room
    };
    let shown: Vec<&String> = body.iter().skip(first).take(take).collect();
    let mut painted = shown.len();
    for text in shown {
        put(buf, text, if text.starts_with("> ") { bold } else { plain });
    }
    if cut_below > 0 && room > 0 {
        put(buf, &mark, plain);
        painted += 1;
    }
    for _ in painted..room {
        put(buf, "", plain);
    }
    // The foot keeps the end of its rows (the Say row's cursor), so it is cut from the top.
    for text in foot.iter().skip(foot.len() - foot_rows) {
        put(buf, text, plain);
    }
    for text in rail.iter().take(rail_rows) {
        put(buf, text, plain);
    }
}

/// `rows` with every row wider than `width` wrapped under the indent it starts with (a
/// selection marker counts as indent), and where the focused row now begins.
fn expand(rows: &[String], focus: Option<usize>, width: usize) -> (Vec<String>, Option<usize>) {
    let mut out = Vec::with_capacity(rows.len());
    let mut at = None;
    for (index, row) in rows.iter().enumerate() {
        if focus == Some(index) {
            at = Some(out.len());
        }
        if geom::cells(row) <= width {
            out.push(row.clone());
            continue;
        }
        let body = row.trim_start();
        let lead = &row[..row.len() - body.len()];
        let (first, rest) = if let Some(text) = body.strip_prefix("> ") {
            (format!("{lead}> "), (text, format!("{lead}  ")))
        } else {
            (lead.to_owned(), (body, lead.to_owned()))
        };
        out.extend(wrap_hanging(rest.0, &first, &rest.1, width));
    }
    (out, at)
}

/// A rail row as rows of whole items: items are separated by two spaces and wrap as units.
fn pack_items(row: &str, width: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for item in row.split("  ").filter(|item| !item.is_empty()) {
        match rows.last_mut() {
            Some(last) if geom::cells(last) + 2 + geom::cells(item) <= width => {
                last.push_str("  ");
                last.push_str(item);
            }
            _ => rows.push(item.to_owned()),
        }
    }
    rows
}
