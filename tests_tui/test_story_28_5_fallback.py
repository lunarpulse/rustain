"""Story 28.5: approvals stay home, on real screens.

The world of the earlier room witnesses: Kira (docs, creator), Mina (dev), Joon (test); three real
daemons over the loopback relay and a control-centre PTY for each, visible keys only. What a
call costs is counted on Mina's machine: a harmless `Write` makes a file, and the file is the
effect. Time is injected, never waited: Mina's daemon, a debug build, adds the whole seconds in
the file named by `RUSTAIN_DEBUG_APPROVAL_CLOCK_FILE` to the clock of the approval fallback, and
the test writes that file. Nothing here touches a configuration file to turn the fallback on:
the invite card or the Actions list does it.

The flow is witnessed end to end as well: Mina opted in on the card, her agent holds the room's
one item, a named wake makes her agent's `Write` wait, the room shows the wait after five minutes
and the creator's page offers the call after the thirty minutes of all-taken waiting; Kira reads
the exact call, allows it once (the file appears once) or denies it (nothing is written).
The clocks of the two hosts are moved with the debug-only clock file; no sleep passes them.
"""
from __future__ import annotations

import time

import pytest

from room_support import (
    ENTER, ESC, JOON, KIRA, MARK, MINA, _press_until, _screen_of, _wait, absent,
    accept_with_limit, ensure_door, flat, seen, short_root,
)  # noqa: F401  (`short_root` is a fixture)
from test_story_28_1_room import (
    accept, all_rooms_on, fronts_of, kira_creates, pair_both, row_with, settled_invite,
)
from test_story_28_2_requests import named_say
from test_story_28_2_talk import scenario as talk_scenario
from test_story_28_3_requests import ask, leave_door, tool_turn as work_turn
from test_story_28_3_work import label_of, post_item

CTRL_X = "\x18"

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


PROBES = ("fb285-probe-1", "fb285-probe-2")
WAKES = ("please write the first probe", "please write the second probe")
FIVE_MINUTES, THIRTY_MINUTES = 301, 1_805
RAIL = ("[y] Allow once", "[n] Deny", "[Esc] Later")


def write_turn(expect, name):
    return tool_turn(expect, "Write", {"file_path": name, "content": "written from the room\n"})


def flow_turns(answers):
    """Mina's model: take the item, then one `Write` for each answer, and a closing word."""
    turns = [
        work_turn("t285 take it", {"action": "take", "item": "{{item_label}}"}),
        text_turn("Took item", "Taken."),
    ]
    for probe, wake, answer in zip(PROBES, WAKES, answers):
        turns.append(write_turn(wake, probe))
        turns.append(text_turn(probe if answer == "allow" else "Permission denied by user",
                               "Wrote it." if answer == "allow" else "Stopped."))
    return turns


def door_text(tui) -> str:
    """The room page, read from a freshly opened door."""
    leave_door(tui)
    ensure_door(tui)
    return flat(_screen_of(tui))


def creator_card(tui, what, timeout=150.0):
    """Kira's card of a waiting call, opened from the Needs-you list once it is counted."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        leave_door(tui)
        tui.send(CTRL_X)
        time.sleep(0.3)
        tui.send("q")
        time.sleep(1.5)
        if "Needs you" in flat(_screen_of(tui)):
            tui.send(ENTER)
            time.sleep(0.8)
        if "waits to run this call" in flat(_screen_of(tui)):
            return _screen_of(tui)
        tui.send(ESC)
        time.sleep(0.5)
        door_text(tui)  # a fresh read of the room lets the card be raised
    raise AssertionError(f"{what}: no card\n{_screen_of(tui)}")


def glued(screen: str) -> str:
    """The screen with its frame glyph and every space taken out."""
    return "".join(screen.replace("│", " ").split())


def set_clocks(clocks, seconds):
    for clock in clocks.values():
        clock.write_text(str(seconds))


def one_wait(run, writers, clocks, probe, wake, answer):
    """One waiting call, from the wake to the answer; returns Kira's card while it is open."""
    kira, mina = writers[KIRA], writers[MINA]
    path = run.world(MINA).ws / probe
    ensure_door(kira)
    named_say(kira, run.alias(MINA), wake)
    seen(mina, "[room] ", "the permission card of the room turn", 90)
    time.sleep(2)
    assert not path.exists(), "the tool ran before anyone answered"
    assert "Approvals:" not in door_text(kira), "a wait before five minutes"

    # Five minutes pass on both hosts: the room shows the wait and counts.
    set_clocks(clocks, FIVE_MINUTES)
    _wait(lambda: "The creator may answer after 30 min." in door_text(kira),
          "the counting line on the creator's page", 120)
    assert not path.exists()
    # The thirty minutes of every holder waiting pass on both hosts too: the creator may answer.
    set_clocks(clocks, FIVE_MINUTES + THIRTY_MINUTES)
    _wait(lambda: "every holder has waited long enough" in door_text(kira),
          "the band of the creator's right", 120)
    card = creator_card(kira, "the creator's card")
    shown = seen(kira, "Allow once lets it run this one call there", "the exact call", 60)
    text = flat(shown)
    for needle in (probe, "written from the room", "Mina", "auth-flow"):
        assert needle in text, (needle, shown)
    for key in RAIL:
        assert key in text, (key, shown)
    assert not path.exists(), "nothing ran while the creator only read"
    if answer == "allow":
        _press_until(kira, "y", lambda screen: "You allowed it once from the room." in flat(screen),
                     "the allow", 30)
        _wait(path.exists, "the file on Mina's machine", 60)
        assert path.read_text() == "written from the room\n"
        # Mina's own card of that call says it is no longer pending; she closes it.
        _press_until(mina, ESC, lambda screen: "Decision:" not in screen, "Mina's old card", 30)
    else:
        _press_until(kira, "n", lambda screen: "You denied it from the room." in flat(screen),
                     "the deny", 30)
        time.sleep(3)
        assert not path.exists(), "a deny wrote the file"
        _press_until(mina, ESC, lambda screen: "Decision:" not in screen, "Mina's old card", 30)
    # The answered card closes with Esc; the wait is over everywhere before the clocks go back: nothing left of it on the page.
    _press_until(kira, ESC, lambda screen: "Decision:" not in screen, "the card closed", 30)
    _wait(lambda: "Approvals:" not in door_text(kira), "the wait cleared on the creator's page", 90)
    # The room names the answer to every member, and a reopened door reads the same text.
    sentence = "(creator) answered"
    outcome = "allowed once." if answer == "allow" else "denied."
    for who in (KIRA, MINA, JOON):
        _wait(lambda who=who: glued(sentence) in glued(door_text(writers[who])),
              f"the named answer on {who}'s page", 120)
        # A narrow screen wraps inside words: compare with every space taken out.
        record = glued(door_text(writers[who]))
        assert glued(f"for Mina: {outcome}") in record, (who, record)
        assert glued(probe) not in record and glued("written from the room") not in record, \
            "the call is on the room's record"
        assert glued("accepted the creator's answer") in record, (who, record)
        again = glued(door_text(writers[who]))  # a second fresh open: the same words
        assert glued(f"for Mina: {outcome}") in again and \
            glued("accepted the creator's answer") in again, again
        leave_door(writers[who])
    set_clocks(clocks, 0)
    leave_door(kira)
    return card


def flow(monkeypatch, short_root, width, height, prefix, answers):
    clocks = {who: short_root / f"{who}-clock" for who in (KIRA, MINA)}
    set_clocks(clocks, 0)
    env = {who: {"RUSTAIN_DEBUG_APPROVAL_CLOCK_FILE": str(clock)} for who, clock in clocks.items()}
    with talk_scenario(monkeypatch, short_root, prefix, width=width, height=height,
                       scene_doc=scene(flow_turns(answers)), env=env) as run:
        writers = room_with_choices(run, fallback_for=(MINA,))
        kira, mina = writers[KIRA], writers[MINA]
        _wait(lambda: "Stop the approval fallback" in actions_text(mina),
              "Mina's fallback in the record", 90)
        post_item(kira, "dev", "TITLE-285 the probe")
        label = label_of(kira, "dev", "the item")
        ask(mina, f"t285 take it {label}", "room_work", "Mina's take")
        for probe, wake, answer in zip(PROBES, WAKES, answers):
            one_wait(run, writers, clocks, probe, wake, answer)


@MARK
@pytest.mark.timeout(1_200)
def test_the_whole_flow_at_80x24(monkeypatch, short_root):
    """W2, W3, W5 on screens: Mina opted in on the card; her agent holds the room's one item; a
    named wake makes its `Write` wait. At 300 s the room shows the wait and counts; at the 1,800 s
    of all-taken waiting the creator reads the exact call and allows it once (the file appears,
    once); the next call waits again and a deny writes nothing."""
    flow(monkeypatch, short_root, 80, 24, "fb-flow", ("allow", "deny"))


@MARK
@pytest.mark.timeout(900)
def test_the_review_frame_at_60_columns(monkeypatch, short_root):
    """The same review in the narrow frame: the call, the machine and the whole rail stay in
    sight, and a deny writes nothing."""
    flow(monkeypatch, short_root, 60, 24, "fb-narrow", ("deny",))
