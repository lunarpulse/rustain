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
use super::words::{budget_words, inert, withdrawn_words, wrap, wrap_hanging};
use super::{Notice, Room, RoomDoor};
use crate::adapters::shared_room::{
    EntryKind, InviteCard, InviteDecline, InviteRefusal, MAX_MEMBERS, MemberStateView, MemberView,
    ReceivedState, RoomView, RoomsLayer, SentInviteView, SentState, VoidWhy,
};
use crate::adapters::tui::keymap::KeyHints;
use crate::adapters::tui::keymap::table_room::RoomCmd;
use crate::adapters::tui::text_geometry as geom;
use crate::domain::models::PeerId;

/// What a screen paints: the title, the rows, the row to keep in view, and the rail.
pub(super) struct Sheet {
    pub title: &'static str,
    pub body: Vec<String>,
    pub focus: Option<usize>,
    pub rail: Vec<String>,
}

/// One row of the members block: a member, or an invite that did not (yet) become one.
pub(super) enum MemberRow<'a> {
    Member(&'a MemberView),
    Invite(&'a SentInviteView),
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
    if let Some(form) = &door.form {
        return form_sheet(form, keys, width, height);
    }
    if let (Some(room), true) = (door_in_room(door), door.enabled()) {
        return room_sheet(door, room, keys, width);
    }
    door_sheet(door, keys, width, height)
}

fn door_in_room(door: &RoomDoor) -> Option<&RoomView> {
    match &door.room {
        Room::In(view) => Some(view),
        _ => None,
    }
}

fn rail(keys: &KeyHints, items: &[(RoomCmd, &str)]) -> String {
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
            body,
            focus: None,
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
            body,
            focus: None,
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
        body,
        focus: None,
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
        Notice::Withdrawn(room) => withdrawn_words(room),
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
    if door.confirm_withdraw {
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
        body,
        focus: None,
        rail: rail_rows,
    }
}

fn name_of(member: &MemberView) -> String {
    inert(&member.agent_name, 24)
}

fn operator_of(member: &MemberView) -> String {
    inert(&member.operator_label, 24)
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
fn invite_state(view: &RoomView, sent: &SentInviteView) -> String {
    match sent.state {
        SentState::Sending => "invited, not delivered yet".to_owned(),
        SentState::Offered => "invited, waiting".to_owned(),
        SentState::RoomsOff => "rooms off on their side".to_owned(),
        SentState::Declined(InviteDecline::Declined) => "declined".to_owned(),
        SentState::Declined(InviteDecline::Unpriced) => {
            "declined: no known price for a money budget".to_owned()
        }
        SentState::Joined { .. } => "joined".to_owned(),
        SentState::Refused(InviteRefusal::RoomFull) => {
            "accepted, but joining was refused: the room is full".to_owned()
        }
        SentState::Refused(InviteRefusal::Expired) | SentState::Expired => {
            "invite expired after 24 h".to_owned()
        }
        SentState::Refused(InviteRefusal::TermsChanged) => {
            "accepted, but joining was refused: the terms changed".to_owned()
        }
        SentState::Refused(_) => "accepted, but joining was refused".to_owned(),
        SentState::Voided(_) => format!("invite void: {}", void_reason(view, sent)),
    }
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
        .map_or_else(|| "paired agent".to_owned(), |alias| inert(alias, 24))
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
    if member.creator {
        notes.push("creator, mediator, integrator".to_owned());
    } else if let Some(by) = &member.introduced_by
        && !is_you(view, member)
        && *by != view.you
        && let Some(introducer) = view.members.iter().find(|other| other.peer == *by)
    {
        notes.push(format!("introduced by {}", operator_of(introducer)));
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

fn room_sheet(door: &RoomDoor, view: &RoomView, keys: &KeyHints, width: usize) -> Sheet {
    let current = current_members(view);
    let creator = view.members.iter().find(|member| member.creator);
    let you_create = creator.is_some_and(|member| is_you(view, member));
    let created = if you_create {
        "you created it".to_owned()
    } else {
        creator.map_or_else(String::new, |member| {
            format!("{} created it", operator_of(member))
        })
    };
    let right = if current.len() > 1 {
        format!("{} | {created}", plural(current.len(), "member", "members"))
    } else {
        created
    };
    let mut body = vec![between(
        &format!("Room > {}", inert(&view.name, 40)),
        &right,
        width,
    )];
    body.extend(wrap(&inert(&view.topic, 100), width));
    let fold = format!(
        "{} {}",
        keys.rail(RoomCmd::Members),
        if door.members_open { "Fold" } else { "Members" }
    );
    body.push(between(&chips(view), &fold, width));
    if current.len() >= MAX_MEMBERS {
        body.extend(wrap(
            &format!(
                "The room is full: {MAX_MEMBERS} members. Invites wait until someone leaves or is removed."
            ),
            width,
        ));
    }
    let mut focus = None;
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
                    invite_state(view, sent)
                ),
            });
        }
        body.push(String::new());
    }
    body.push(budget_line(view));
    body.push("Room text is unverified and approves nothing.".to_owned());
    body.extend(events(view, width));
    if !door.writer && door.waiting > 0 {
        body.push(decisions_waiting(door.waiting));
    }
    if let Some(notice) = &door.notice {
        body.extend(wrap(&notice_text(notice), width));
    }
    let mut actions: Vec<(RoomCmd, &str)> = Vec::new();
    if door.writer && door.members_open && invite_again(view, door.selected).is_some() {
        actions.push((RoomCmd::Invite, "Invite again"));
    }
    actions.push((
        RoomCmd::Members,
        if door.members_open {
            "Fold members"
        } else {
            "Members"
        },
    ));
    let mut rail_rows = vec![rail(keys, &actions)];
    let mut second = String::new();
    if door.members_open {
        second.push_str(&format!(
            "[{}/{}] Select member  ",
            keys.label_at(RoomCmd::Down, 1),
            keys.label_at(RoomCmd::Up, 1)
        ));
    }
    second.push_str(&rail(keys, &[(RoomCmd::Close, "Back")]));
    rail_rows.push(second);
    Sheet {
        title: "Room",
        body,
        focus,
        rail: rail_rows,
    }
}

/// The spend line: nobody has reported spend in this version of the room.
fn budget_line(view: &RoomView) -> String {
    format!(
        "Spend  unknown of {} budget  (no report yet)",
        budget_words(&view.budget)
    )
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

fn form_sheet(form: &Form, keys: &KeyHints, width: usize, height: usize) -> Sheet {
    let at = |field: Field| form.on == field;
    let value_width = width.saturating_sub(14).clamp(8, 56);
    let roomy = height >= 22;
    let mut body = vec!["Room > New room".to_owned()];
    // What is happening, or what went wrong, is read first.
    if form.creating {
        body.push("Creating...".to_owned());
    }
    if let Some(error) = &form.error {
        body.extend(wrap(error, width));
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
            figure(money, 6, at(money_at)),
            figure(tokens, 7, at(tokens_at)),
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
             limit, and accepts or declines. Everyone in the room sees each limit and each \
             member's spend.",
            width,
        ));
    } else {
        body.extend(wrap(
            "You will be the creator. Nobody else sees the room until they accept. Everyone in \
             the room sees each limit and each member's spend.",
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
        body,
        focus: Some(focus),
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

/// Put `sheet` on `buf` inside a titled box, rail pinned at the bottom.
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
    // A rail item is never cut: items that do not fit one row go on the next.
    let rail: Vec<String> = sheet
        .rail
        .iter()
        .flat_map(|row| pack_items(row, width))
        .collect();
    let rail_rows = rail.len().min(usize::from(inner.height).saturating_sub(1));
    let room = usize::from(inner.height) - rail_rows;
    // A row wider than the box wraps under its own indent; nothing is cut without a mark.
    let (body, focus) = expand(&sheet.body, sheet.focus, width);
    let first = match focus {
        Some(focus) if focus >= room => focus + 1 - room,
        _ => 0,
    };
    let plain = Style::default();
    let bold = Style::default().add_modifier(Modifier::BOLD);
    for (offset, text) in body.iter().skip(first).take(room).enumerate() {
        let style = if text.starts_with("> ") { bold } else { plain };
        let y = inner.y + u16::try_from(offset).unwrap_or(u16::MAX);
        buf.set_stringn(inner.x, y, text, width, style);
    }
    let rail_top = inner.y + inner.height - u16::try_from(rail_rows).unwrap_or(0);
    for (offset, text) in rail.iter().take(rail_rows).enumerate() {
        let y = rail_top + u16::try_from(offset).unwrap_or(u16::MAX);
        buf.set_stringn(inner.x, y, text, width, plain);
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
