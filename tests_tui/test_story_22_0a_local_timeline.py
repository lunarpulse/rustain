"""Story 22.0a: the local thinking timeline through the real binary (80x24 debug smoke).

The scene provider serves three provider responses of one user turn:
thinking A + Bash, thinking B + prose X + Bash, thinking C + prose Y. What the
product painted, wrote to its session file and sent back is the evidence; what
the stub was told to say is not.
"""
import json
import sys
import time
from pathlib import Path

import harness
import pytest

sys.path.insert(0, str(Path(__file__).parent))

from fixtures.scene_provider import SceneStub
from harness import RustainTUI

SCENE = Path(__file__).parent / "fixtures" / "scenes" / "local_timeline.json"
THOUGHTS = ["TL22-ALPHA-THOUGHT", "TL22-BRAVO-THOUGHT", "TL22-CHARLIE-THOUGHT"]


def _wait(tui, predicate, label, timeout=60):
    deadline = time.monotonic() + timeout
    while True:
        screen = tui.get_screen_text()
        if predicate(screen):
            return screen
        assert time.monotonic() < deadline, f"Timed out waiting for {label}:\n{screen}"


def _rows(screen, needle, start=0):
    rows = screen.splitlines()
    for index in range(start, len(rows)):
        if needle in rows[index]:
            return index
    raise AssertionError(f"{needle!r} not painted after row {start}:\n{screen}")


def test_the_local_stage_keeps_thinking_where_it_happened_and_the_saved_turn_agrees(tmp_path, monkeypatch):
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    stub = SceneStub(SCENE, tmp_path / "requests.jsonl").start()
    stub.expect_status = 0
    home = tmp_path / "home"
    home.mkdir()
    try:
        with RustainTUI(
            fresh=True,
            build=False,
            allowed_tools=["Bash"],
            env_overrides=stub.env("scene-timeline", home),
        ) as tui:
            tui.send_message("timeline please")
            screen = _wait(
                tui,
                lambda s: "TL22-Y-PROSE" in s and "Ready" in s,
                "the whole timeline and Ready",
            )
            assert (tui._screen.columns, len(tui._screen.display)) == (80, 24)
            # request -> folded A -> tool 1 -> folded B -> X -> tool 2 -> folded C -> Y
            at = _rows(screen, "timeline please")
            at = _rows(screen, "◇ Thinking", at + 1)
            at = _rows(screen, "tl22-one", at + 1)
            at = _rows(screen, "◇ Thinking", at + 1)
            at = _rows(screen, "TL22-X-PROSE", at + 1)
            at = _rows(screen, "tl22-two", at + 1)
            at = _rows(screen, "◇ Thinking", at + 1)
            _rows(screen, "TL22-Y-PROSE", at + 1)
            assert screen.count("◇ Thinking") == 3
            for thought in THOUGHTS:
                assert thought not in screen, "thinking is folded by default"

            # The turn the product wrote: typed, ordered, with each run's own text.
            deadline = time.monotonic() + 30
            saved = None
            while time.monotonic() < deadline and saved is None:
                for session in tui.session_ids():
                    for path in (
                        tui.sessions_dir() / session / "conversation.json",
                        tui.sessions_dir() / f"{session}.meta.json",
                    ):
                        if path.exists():
                            doc = json.loads(path.read_text())
                            if doc.get("turns"):
                                saved = doc
                time.sleep(0.25)
            assert saved, "the finished turn was saved"
            parts = saved["turns"][0]["parts"]
            kinds = [
                (p["kind"], p.get("text", "")[:19] if p["kind"] != "toolInvocation" else p["tool"])
                for p in parts
                if p["kind"] in ("reasoning", "prose", "toolInvocation")
            ]
            assert kinds == [
                ("reasoning", "TL22-ALPHA-THOUGHT "[:19]),
                ("toolInvocation", "Bash"),
                ("reasoning", "TL22-BRAVO-THOUGHT "[:19]),
                ("prose", "TL22-X-PROSE"),
                ("toolInvocation", "Bash"),
                ("reasoning", "TL22-CHARLIE-THOUGHT "[:19]),
                ("prose", "TL22-Y-PROSE"),
            ], parts
    finally:
        assert stub.stop() == stub.expect_status
    turns = [row for row in stub.rows() if "turn" in row]
    assert len(turns) == 3 and not any(row.get("desync") for row in turns), stub.rows()
