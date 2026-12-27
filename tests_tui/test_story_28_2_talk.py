"""Story 28.2 U9: talk in the room, through the real front doors.

The world of the 28.1 witness (three shipped daemons over the self-hosted loopback relay, a
control-centre PTY for each operator, visible keys only; a room is created only by the form of
a writer) with the room now at the talk profile. What it witnesses here is the operator's side
of talking: what the Say row offers and refuses, whom a message names, and what the record
says about who it reached. Nothing is injected into any TUI state.

This is a one-host witness and it uses no provider: no host here has a model, so the record
says what each host did with a naming (the wake evidence the woken host writes), never what a
model answered. The provider-request witnesses of the plan (`test_story_28_2_requests.py`)
need a request log; this file is not one.

The ledger rows it serves (plan `story-talk-in-the-room-plan.md`): `test_operator_post_wakes_nobody`,
`test_say_name_popup`.
"""
from __future__ import annotations

import re
import time

from room_support import (
    ENTER, JOON, KIRA, MARK, MINA, RoomScenario, _binary, _evidence, _screen_of, _wait, absent,
    config_text, ensure_door, flat, fold_members, seen, short_root, type_into,
)  # noqa: F401  (`short_root` is a fixture)
from test_story_28_1_room import (
    ROOM, accept, all_rooms_on, fronts_of, kira_creates, pair_both, row_with, say, settled_invite,
)


WAKE_NOTICE = "A message from a shared room that names your agent"


def scene(needles=None, mina_turns=1):
    """The provider scene: Mina's model answers each wake it is given (`mina_turns`), no other
    host's model is ever asked (a request from one is a desync, and fails the test). With
    `needles`, each request's log row says whether its complete text holds each of them."""
    turn = {"expect": WAKE_NOTICE, "content": [{"type": "text", "text": "Read."}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 10, "output_tokens": 2}}
    doc = {"scene": "28-2", "personas": {
        "srv": {"turns": []}, "hq2": {"turns": []}, "hq": {"turns": [turn] * mina_turns}}}
    if needles:
        doc["request_observations"] = {"needles": needles}
    return doc


def scenario(monkeypatch, root, prefix, width=120, height=36, scene_doc=None, extra=None,
             **kwargs):
    """`extra`: text appended to a world's user config (`{who: toml}`), before its daemon starts."""
    evidence = _evidence(f"28-2-{prefix}-{width}x{height}-")
    configs = {who: config_text(who) + (extra or {}).get(who, "") for who in (KIRA, MINA, JOON)}
    return RoomScenario(_binary(), evidence, root, monkeypatch, width, height,
                        configs=configs, scene=scene_doc or scene(), **kwargs)


def room_of_three(run):
    """Everyone paired, rooms on, Kira's room created, Mina and Joon joined. Kira's screens name
    the others by her own pin aliases (`run.alias`), as a viewer reads a paired agent."""
    pair_both(run)
    writers, _ = fronts_of(run, with_observers=False)
    all_rooms_on(writers)
    # The room's own limits are enforced at every provider request (28.6) and a request reserves
    # its worst case: a model turn with a tool body in it does not fit 20k, so the limits here
    # are the room's real working size, not the small figures of the screens-only witnesses.
    kira_creates(run, writers, budget=("", "1m"), limit=("", "500k"))
    for who, limit in ((MINA, "300k"), (JOON, "200k")):
        settled_invite(writers[who], 24)
        accept(writers[who], limit)
    for who in (MINA, JOON):
        _wait(lambda who=who: row_with(writers[KIRA], run.alias(who)), f"{who} joined", 60)
    return writers


def open_details(tui, needle: str):
    """Select the post whose text shows `needle` and open its details with `d`."""
    fold_members(tui)
    for _ in range(40):
        rows = _screen_of(tui).splitlines()
        at = next((i for i, row in enumerate(rows) if re.search(r"> \d\d:\d\d  ", row)), None)
        if at is not None and needle in flat(" ".join(rows[at:at + 3])):
            break
        tui.send("j")
        time.sleep(0.3)
    tui.send("d")
    time.sleep(0.5)


@MARK
def test_operator_post_wakes_nobody(monkeypatch, short_root):
    """An unnamed post is kept in the record only: its details say no model was reached, and
    nothing about it claims a wake."""
    with scenario(monkeypatch, short_root, "unnamed") as run:
        writers = room_of_three(run)
        kira = writers[KIRA]
        ensure_door(kira)
        say(kira, "plain note for the room")
        seen(kira, "plain note for the room", "Kira's own post", 30)
        open_details(kira, "plain note for the room")
        shown = seen(kira, "reached: no model.", "the details of an unnamed post", 30)
        assert "A post is kept in the record only." in flat(shown), shown
        assert "model input:" not in flat(shown), shown


@MARK
def test_say_name_popup(monkeypatch, short_root):
    """`@` opens the list of members, `Tab` picks one, and the post that is sent names exactly
    that member: the record shows who it reached, in two layers, and only for the named one."""
    with scenario(monkeypatch, short_root, "popup") as run:
        writers = room_of_three(run)
        kira = writers[KIRA]
        ensure_door(kira)
        seen(kira, "Name an agent with @ to wake it.", "the hint of a room that can name")
        kira.send("r")
        time.sleep(0.3)
        type_into(kira, "ask ")
        kira.send("@")
        listed = seen(kira, "Name an agent. Only a named agent is woken.", "the name list")
        mina, joon = run.alias(MINA), run.alias(JOON)
        assert mina in flat(listed) and joon in flat(listed), listed
        type_into(kira, mina)
        time.sleep(0.4)
        kira.send("\t")
        absent(kira, "Name an agent. Only a named agent is woken.", "the list closed on a pick")
        assert f"ask @{mina}" in flat(_screen_of(kira)), _screen_of(kira)
        type_into(kira, "is the build green?")
        kira.send(ENTER)
        _wait(lambda: "Say:" not in flat(_screen_of(kira)), "the named post sent", 30)
        seen(kira, "is the build green?", "Kira's named post", 30)
        open_details(kira, "is the build green?")
        shown = flat(seen(kira, f"reached: {mina}.", "who the post reached", 30))
        assert "Only a named agent's model reads a message." in shown, shown
        assert "model input:" in shown and "stored on each member's machine:" in shown, shown
        # Mina's host has no model: whatever it wrote about the naming is one of the five words
        # of the evidence, or its host has not said yet; the unnamed member has no line of it.
        assert re.search(rf"{mina}\s+(queued|held|admitted|refused|unknown|no word yet)", shown), shown
        assert not re.search(rf"{joon}\s+(queued|held|admitted|refused|unknown|no word yet)", shown), shown


@MARK
def test_say_limit(monkeypatch, short_root):
    """4,096 bytes are a message; one byte more is refused with the way out, nothing is cut. The
    keys are typed as a person types them and the screen is read as it goes (a terminal that
    nobody reads fills, and the control centre then stops reading keys)."""
    with scenario(monkeypatch, short_root, "limit") as run:
        writers = room_of_three(run)
        kira = writers[KIRA]
        ensure_door(kira)
        kira.send("r")
        time.sleep(0.3)
        for _ in range(4096 // 64):
            type_into(kira, "a" * 64)
            _screen_of(kira)
        seen(kira, "4096/4096 B", "the counter at the limit", 60)
        kira.send("a")
        refused = seen(kira, "Too long for chat (4.0 KB, limit 4 KB).", "the refusal", 30)
        assert "Shorten it, or have your agent post it as a contribution." in flat(refused), refused
        assert "4096/4096 B" in flat(refused), "nothing was cut and nothing was added"
        kira.send(ENTER)
        _wait(lambda: "Say:" not in flat(_screen_of(kira)), "the 4,096 bytes sent", 30)
        seen(kira, "aaaaaaaa", "the post", 30)
