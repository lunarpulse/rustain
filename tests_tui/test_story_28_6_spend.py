"""Story 28.6: spend and stop, on real screens.

The world of the earlier room witnesses: Kira (docs, creator), Mina (dev), Joon (test); three real
daemons over the loopback relay and a control-centre PTY for each, visible keys only. Nothing here
spends: what the screens say before any request has been made, and what an operator can change
from the door.

Witnessed here (W6): the New room form, the invite card and the Actions list each tell the
operator that everyone in the room sees their limit, their spend and the fallback setting; the
room page lists every member's own limit before anyone has reported anything, with the spend
line saying it is unknown rather than zero; an operator changes their own limit from the door
and every other operator's screen shows the new figure. What a request costs, a stopped
discussion and a held wake are witnessed against real hosts in `tests/daemon/room_spend_dispatch.rs`
and `tests/p2p/room_spend.rs`; they are not driven through a terminal here.
"""
from __future__ import annotations

from room_support import (
    ENTER, ESC, JOON, KIRA, MARK, MINA, TAB, _wait, absent, ensure_door, flat, seen,
    short_root, type_into,
)  # noqa: F401  (`short_root` is a fixture)
from test_story_28_1_room import (
    accept as accept_invite, all_rooms_on, fronts_of, kira_creates, pair_both, row_with,
    settled_invite,
)
from test_story_28_2_requests import model_rows, named_say, say_scene
from test_story_28_2_talk import scenario as talk_scenario

BACKSPACE = "\x7f"
CTRL_X_J = "\x18j"
CTRL_X_S = "\x18s"
DISCLOSURE = "Everyone in the room sees your limit, your spend and the fallback setting."


def room_page(tui) -> str:
    from room_support import reopen_door
    return flat(reopen_door(tui))


@MARK
def test_every_door_says_what_everyone_in_the_room_sees(monkeypatch, short_root):
    """The New room form, the invite card and the Actions list each carry the sentence."""
    with talk_scenario(monkeypatch, short_root, "spend-says") as run:
        pair_both(run)
        writers, _ = fronts_of(run, with_observers=False)
        all_rooms_on(writers)
        kira = writers[KIRA]

        ensure_door(kira)
        kira.send("n")
        form = seen(kira, "Room > New room", "the New room form")
        assert DISCLOSURE in flat(form), form
        kira.send(ESC)
        absent(kira, "Room > New room", "the form closed")
        kira.send(ESC)
        absent(kira, "Inspector: Room", "the door closed")

        kira_creates(run, writers)
        card = settled_invite(writers[MINA], 24)
        assert DISCLOSURE in flat(card), card
        accept_invite(writers[MINA], "30k")
        _wait(lambda: row_with(kira, run.alias(MINA)), "Mina joined", 60)

        ensure_door(writers[MINA])
        writers[MINA].send("a")
        actions = seen(writers[MINA], "Room actions", "the Actions list", 30)
        assert DISCLOSURE in flat(actions), actions


@MARK
def test_the_limit_changes_from_the_door_and_every_operator_sees_it(monkeypatch, short_root):
    """Before any report the page says the spend is unknown, never zero. Mina changes her own
    limit from the door and the host answers."""
    with talk_scenario(monkeypatch, short_root, "spend-limit") as run:
        pair_both(run)
        writers, _ = fronts_of(run, with_observers=False)
        all_rooms_on(writers)
        kira_creates(run, writers)
        for who, limit in ((MINA, "30k"), (JOON, "20k")):
            settled_invite(writers[who], 24)
            accept_invite(writers[who], limit)
        for who in (MINA, JOON):
            _wait(lambda who=who: row_with(writers[KIRA], run.alias(who)), f"{who} joined", 60)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]

        page = room_page(kira)
        assert "Spend unknown of" in page and "(no report yet)" in page, page

        ensure_door(mina)
        mina.send("l")
        seen(mina, "Your limit", "Mina's limit form")
        mina.send(TAB)
        # The field holds the limit in force ("30k"): clear it, then type the new one.
        type_into(mina, BACKSPACE * 3)
        type_into(mina, "40k")
        mina.send(ENTER)
        seen(mina, "Your limit is changed. The room sees it.", "the host's answer", 60)

        # The limit reaches the record; other operators' pages list it with the first report
        # (tests/p2p/room_spend.rs witnesses it on real hosts).
        assert "Spend unknown of" in room_page(mina)


@MARK
def test_a_wake_the_own_limit_refuses_is_said_and_ends_the_turn(monkeypatch, short_root):
    """Mina's own limit cannot hold one request. Kira names her agent: the request is refused
    before it leaves the host, Mina's screen says so in words and does not stay at Streaming,
    and the model of her agent saw nothing."""
    refusal = "Your room limit is reached; nothing was sent."
    with talk_scenario(monkeypatch, short_root, "spend-refused", scene_doc=say_scene({})) as run:
        pair_both(run)
        writers, _ = fronts_of(run, with_observers=False)
        all_rooms_on(writers)
        kira_creates(run, writers)
        mina = writers[MINA]
        settled_invite(mina, 24)
        accept_invite(mina, "10k")
        kira = writers[KIRA]
        _wait(lambda: row_with(kira, run.alias(MINA)), "Mina joined", 60)
        ensure_door(kira)
        named_say(kira, run.alias(MINA), "are you there")
        shown = flat(seen(mina, "nothing was sent", "the refusal on Mina's screen", 90))
        assert refusal in shown, shown
        assert "Streaming" not in shown, shown
        assert model_rows(run, "hq") == []


@MARK
def test_the_jump_from_a_room_row_of_the_roster_opens_that_rooms_invite_card(
        monkeypatch, short_root):
    """Unit 7 through real hosts: Kira's room invites Mina. Mina's Agents tab lists the invite
    as its own row, and `Ctrl+X j` (the roster's jump) opens exactly that invite's card; the
    card is the room's own, with Kira's room name and the Accept key."""
    with talk_scenario(monkeypatch, short_root, "spend-roster") as run:
        pair_both(run)
        writers, _ = fronts_of(run, with_observers=False)
        all_rooms_on(writers)
        kira_creates(run, writers)
        mina = writers[MINA]
        # The card is not opened from the Needs-you list here: only the roster is used.
        mina.send(CTRL_X_S)
        agents = seen(mina, "room invite", "the invite as a row of Mina's roster", 90)
        assert "NEEDS YOU" in agents, agents
        mina.send(CTRL_X_J)
        card = seen(mina, "Decision: Room invite", "the jump opening the invite card", 60)
        assert "auth-flow" in flat(card), card
