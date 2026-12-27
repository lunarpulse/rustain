"""Story 28.4: what a decision does to the models of a room, read in the provider requests.

The same three daemons and visible keys as `test_story_28_4_decide.py`; the scene provider logs
what each request held. A send-back wakes the one holder it names, with the revision, the reason
inside the room's delimited block and no body; the holder who was not named is never asked; and a
decision of any other kind wakes nobody.
"""
from __future__ import annotations

import re
import time

from room_support import (
    ENTER, ESC, JOON, KIRA, MARK, MINA, _screen_of, _wait, absent, ensure_door, flat, seen,
    short_root, type_into,
)  # noqa: F401  (`short_root` is a fixture)
from test_story_28_2_talk import room_of_three, scenario as talk_scenario
from test_story_28_3_requests import ask, leave_door, model_rows, text_turn
from test_story_28_4_decide import (
    bundle_turns, bundle_world, conflict_world, contributor, open_decision, scene,
    PATCH_JOON, PATCH_MINA, WAKE, pick_row,
)

REASON = "REASON-284 the retry is not covered"


@MARK
def test_sendback_wakes_only_selected(monkeypatch, short_root):
    """Kira sends back the item Mina holds: Mina's model is asked once, with the revision, the
    reason in the room's block and no patch; Joon, whose item stays contributed, is never asked."""
    doc = scene(mina_extra=[*bundle_turns("t284 bundle it"), WAKE],
                needles={"reason": "REASON-284", "block": "[room delivery ",
                         "revision": "Bundle revision r1", "body": "+mina"})
    with talk_scenario(monkeypatch, short_root, "sendback-wake", scene_doc=doc) as run:
        writers = room_of_three(run)
        kira, mina, joon = writers[KIRA], writers[MINA], writers[JOON]
        dev, test, _ = bundle_world(run, writers)
        mina_before = len(model_rows(run, "hq"))
        joon_before = len(model_rows(run, "hq2"))

        open_decision(kira, "Decision: Bundle r1", 150)
        time.sleep(1.0)
        kira.send("b")
        seen(kira, "Send back", "the send-back step", 30)
        pick_row(kira, "(Mina)", "the item Mina holds")
        kira.send("t")
        time.sleep(0.4)
        type_into(kira, REASON)
        kira.send(ENTER)
        time.sleep(0.5)
        kira.send("y")
        absent(kira, "Decision: Send back bundle r1", "the card gone once sent back", 60)

        rows = _wait(lambda: len(model_rows(run, "hq")) > mina_before and model_rows(run, "hq"),
                     "Mina's model woken by the send-back", 150)
        seen_by_model = rows[-1]["request_observations"]["needle_present"]
        assert seen_by_model["block"] and seen_by_model["reason"], rows[-1]
        assert seen_by_model["revision"], rows[-1]
        assert seen_by_model["body"] is False, "a send-back never carries a body"
        time.sleep(15)
        assert len(model_rows(run, "hq")) == mina_before + 1, "woken once"
        assert len(model_rows(run, "hq2")) == joon_before, "Joon was never asked"


@MARK
def test_decision_wakes_nobody(monkeypatch, short_root):
    """Keep both is a decision: it wakes the two agents whose markers it is about no more than
    anyone else."""
    with talk_scenario(monkeypatch, short_root, "decision-quiet", scene_doc=scene()) as run:
        writers = room_of_three(run)
        kira = writers[KIRA]
        conflict_world(run, writers)
        before = (len(model_rows(run, "hq")), len(model_rows(run, "hq2")))
        open_decision(kira, "Decision: Decide conflict", 150)
        time.sleep(1.0)
        kira.send(" ")
        time.sleep(0.5)
        kira.send("y")
        absent(kira, "Decision: Decide conflict", "the card gone once decided", 60)
        time.sleep(20)
        after = (len(model_rows(run, "hq")), len(model_rows(run, "hq2")))
        assert after == before, (before, after)
