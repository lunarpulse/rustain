"""Exercise local plan dispatch, outcome counts, and dependent-task failure."""

from __future__ import annotations

import json
import os
import re
import shlex
import time
from contextlib import contextmanager

import harness
import pexpect
from fixtures.scene_provider import SceneStub
from harness import RustainTUI
from decision_frame_helpers import open_decision
from test_story_6_0a_cancellation import (
    _assert_wire,
    _chat_focus,
    _Gate,
    _ready,
    _text,
    _turn_rows,
)


# ── Deterministic native witness (TUI-6) ────────────────────────────────────
#
# The real default binary runs at 80x24 against the loopback
# SceneStub: the stub scripts what the *provider* says (a real `propose_plan` tool call,
# per-task replies, one real Bash call per held or failing task); every outcome is produced
# by the product: the `y` approval of the real Decision frame, PlanRuntime dispatch of the
# `Now executing task N` turns, the outcome classifier, the deviation card, the PlanCard rows
# and the summary message.
#
#   test_task_dispatch_after_approval    -> leg "ok": exact `2/2 tasks completed` summary, exact wire
#                                           turn order (both task prompts, each Bash result), both
#                                           task files on disk, persisted statuses and summary.
#   test_plancard_shows_status_icons     -> leg "ok": task 1 and task 2 PlanCard rows (matched by
#                                           number and title) carry `✓`; the card reads `[completed`.
#   test_partial_failure_summary_counts  -> leg "failure": task 2 fails (real Bash exit 3, then the
#                                           scripted reply is classified Failure), the deviation card
#                                           is approved, summary is exactly `1/3 tasks completed,
#                                           1 failed, 1 skipped`, task 3 is never requested.
# Confirm and Keep running are exercised with live Bash in test_story_6_2b_plan_cancel_native.py.

PLAN_ACK = "Plan proposed for user approval."
PLAN_TOOLS = ["propose_plan", "Bash"]


def _propose(title, tasks):
    return [{"type": "tool_use", "name": "propose_plan", "input": {"title": title, "tasks": tasks}}]


def _bash(command):
    return [{"type": "tool_use", "name": "Bash", "input": {"command": command}}]


def _turn(expect, content):
    stop = "tool_use" if any(block["type"] == "tool_use" for block in content) else "end_turn"
    return expect, stop, content


def _write_marker(path, marker):
    quoted = shlex.quote(str(path))
    return _bash(f"printf %s {marker} > {quoted} && cat {quoted}")


@contextmanager
def _plan_leg(tmp_path, monkeypatch, name, turns, gated=False):
    """One isolated real-binary 80x24 leg: loopback SceneStub, isolated HOME and workspace."""
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    monkeypatch.setattr(harness, "ENV_FILE", tmp_path / "no-dotenv")
    monkeypatch.setattr(harness, "_load_env", lambda: {"TERM": "xterm-256color"})
    root = tmp_path / name
    home, workspace = root / "home", root / "workspace"
    home.mkdir(parents=True)
    workspace.mkdir()
    gate = None
    try:
        if gated:
            gate = _Gate(workspace / "gate", f"{name.upper()}-TAIL")
        persona = f"scene-{name}"
        scene = root / "scene.json"
        scene.write_text(json.dumps({"scene": name, "personas": {persona: {"turns": [
            {"expect": expect, "stop_reason": stop, "content": content,
             "usage": {"input_tokens": 5, "output_tokens": 3}}
            for expect, stop, content in turns(workspace, gate)
        ]}}}), encoding="utf-8")
        with SceneStub(scene, root / "requests.jsonl") as stub:
            env = {**stub.env(persona, home), "PATH": os.environ.get("PATH", "/usr/bin:/bin")}
            with RustainTUI(
                build=False, workspace=workspace, allowed_tools=PLAN_TOOLS, env_overrides=env,
            ) as tui:
                assert tui._child.getwinsize() == (24, 80)
                yield tui, stub, workspace, gate, persona
    finally:
        if gate is not None:
            gate.close()


def _hold(tui, predicate, label, seconds=0.8):
    """Bounded structural hold: the state must stay true for every screen read in `seconds`."""
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        screen = tui.get_screen_text()
        assert predicate(screen), f"{label} did not hold:\n{screen}"


def _answer_decision(tui, kind, rail, key, label, content=None):
    """Open the real `Decision: <kind>` card, then answer it with `key`.

    `open_decision` accepts an already-open card or one parked behind the `Needs you (N) ^X q`
    chip: it asks for the list only from a screen unchanged for 600 ms (re-asking every 2 s),
    presses Enter only on the selected `<kind> ·` row, and waits until the complete frame (title,
    `Needs you ›` crumb, full rail) is stable, so a key never lands in the inert window or on a
    stale frame. The actual payload text (`content`) is then required on that frame.
    """
    screen = open_decision(tui, kind, (rail,), timeout=60)
    assert content is None or content in screen, f"{label} lacks {content!r}:\n{screen}"
    tui.send(key)




def _scan(tui, step, predicate, label, limit=80):
    """Scroll in Chat focus until `predicate(screen)`; every step waits for a repaint."""
    screen = tui.get_screen_text()
    for _ in range(limit):
        if predicate(screen):
            return screen
        before = screen
        tui.send(step)
        screen = tui.wait_until(lambda s: s != before, f"{label}: scroll by {step!r}", timeout=5)
    raise AssertionError(f"{label} not found after {limit} scroll steps:\n{screen}")


CARD_ROW = re.compile(r"║ {2}(\d+)\. (.+?)(?:\s+(✓|✗|⏭|⊘|●|⏸))?(?:\s+\(([^)]*)\))?\s*║")


def _card(screen, title, count):
    """The PlanCard on screen as ({number: (title, glyph)}, status row), else None."""
    rows = screen.split("\n")
    if not any(f"Plan: {title}" in row for row in rows):
        return None
    tasks = {}
    for row in rows:
        match = CARD_ROW.search(row)
        if match:
            tasks[int(match[1])] = (match[2], match[3])
    status = next((row for row in rows if "║" in row and re.search(
        r"\[(?:approved|completed|cancelled|rejected|pending)", row)), None)
    if len(tasks) != count or status is None:
        return None
    return tasks, status


def _inspect_plan(tui, title, count):
    """Chat-focus scan: the summary count row at the bottom, then the PlanCard at the top."""
    _chat_focus(tui)
    screen = _scan(
        tui, "k", lambda s: any("tasks completed" in row for row in s.split("\n")),
        "the plan summary count row",
    )
    row = next(row for row in screen.split("\n") if "tasks completed" in row)
    counts = re.search(r"Summary: (\d+/\d+ tasks completed(?:, \d+ failed)?(?:, \d+ skipped)?)", row)
    assert counts, row
    tui.send("g")
    screen = _scan(tui, "j", lambda s: _card(s, title, count) is not None, f"the PlanCard {title!r}")
    tasks, status = _card(screen, title, count)
    return counts[1], tasks, re.search(r"\[(\w+)", status)[1]


def _quit_and_read_plan(tui, title):
    """Idle Ctrl+Q, then the one durable session's plan and the whole serialized payload."""
    tui.child.sendcontrol("q")
    tui.child.expect(pexpect.EOF, timeout=30)
    store = tui.sessions_dir()
    ids = sorted({
        p.name[:-len(".meta.json")] if p.name.endswith(".meta.json") else p.name
        for p in store.iterdir()
        if (p.is_dir() and p.name != ".rustain-authority") or p.name.endswith(".meta.json")
    })
    assert len(ids) == 1, ids
    path = store / ids[0] / "conversation.json"
    if not path.exists():
        path = store / f"{ids[0]}.meta.json"
    payload = json.loads(path.read_text())
    plans = payload["plans"]
    found = [p for p in (plans.values() if isinstance(plans, dict) else plans) if p["title"] == title]
    assert len(found) == 1, found
    return found[0], json.dumps(payload, ensure_ascii=False)


def _persisted(plan):
    return [(t["title"], t["status"].lower()) for t in plan["tasks"]]


def test_scene_plan_runtime_reports_task_outcomes(tmp_path, monkeypatch):
    # ── Leg "ok": approve a 2-task plan; both tasks run in order and finish 2/2 ──
    title_ok, ok_one, ok_two = "Sequential Test 62A", "Write marker one", "Write marker two"

    def ok_turns(ws, gate):
        return [
            _turn("plan62a ok run", _propose(title_ok, [
                {"title": ok_one}, {"title": ok_two, "depends_on": [1]},
            ])),
            _turn(PLAN_ACK, _text("Plan noted.")),
            _turn(f"Now executing task 1: {ok_one}.", _write_marker(ws / "task-one.txt", "T1-OUT-62A")),
            _turn("T1-OUT-62A", _text("Task one finished.")),
            _turn(f"Now executing task 2: {ok_two}.", _write_marker(ws / "task-two.txt", "T2-OUT-62A")),
            _turn("T2-OUT-62A", _text("Task two finished.")),
        ]

    with _plan_leg(tmp_path, monkeypatch, "ok", ok_turns) as (tui, stub, ws, gate, persona):
        tui.send_message("plan62a ok run")
        tui.wait_until(lambda s: len(_turn_rows(stub)) == 2 and _ready(s),
                       "the propose_plan round-trip", timeout=60)
        _answer_decision(tui, "Plan card", "[y] Approve", "y", "the plan card", title_ok)
        tui.wait_until(
            lambda s: len(_turn_rows(stub)) == 6 and "Task 2 result:" in s and _ready(s),
            "both tasks finished with the summary painted", timeout=90,
        )
        _hold(tui, lambda s: len(_turn_rows(stub)) == 6, "no seventh request", seconds=1.0)

        turns = _turn_rows(stub)
        assert [(r["turn"], r["tool_results"]) for r in turns] == [
            (1, 0), (2, 1), (3, 0), (4, 1), (5, 0), (6, 1),
        ], turns
        assert "plan62a ok run" in turns[0]["last_user"], turns
        assert PLAN_ACK in turns[1]["last_user"], turns
        assert f"Now executing task 1: {ok_one}." in turns[2]["last_user"], turns
        assert "T1-OUT-62A" in turns[3]["last_user"], turns
        assert f"Now executing task 2: {ok_two}." in turns[4]["last_user"], turns
        assert "T2-OUT-62A" in turns[5]["last_user"], turns
        _assert_wire(turns, persona)
        assert (ws / "task-one.txt").read_text() == "T1-OUT-62A"
        assert (ws / "task-two.txt").read_text() == "T2-OUT-62A"

        counts, tasks, card_status = _inspect_plan(tui, title_ok, 2)
        assert counts == "2/2 tasks completed", counts
        assert tasks == {1: (ok_one, "✓"), 2: (ok_two, "✓")}, tasks
        assert card_status == "completed", card_status

        plan, serialized = _quit_and_read_plan(tui, title_ok)
        assert plan["status"].lower() == "completed", plan["status"]
        assert _persisted(plan) == [(ok_one, "completed"), (ok_two, "completed")], plan["tasks"]
        assert "2/2 tasks completed" in serialized

    # ── Leg "failure": task 2 fails, task 3 is auto-skipped behind the reapproval card ──
    title_f = "Failure Test 62A"
    f_one, f_two, f_three = "Prepare input", "Read missing input", "Publish result"
    fail_command = "printf '%s\\n' FAILMARK-62A >&2; printf '%s\\n' FAILMARK-62A; exit 3"

    def failure_turns(ws, gate):
        return [
            _turn("plan62a failure run", _propose(title_f, [
                {"title": f_one},
                {"title": f_two, "depends_on": [1]},
                {"title": f_three, "depends_on": [2]},
            ])),
            _turn(PLAN_ACK, _text("Plan noted.")),
            _turn(f"Now executing task 1: {f_one}.", _text("Input prepared and ready.")),
            _turn(f"Now executing task 2: {f_two}.", _bash(fail_command)),
            _turn("FAILMARK-62A", _text("I cannot read the missing input file.")),
        ]

    with _plan_leg(tmp_path, monkeypatch, "failure", failure_turns) as (tui, stub, ws, gate, persona):
        tui.send_message("plan62a failure run")
        tui.wait_until(lambda s: len(_turn_rows(stub)) == 2 and _ready(s),
                       "the propose_plan round-trip", timeout=60)
        _answer_decision(tui, "Plan card", "[y] Approve", "y", "the plan card", title_f)
        _answer_decision(tui, "Plan deviation", "[y] Approve revised", "y",
                         "the deviation card", "reapproval required")
        tui.wait_until(
            lambda s: len(_turn_rows(stub)) == 5 and "Task 1 result:" in s and _ready(s),
            "the failed plan's summary painted", timeout=90,
        )
        _hold(tui, lambda s: len(_turn_rows(stub)) == 5, "task 3 never requested", seconds=1.5)

        turns = _turn_rows(stub)
        assert [(r["turn"], r["tool_results"]) for r in turns] == [
            (1, 0), (2, 1), (3, 0), (4, 0), (5, 1),
        ], turns
        assert f"Now executing task 1: {f_one}." in turns[2]["last_user"], turns
        assert f"Now executing task 2: {f_two}." in turns[3]["last_user"], turns
        assert "FAILMARK-62A" in turns[4]["last_user"], turns
        assert not any("Now executing task 3" in r["last_user"] for r in turns), turns
        _assert_wire(turns, persona)

        counts, tasks, card_status = _inspect_plan(tui, title_f, 3)
        assert counts == "1/3 tasks completed, 1 failed, 1 skipped", counts
        assert tasks[1] == (f_one, "✓") and tasks[2] == (f_two, "✗"), tasks
        assert tasks[3][0] == f_three and tasks[3][1] not in ("✓", "✗"), tasks
        assert card_status == "completed", card_status

        plan, serialized = _quit_and_read_plan(tui, title_f)
        assert _persisted(plan) == [
            (f_one, "completed"), (f_two, "failed"), (f_three, "skipped"),
        ], plan["tasks"]
        assert plan["tasks"][1]["error"].startswith("I cannot read"), plan["tasks"][1]
        assert "depends on failed task 2" in plan["tasks"][2]["error"], plan["tasks"][2]
        assert "1/3 tasks completed, 1 failed, 1 skipped" in serialized
