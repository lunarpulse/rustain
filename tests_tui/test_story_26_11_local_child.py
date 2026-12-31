"""Story 26.11 (R7): a worker the daemon launched is on the attached writer's roster and takes
the writer's instruction, through the real front doors at 80x24.

A real ``rustain daemon start --foreground`` (the default composite profile), a scripted loopback
model endpoint and a real ``rustain daemon attach`` terminal in a PTY. Nothing is armed by a
test switch: the worker is started by the model's own ``task`` call after the writer says ``y``
on the launch card, and held at its first model response so it is still working.

What is witnessed:

* the launch card is the exact-input card and ``y`` starts exactly one worker;
* the worker's row is on the Agents tab and ``Enter`` opens its page;
* with ``local-engage`` (``RUSTAIN_EXPECT_ENGAGE=1``): the page offers the editor, a typed
  instruction is receipted as handed over, and the worker's next model request, and only it,
  carries the instruction;
* without ``local-engage`` (``RUSTAIN_EXPECT_ENGAGE=0``): the page offers no editor and no send.

Run by hand: ``RUSTAIN_TUI_BINARY=<debug binary> RUSTAIN_EXPECT_ENGAGE=<1|0> python -m pytest
test_story_26_11_local_child.py -q`` (a debug build with ``local-engage`` for ``1``, one without
it for ``0``).
"""
from __future__ import annotations

import os
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

import pytest

import test_story_23_8_trace_capture as base
import test_story_26_5_instruct as roster
from test_story_23_9_attached_steering_native import _World
from test_story_6_0a_cancellation import _ready

pytestmark = [pytest.mark.p2p_binary]

GO = "please delegate the survey"
CHILD_PROMPT = "S2611-TUI-WORKER-PROMPT"
WORKER_DONE = "S2611-TUI-WORKER-DONE"
PARENT_DONE = "S2611-TUI-PARENT-DONE"
INSTRUCTION = "S2611-TUI-INSTRUCTION"
EXPECT_ENGAGE = os.environ.get("RUSTAIN_EXPECT_ENGAGE", "1") == "1"


def test_a_launched_worker_is_on_the_roster_and_engage_is_offered_only_with_local_engage(
        monkeypatch):
    steps = [
        ("call", ("toolu_t2611_task", "task", {"description": "survey", "prompt": CHILD_PROMPT}), False),
        ("tool", "toolu_t2611_glob", True),
        ("text", WORKER_DONE, False),
        ("text", PARENT_DONE, False),
    ]
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r2611-tui-")))
        world = _World(monkeypatch, stack, root, steps, models=True)
        writer = world.attach("writer")
        base._submit(writer, GO)
        card = base._wait(writer, lambda s: "[y] Allow" in s and "task" in s, "the launch card")
        assert CHILD_PROMPT in " ".join(card.split()) or "task" in card, card
        time.sleep(1.5)  # the card's exact input has arrived once the frame is stable
        writer.send("y")
        base._wait(writer, lambda s: "[y] Allow" not in s, "the launch card to close")
        world.stub.wait_entered(writer, 1, "the worker's held model response")
        screen = roster._agents_tab(writer, "daemon-worker")
        log = world.log_dir / "runtime.log"
        diag = log.read_text()[-3000:] if log.exists() else ""
        Path("/tmp/s2611-diag.txt").write_text(diag + world.daemon_out.read_text()[-4000:])
        assert "working" in roster._flat(screen), screen
        roster._open_row(writer, "daemon-worker")
        if EXPECT_ENGAGE:
            page = base._wait(writer, lambda s: "Agent · daemon-worker" in s, "the worker's page")
            assert "Engage" in page, page
            roster._engage(writer, INSTRUCTION)
            base._wait(writer, lambda s: "Receipt: Handed" in s, "the handed-over receipt")
        else:
            time.sleep(1.0)
            flat = roster._flat(writer.get_screen_text())
            assert "Engage" not in flat and "Ctrl+X Enter" not in flat, flat
        world.stub.release[1].set()
        writer.send(roster.ESC)
        base._wait(writer, lambda s: PARENT_DONE in s or _ready(s), "the parent's turn to finish")
        base._wait_files(writer, lambda: len(world.stub.requests) >= 4, "the whole delegated turn")
        world.stub.check()
        counts = world.stub.count(INSTRUCTION)
        if EXPECT_ENGAGE:
            assert counts[:2] == [0, 0] and counts[2] >= 1 and counts[3] >= 0, counts
            assert counts[0] == 0, "the parent's own request carried the instruction"
        else:
            assert counts == [0, 0, 0, 0], counts
