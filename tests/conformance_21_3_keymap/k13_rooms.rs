//! K13 — the room rows (Story 28.1, slice 7): each key reaches its command in its own context
//! and nowhere else, the table stays conflict free, acting rows are dead in a read-only client,
//! the hints read the table, and every key word of the printed room playbook is a row of the
//! registry (`ROOM_KEYS` in `src/adapters/try_pack/model.rs`, announced in the K12 allowlist).

use rustain::adapters::try_pack::ROOM_KEYS;
use rustain::adapters::tui::keymap::model::shipped_graph;
use rustain::adapters::tui::keymap::table::LeaderCmd;
use rustain::adapters::tui::keymap::table_overlay::OverlayCmd;
use rustain::adapters::tui::keymap::table_room::READ_ONLY;
use rustain::adapters::tui::keymap::{
    AvailCtx, Availability, Binding, CommandId, Context, Host, Key, KeyHints, LeaderStep, Resolved,
    RoomCmd, leader_step, resolve, table, validate,
};

const ROOM_CONTEXTS: [Context; 4] = [
    Context::RoomDoor,
    Context::RoomForm,
    Context::RoomsOn,
    Context::RoomInvite,
];

fn room_rows() -> Vec<&'static Binding> {
    table()
        .iter()
        .filter(|row| matches!(row.command, CommandId::Room(_)))
        .collect()
}

fn is_room(command: CommandId) -> bool {
    matches!(command, CommandId::Room(_))
}

/// The compact key text of the row that binds `cmd` in `context`.
fn key_of(context: Context, cmd: RoomCmd) -> String {
    table()
        .iter()
        .find(|row| row.context == context && row.command == CommandId::Room(cmd))
        .unwrap_or_else(|| panic!("{context:?} has no row for {cmd:?}"))
        .compact_label()
}

fn leader_text(cmd: LeaderCmd) -> String {
    table()
        .iter()
        .find(|row| row.command == CommandId::Leader(cmd))
        .unwrap_or_else(|| panic!("no leader row for {cmd:?}"))
        .compact_label()
}

#[test]
fn every_room_row_reaches_its_command_in_its_context_only() {
    let rows = room_rows();
    assert!(!rows.is_empty());
    for row in rows {
        let label = format!("{:?} {}", row.context, row.long_label());
        assert!(
            matches!(
                resolve(row.context, Host::Attached, row.keys),
                Resolved::Hit(hit) if hit.command == row.command && hit.context == row.context
            ),
            "{label}: attached does not reach {:?}",
            row.command
        );
        // Standalone has no room: no room context answers a key with a room command.
        if let Resolved::Hit(hit) = resolve(row.context, Host::Local, row.keys) {
            assert!(!is_room(hit.command), "{label}: reached standalone");
        }
        for context in Context::ALL {
            if ROOM_CONTEXTS.contains(&context) {
                continue;
            }
            for host in [Host::Local, Host::Attached] {
                if let Resolved::Hit(hit) = resolve(context, host, row.keys) {
                    assert!(
                        !is_room(hit.command),
                        "{label}: also reaches a room command in {context:?} ({host:?})"
                    );
                }
            }
        }
    }
}

#[test]
fn the_room_keys_conflict_with_nothing() {
    validate(table(), &shipped_graph(), &[]).expect("the shipped table is governed");
    // The two decision frames sit under `Decision`. Like every card of the queue they answer
    // on `y` and `n` (the parent's generic answer keys, resolved by the card's own context);
    // nothing else of the parent (`Esc` is Later, `Ctrl+C`, `Ctrl+Q`, `c`, scrolling) may be
    // taken from it.
    for row in room_rows()
        .into_iter()
        .filter(|row| matches!(row.context, Context::RoomsOn | Context::RoomInvite))
    {
        let parent = resolve(Context::Decision, Host::Attached, row.keys);
        let answer_key = matches!(
            &parent,
            Resolved::Hit(hit) if matches!(
                hit.command,
                CommandId::Overlay(OverlayCmd::PaneYes | OverlayCmd::PaneNo)
            )
        );
        assert!(
            answer_key || !matches!(parent, Resolved::Hit(_)),
            "{:?}: shadows a key of the decision frame",
            row.keys
        );
    }
    // The leader's follow-up is the only row on its key, in either case.
    for key in [Key::Char('o'), Key::Char('O')] {
        assert!(
            matches!(
                resolve(Context::Leader, Host::Attached, &[key]),
                Resolved::Hit(hit) if hit.command == CommandId::Leader(LeaderCmd::Rooms)
            ),
            "{key:?}"
        );
    }
}

#[test]
fn the_row_counts_are_pinned() {
    let count = |context: Context| table().iter().filter(|row| row.context == context).count();
    assert_eq!(count(Context::RoomDoor), 28);
    assert_eq!(count(Context::RoomForm), 11);
    assert_eq!(count(Context::RoomsOn), 9);
    assert_eq!(count(Context::RoomInvite), 4);
}

/// Every command is either a row or one of the three that are not: the leader's, the parent
/// frame's `Esc`, and typed text. The match is exhaustive so a new command must be placed.
fn has_no_row_of_its_own(cmd: RoomCmd) -> bool {
    match cmd {
        RoomCmd::Open | RoomCmd::Later | RoomCmd::Char(_) => true,
        RoomCmd::Close
        | RoomCmd::TurnOn
        | RoomCmd::TurnOff
        | RoomCmd::Confirm
        | RoomCmd::Keep
        | RoomCmd::New
        | RoomCmd::Members
        | RoomCmd::Invite
        | RoomCmd::NextField
        | RoomCmd::PrevField
        | RoomCmd::Up
        | RoomCmd::Down
        | RoomCmd::Toggle
        | RoomCmd::Submit
        | RoomCmd::Accept
        | RoomCmd::Decline
        | RoomCmd::Details
        | RoomCmd::Limit
        | RoomCmd::Fallback
        | RoomCmd::Withdraw
        | RoomCmd::Say
        | RoomCmd::Leave
        | RoomCmd::Remove
        | RoomCmd::Share
        | RoomCmd::Coop
        | RoomCmd::Actions
        | RoomCmd::Work
        | RoomCmd::PostItem
        | RoomCmd::Release
        | RoomCmd::Mediator
        | RoomCmd::SendBack
        | RoomCmd::Reason
        | RoomCmd::Read
        | RoomCmd::Summary
        | RoomCmd::Backspace => false,
    }
}

#[test]
fn every_command_has_a_row_or_a_named_reason_not_to() {
    for cmd in [
        RoomCmd::Open,
        RoomCmd::Close,
        RoomCmd::TurnOn,
        RoomCmd::TurnOff,
        RoomCmd::Confirm,
        RoomCmd::Keep,
        RoomCmd::New,
        RoomCmd::Members,
        RoomCmd::Invite,
        RoomCmd::NextField,
        RoomCmd::PrevField,
        RoomCmd::Up,
        RoomCmd::Down,
        RoomCmd::Toggle,
        RoomCmd::Submit,
        RoomCmd::Accept,
        RoomCmd::Decline,
        RoomCmd::Later,
        RoomCmd::Details,
        RoomCmd::Limit,
        RoomCmd::Fallback,
        RoomCmd::Withdraw,
        RoomCmd::Say,
        RoomCmd::Leave,
        RoomCmd::Remove,
        RoomCmd::Share,
        RoomCmd::Coop,
        RoomCmd::Actions,
        RoomCmd::Work,
        RoomCmd::PostItem,
        RoomCmd::Release,
        RoomCmd::Mediator,
        RoomCmd::SendBack,
        RoomCmd::Reason,
        RoomCmd::Read,
        RoomCmd::Summary,
        RoomCmd::Backspace,
    ] {
        let has_row = table()
            .iter()
            .any(|row| row.command == CommandId::Room(cmd));
        assert_eq!(has_row, !has_no_row_of_its_own(cmd), "{cmd:?}");
    }
    // `Later` is the decision frame's own `Esc`, so a card never needs a second row for it.
    for context in [Context::RoomsOn, Context::RoomInvite] {
        let Resolved::Hit(row) = resolve(context, Host::Attached, &[Key::Esc]) else {
            panic!("{context:?}: Esc is the decision frame's");
        };
        assert_eq!(row.context, Context::Decision);
    }
}

#[test]
fn acting_rows_are_dead_in_a_read_only_client_and_viewing_rows_are_not() {
    let acting = [
        RoomCmd::TurnOn,
        RoomCmd::TurnOff,
        RoomCmd::New,
        RoomCmd::Invite,
        RoomCmd::Withdraw,
        RoomCmd::Say,
        RoomCmd::Leave,
        RoomCmd::Remove,
        RoomCmd::Coop,
        RoomCmd::Share,
        RoomCmd::PostItem,
        RoomCmd::Release,
        RoomCmd::Mediator,
        RoomCmd::Fallback,
        RoomCmd::Limit,
        RoomCmd::Submit,
    ];
    let writer = AvailCtx::attached(80, false);
    let watcher = AvailCtx::attached(80, true);
    for row in table()
        .iter()
        .filter(|row| row.context == Context::RoomDoor)
    {
        let CommandId::Room(cmd) = row.command else {
            continue;
        };
        assert_eq!(
            row.availability(&writer),
            Availability::Available,
            "{cmd:?}"
        );
        let expected = if acting.contains(&cmd) {
            Availability::Unavailable(READ_ONLY)
        } else {
            Availability::Available
        };
        assert_eq!(row.availability(&watcher), expected, "{cmd:?}");
    }
}

#[test]
fn the_door_opens_attached_and_is_gated_by_a_window_beneath_it() {
    let step = |host, avail: &AvailCtx| leader_step(host, Key::Char('o'), avail, "Input");
    assert!(matches!(
        step(Host::Attached, &AvailCtx::attached(80, false)),
        LeaderStep::Run(row) if row.command == CommandId::Leader(LeaderCmd::Rooms)
    ));
    let mut under = AvailCtx::attached(80, false);
    under.frame_origin = true;
    assert!(matches!(
        step(Host::Attached, &under),
        LeaderStep::Unavailable(row, _) if row.command == CommandId::Leader(LeaderCmd::Rooms)
    ));
    // A standalone session runs the row too: it answers one sentence (`attach_room_tests`).
    assert!(matches!(
        step(Host::Local, &AvailCtx::local(80)),
        LeaderStep::Run(row) if row.command == CommandId::Leader(LeaderCmd::Rooms)
    ));
}

#[test]
fn every_hint_text_is_the_key_of_a_row() {
    let hints = KeyHints::default();
    for row in room_rows() {
        let CommandId::Room(cmd) = row.command else {
            continue;
        };
        let text = row.compact_label();
        assert!(
            (0..8).any(|index| hints.label_at(cmd, index) == text),
            "{cmd:?}: no hint names `{text}`"
        );
    }
    let turn_on = key_of(Context::RoomDoor, RoomCmd::TurnOn);
    assert_eq!(hints.rail(RoomCmd::TurnOn), format!("[{turn_on}]"));
    assert_eq!(hints.label(RoomCmd::Open), leader_text(LeaderCmd::Rooms));
    assert_eq!(hints.label(RoomCmd::Later), Key::Esc.label());
    assert_eq!(
        hints.label(RoomCmd::Close),
        format!("{}/{}", Key::Ctrl('c').compact(), Key::Esc.label())
    );
    assert_eq!(
        hints.label(RoomCmd::Char('x')),
        "?",
        "typed text has no key"
    );
}

/// The key words of the room playbook that a room row owns, as the page prints them.
fn words_of_a_row(name: &str) -> Option<String> {
    Some(match name {
        "enter" => key_of(Context::RoomForm, RoomCmd::Submit),
        "tab" => key_of(Context::RoomForm, RoomCmd::NextField),
        "shift_tab" => key_of(Context::RoomForm, RoomCmd::PrevField),
        "up" => key_of(Context::RoomForm, RoomCmd::Up),
        "down" => key_of(Context::RoomForm, RoomCmd::Down),
        "space" => key_of(Context::RoomForm, RoomCmd::Toggle),
        "ctrl_x_enter" => leader_text(LeaderCmd::Send),
        "ctrl_x_j" => leader_text(LeaderCmd::NextAttention),
        "ctrl_x_o" => leader_text(LeaderCmd::Rooms),
        "rooms_turn_on" => format!("[{}] Turn on", key_of(Context::RoomDoor, RoomCmd::TurnOn)),
        "room_new" => format!("[{}] New room", key_of(Context::RoomDoor, RoomCmd::New)),
        "room_members" => format!("[{}] Members", key_of(Context::RoomDoor, RoomCmd::Members)),
        "room_say" => format!("[{}] Say", key_of(Context::RoomDoor, RoomCmd::Say)),
        "member_coop" => format!("[{}] Co-operator", key_of(Context::RoomDoor, RoomCmd::Coop)),
        "room_actions" => format!("[{}] Actions", key_of(Context::RoomDoor, RoomCmd::Actions)),
        "room_leave" => format!("[{}] Leave", key_of(Context::RoomDoor, RoomCmd::Leave)),
        "member_invite" => format!("[{}] Invite", key_of(Context::RoomDoor, RoomCmd::Invite)),
        "invite_limit" => format!("[{}] Limit", key_of(Context::RoomInvite, RoomCmd::Limit)),
        "share_summary" => format!(
            "[{}] Share this summary",
            key_of(Context::RoomDoor, RoomCmd::Share)
        ),
        _ => return None,
    })
}

/// Plain navigation keys: the page spells them out, the registry names the key.
const NAVIGATION: [(&str, Key); 7] = [
    ("esc", Key::Esc),
    ("left", Key::Left),
    ("right", Key::Right),
    ("page_up", Key::PageUp),
    ("page_down", Key::PageDown),
    ("home", Key::Home),
    ("end", Key::End),
];

#[test]
fn the_playbook_key_words_are_the_words_of_the_registry_rows() {
    for (name, words) in ROOM_KEYS {
        if let Some(expected) = words_of_a_row(name) {
            assert_eq!(
                words, expected,
                "playbook key `{name}` drifted from its row"
            );
        } else if let Some((_, key)) = NAVIGATION.iter().find(|(known, _)| *known == name) {
            let spelled = key
                .label()
                .replace("PgUp", "Page Up")
                .replace("PgDn", "Page Down");
            assert_eq!(words, spelled, "playbook key `{name}`");
            assert!(Key::universe().contains(key), "{name}: unknown key");
        } else {
            panic!("playbook key `{name}` is checked against nothing: classify it here");
        }
    }
}
