"""Story 28.5: approvals stay home, on real screens.

The world of the earlier room witnesses: Kira (docs, creator), Mina (dev), Joon (test); three real
daemons over the loopback relay and a control-centre PTY for each, visible keys only. What a
call costs is counted on Mina's machine: a harmless `Write` makes a file, and the file is the
effect. Time is injected, never waited: Mina's daemon, a debug build, adds the whole seconds in
the file named by `RUSTAIN_DEBUG_APPROVAL_CLOCK_FILE` to the clock of the approval fallback, and
the test writes that file. Nothing here touches a configuration file to turn the fallback on:
the invite card or the Actions list does it.

Only the opt-in is witnessed on terminals here. The five-minute publication, the two clocks and the
allow that runs once are proved against real hosts, stores and the real approval runtime in
`daemon::server::room_approvals_tests` and `tests/p2p/room_approval.rs`; their terminal run is not
done (the creator's page did not show the counting band in the one attempt, which is unexplained).
The debug-only clock file (`RUSTAIN_DEBUG_APPROVAL_CLOCK_FILE`) is ready for it.
"""
from __future__ import annotations

import time

from room_support import (
    ENTER, ESC, JOON, KIRA, MARK, MINA, _press_until, _wait, absent, accept_with_limit,
    ensure_door, flat, seen, short_root,
)  # noqa: F401  (`short_root` is a fixture)
from test_story_28_1_room import (
    accept, all_rooms_on, fronts_of, kira_creates, pair_both, row_with, settled_invite,
)
from test_story_28_2_talk import scenario as talk_scenario

OK_USAGE = {"input_tokens": 10, "output_tokens": 2}
DOWN = "\x1b[B"


def tool_turn(expect, name, input_):
    return {"expect": expect, "stop_reason": "tool_use", "usage": OK_USAGE,
            "content": [{"type": "tool_use", "name": name, "input": input_}]}


def text_turn(expect, text):
    return {"expect": expect, "stop_reason": "end_turn", "usage": OK_USAGE,
            "content": [{"type": "text", "text": text}]}


def scene(mina_turns):
    return {"scene": "28-5", "personas": {
        "srv": {"turns": []}, "hq2": {"turns": []}, "hq": {"turns": mina_turns}}}


def actions_text(tui) -> str:
    """The Actions list of the room, read and closed again."""
    ensure_door(tui)
    tui.send("a")
    text = flat(seen(tui, "Room actions", "the Actions list", 30))
    tui.send(ESC)
    time.sleep(0.5)
    return text


def room_with_choices(run, fallback_for=(MINA,)):
    """Everyone paired, rooms on, Kira's room created; each invitee accepts, and the ones in
    `fallback_for` press `f` on the card first. Nothing else turns the fallback on."""
    pair_both(run)
    writers, _ = fronts_of(run, with_observers=False)
    all_rooms_on(writers)
    kira_creates(run, writers)
    for who, limit in ((MINA, "30k"), (JOON, "20k")):
        card = settled_invite(writers[who], 24)
        assert "Fallback off" in flat(card), card
        if who in fallback_for:
            _press_until(writers[who], "f", lambda screen: "Fallback on" in flat(screen),
                         "the card's choice of the fallback")
        accept_with_limit(writers[who], limit)
        absent(writers[who], "Decision: Room invite", "the card closed")
    for who in (MINA, JOON):
        _wait(lambda who=who: row_with(writers[KIRA], run.alias(who)), f"{who} joined", 60)
    return writers


@MARK
def test_the_fallback_is_off_until_an_operator_chooses_it(monkeypatch, short_root):
    """W1: an invite defaults off; Mina chose it on the card and Joon did not; Joon turns it on
    in Actions and off with `f`; Kira's own switch never moved. The Actions row says which."""
    with talk_scenario(monkeypatch, short_root, "fb-choice", scene_doc=scene([])) as run:
        writers = room_with_choices(run, fallback_for=(MINA,))
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        _wait(lambda: "Stop the approval fallback" in actions_text(mina),
              "Mina's choice on the card, written into the room", 90)
        assert "Allow the approval fallback" in actions_text(joon), "Joon never chose it"
        assert "Allow the approval fallback" in actions_text(kira), "nor did Kira"

        # Joon turns it on from the Actions list: Down to its row, Enter.
        ensure_door(joon)
        joon.send("a")
        seen(joon, "Room actions", "the Actions list", 30)
        for _ in range(5):
            joon.send(DOWN)
            time.sleep(0.2)
        joon.send(ENTER)
        seen(joon, "The approval fallback is on.", "the answer of the host", 60)
        _wait(lambda: "Stop the approval fallback" in actions_text(joon),
              "Joon's row says it is on", 90)
        # `f` turns it off again, and the host says so.
        ensure_door(joon)
        joon.send("f")
        seen(joon, "The approval fallback is off.", "the revoke", 60)
        _wait(lambda: "Allow the approval fallback" in actions_text(joon),
              "Joon's row says it is off", 90)
        assert "Stop the approval fallback" in actions_text(mina), "Mina's stays on"
