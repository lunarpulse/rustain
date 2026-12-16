"""Real `!cancel-plan` + `y` ends a plan's live task; `n` and a held sibling tab stay independent.

The real default binary runs at 80x24 against the loopback SceneStub (helpers shared with the
6.0a held-process proof and the 6.2a plan leg). Tab 1 holds its own real Bash on a second,
plan-independent gate; tab 2 runs a three-task plan whose task 2 holds the plan's gate.

Contract: the framed `n` leaves both shells alive; the framed `y` reaps the plan's still-gated
shell by itself (no Ctrl+C) while the sibling's shell stays alive and both gates stay closed;
task 3 is never requested; the plan settles `1/3 tasks completed`, cancelled; the plan tab
accepts a further turn; releasing the sibling's gate then completes its own tool call and the
provider receives its actual tool result.
"""

from __future__ import annotations

import json
import time

import pexpect
from keys import CTRL_P, CTRL_T, ENTER
from test_story_6_0a_cancellation import (
    _alive,
    _assert_wire,
    _chat_focus,
    _Gate,
    _ready,
    _send_and_wait_started,
    _tab_bar,
    _text,
    _turn_rows,
)
from test_story_6_2a_task_execution import (
    PLAN_ACK,
    _answer_decision,
    _bash,
    _hold,
    _inspect_plan,
    _persisted,
    _plan_leg,
    _propose,
    _turn,
    _write_marker,
)

TITLE = "Cancel Test 62B"
ONE, TWO, THREE = "Record first marker", "Hold second marker", "Record third marker"
SIBLING_TAIL = "SIBLING-HELD-TAIL"


def _palette_command(tui, query, entry):
    tui.send(CTRL_P)
    tui.wait_until(lambda s: "Command Palette" in s, "the command palette", timeout=10)
    for end in range(1, len(query) + 1):
        tui.send(query[end - 1])
        tui.wait_until(
            lambda s, prefix="> " + query[:end]: any(prefix in row for row in s.split("\n")),
            f"palette query {query[:end]!r}", timeout=10,
        )
    tui.wait_until(lambda s: entry in s, f"palette entry {entry!r}", timeout=10)
    tui.send(ENTER)


def _on_plan_tab(screen):
    """Positive identity of the selected plan tab: its own reply, never the sibling's prompt."""
    return "First marker recorded." in screen and "sibling held run" not in screen


def _on_sibling_tab(screen):
    return "sibling held run" in screen and "First marker recorded." not in screen


def _select(tui, key, identity, label):
    _chat_focus(tui)
    tui.send(key)
    tui.wait_until(identity, label, timeout=10)


def _read_sessions(tui):
    """Idle Ctrl+Q, then every durable session payload of the protected external store."""
    tui.child.sendcontrol("q")
    tui.child.expect(pexpect.EOF, timeout=30)
    store = tui.sessions_dir()
    assert store is not None, "the protected session store was never published"
    payloads = []
    for path in sorted(store.iterdir()):
        if path.name == ".rustain-authority":
            continue
        if path.is_dir():
            payloads.append(json.loads((path / "conversation.json").read_text()))
        elif path.name.endswith(".meta.json"):
            payloads.append(json.loads(path.read_text()))
    assert payloads, store
    return payloads


def test_native_cancel_plan_reaps_plan_task_while_held_sibling_survives(tmp_path, monkeypatch):
    held = []  # the sibling's gate lives in the workspace: a sandboxed Bash can write nowhere else

    def turns(workspace, gate):
        sibling_gate = _Gate(workspace / "sibling-gate", SIBLING_TAIL)
        held.append(sibling_gate)
        return [
            _turn("sibling seed", _text("sibling seed reply")),
            _turn("sibling held run", _bash(sibling_gate.command)),
            _turn("plan62b cancel run", _propose(TITLE, [
                {"title": ONE},
                {"title": TWO, "depends_on": [1]},
                {"title": THREE, "depends_on": [2]},
            ])),
            _turn(PLAN_ACK, _text("Plan noted.")),
            _turn(f"Now executing task 1: {ONE}.", _text("First marker recorded.")),
            _turn(f"Now executing task 2: {TWO}.", _bash(gate.command)),
            _turn("plan tab after cancel", _text("plan tab operable reply")),
            _turn(SIBLING_TAIL, _text("sibling continuation done")),
        ]

    try:
        with _plan_leg(tmp_path, monkeypatch, "cancelplan", turns, gated=True) as (tui, stub, ws, gate, persona):
            # Sibling exists BEFORE any hold (Ctrl+T cancels a running origin tab by design),
            # then holds its own real Bash while tab 2 is selected again.
            tui.send_message("sibling seed")
            tui.wait_until(lambda s: "sibling seed reply" in s and _ready(s), "sibling tab 1's seed reply", timeout=30)
            tui.send(CTRL_T)
            tui.wait_until(lambda s: len(_tab_bar(s)) == 2 and "Welcome to Rustain" in s, "fresh plan tab 2", timeout=10)
            _select(tui, "1", lambda s: "sibling seed reply" in s and "Welcome to Rustain" not in s, "sibling tab 1 selected")
            tui.send("i")
            (sibling_gate,) = held
            sibling_pid = _send_and_wait_started(tui, sibling_gate, "sibling held run")
            _select(tui, "2", lambda s: "Welcome to Rustain" in s and "sibling held run" not in s, "fresh plan tab 2 selected")
            tui.send("i")

            tui.send_message("plan62b cancel run")
            tui.wait_until(lambda s: len(_turn_rows(stub)) == 4 and _ready(s), "propose_plan round-trip", timeout=60)
            _answer_decision(tui, "Plan card", "[y] Approve", "y", "the plan card", TITLE)
            tui.wait_until(lambda s: gate.read_pid() is not None, "task 2's Bash started marker", timeout=60)
            plan_pid = gate.pid
            assert plan_pid != sibling_pid
            both_held = lambda: (_alive(plan_pid) and _alive(sibling_pid)
                                 and not gate.completed.exists() and not sibling_gate.completed.exists())
            assert both_held() and len(_turn_rows(stub)) == 6

            # ── `n` (Keep running): the card closes and both owned shells are untouched ──
            _chat_focus(tui)
            tui.wait_until(_on_plan_tab, "the plan tab selected before the cancel card", timeout=10)
            _palette_command(tui, "cancel-plan", "!cancel-plan")
            _answer_decision(tui, "Cancel plan", "[y] Cancel all", "n", "the cancel-plan card", TITLE)
            tui.wait_until(lambda s: "Decision: Cancel plan" not in s, "the cancel-plan card closed by n", timeout=30)
            _hold(tui, lambda s: both_held() and len(_turn_rows(stub)) == 6, "n keeps both shells running", seconds=1.5)

            # ── `y` (Cancel all): the framed confirm alone ends only the plan's shell ──
            _chat_focus(tui)
            tui.wait_until(_on_plan_tab, "the plan tab still selected before y", timeout=10)
            assert both_held()
            _palette_command(tui, "cancel-plan", "!cancel-plan")
            _answer_decision(tui, "Cancel plan", "[y] Cancel all", "y", "the cancel-plan card", TITLE)
            # Ordering: while the plan's shell is still alive after a screen read, that screen
            # is neither Ready nor shows a cancelled plan; both appear only after the reap.
            deadline = time.monotonic() + 30
            while True:
                screen = tui.get_screen_text()
                if not _alive(plan_pid):
                    break
                assert not _ready(screen) and "cancelled" not in screen.lower(), screen
                assert time.monotonic() < deadline, f"the plan's held Bash was not reaped by the confirmed cancel:\n{screen}"
            assert _alive(sibling_pid)
            assert not gate.completed.exists() and not sibling_gate.completed.exists()
            gate.release()  # the plan's shell is gone; a late token must change nothing
            tui.wait_until(lambda s: _ready(s) and _on_plan_tab(s), "the cancelled plan tab to settle", timeout=60)
            _hold(tui, lambda s: _alive(sibling_pid) and not sibling_gate.completed.exists()
                  and not gate.completed.exists() and len(_turn_rows(stub)) == 6,
                  "task 3 never requested; sibling still held", seconds=1.5)
            assert not any("Now executing task 3" in r["last_user"] for r in _turn_rows(stub))

            # ── The plan tab stays operable while the sibling is still held ──
            tui.send("i")
            tui.send_message("plan tab after cancel")
            tui.wait_until(lambda s: "plan tab operable reply" in s and _ready(s), "the plan tab's follow-up turn", timeout=30)
            counts, tasks, card_status = _inspect_plan(tui, TITLE, 3)
            assert counts == "1/3 tasks completed", counts
            assert card_status == "cancelled", card_status
            assert tasks[1][1] == "✓" and tasks[3][1] != "✓", tasks

            # ── The sibling's shell survived: release it, prove its own tool result ──
            # _inspect_plan leaves the Stage in Chat focus.
            tui.send("1")
            tui.wait_until(lambda s: _on_sibling_tab(s) and not _ready(s),
                           "sibling tab 1 still mid-tool", timeout=10)
            assert _alive(sibling_pid) and not sibling_gate.completed.exists()
            sibling_gate.release()
            tui.wait_until(lambda s: sibling_gate.completed.exists(), "the sibling's released Bash to complete", timeout=30)
            tui.wait_until(lambda s: "sibling continuation done" in s and _ready(s), "the sibling's provider continuation", timeout=30)
            tui.wait_until(lambda s: not _alive(sibling_pid), "the completed sibling shell to be reaped", timeout=30)
            assert not gate.completed.exists() and not _alive(plan_pid)

            seen = _turn_rows(stub)
            assert [(r["turn"], r["tool_results"]) for r in seen] == [
                (1, 0), (2, 0), (3, 0), (4, 1), (5, 0), (6, 0), (7, 0), (8, 1),
            ], seen
            assert [r["last_user"] for r in seen[:7]] == [
                "sibling seed", "sibling held run", "plan62b cancel run", PLAN_ACK,
                f"Now executing task 1: {ONE}.", f"Now executing task 2: {TWO}.", "plan tab after cancel",
            ], seen
            assert SIBLING_TAIL in seen[7]["last_user"], seen
            _assert_wire(seen, persona)

            # ── Persisted: the plan is cancelled; the plan gate never completed ──
            payloads = _read_sessions(tui)
            found = [p for payload in payloads for p in (
                payload.get("plans", {}).values() if isinstance(payload.get("plans"), dict)
                else payload.get("plans") or []) if p["title"] == TITLE]
            assert len(found) == 1, found
            assert found[0]["status"].lower() == "cancelled", found[0]["status"]
            assert _persisted(found[0]) == [(ONE, "completed"), (TWO, "cancelled"), (THREE, "cancelled")]
            assert all(task.get("result") is None for task in found[0]["tasks"][1:]), found[0]
            assert "Now executing task 3" not in json.dumps(payloads, ensure_ascii=False)
    finally:
        for sibling_gate in held:
            sibling_gate.close()


def test_native_keep_running_n_lets_the_released_plan_finish_normally(tmp_path, monkeypatch):
    keep_title = "Keep Test 62B"

    def turns(workspace, gate):
        return [
            _turn("plan62b keep run", _propose(keep_title, [
                {"title": ONE},
                {"title": TWO, "depends_on": [1]},
                {"title": THREE, "depends_on": [2]},
            ])),
            _turn(PLAN_ACK, _text("Plan noted.")),
            _turn(f"Now executing task 1: {ONE}.", _text("First marker recorded.")),
            _turn(f"Now executing task 2: {TWO}.", _bash(gate.command)),
            _turn(gate.tail, _text("Second marker recorded.")),
            _turn(f"Now executing task 3: {THREE}.", _write_marker(workspace / "third.txt", "KEEP-THIRD-62B")),
            _turn("KEEP-THIRD-62B", _text("Third marker recorded.")),
        ]

    with _plan_leg(tmp_path, monkeypatch, "keeprun", turns, gated=True) as (tui, stub, ws, gate, persona):
        tui.send_message("plan62b keep run")
        tui.wait_until(lambda s: len(_turn_rows(stub)) == 2 and _ready(s), "propose_plan round-trip", timeout=60)
        _answer_decision(tui, "Plan card", "[y] Approve", "y", "the plan card", keep_title)
        tui.wait_until(lambda s: gate.read_pid() is not None, "task 2's Bash started marker", timeout=60)
        pid = gate.pid
        assert _alive(pid) and not gate.completed.exists() and len(_turn_rows(stub)) == 4

        _chat_focus(tui)
        _palette_command(tui, "cancel-plan", "!cancel-plan")
        _answer_decision(tui, "Cancel plan", "[y] Cancel all", "n", "the cancel-plan card", keep_title)
        tui.wait_until(lambda s: "Decision: Cancel plan" not in s, "the cancel-plan card closed by n", timeout=30)
        _hold(tui, lambda s: _alive(pid) and not gate.completed.exists() and len(_turn_rows(stub)) == 4
              and "cancelled" not in s.lower(), "n keeps the live task running", seconds=1.5)

        gate.release()  # released while the shell is still live
        tui.wait_until(lambda s: gate.completed.exists(), "the released Bash to complete", timeout=30)
        tui.wait_until(
            lambda s: len(_turn_rows(stub)) == 7 and _ready(s)
            and bool(tui.log_grep("Plan completed: 3 completed, 0 failed, 0 skipped")),
            "all three tasks settled before inspecting the painted summary", timeout=35,
        )
        _hold(tui, lambda s: len(_turn_rows(stub)) == 7, "no eighth request", seconds=1.0)
        assert (ws / "third.txt").read_bytes() == b"KEEP-THIRD-62B"
        seen = _turn_rows(stub)
        assert [(r["turn"], r["tool_results"]) for r in seen] == [
            (1, 0), (2, 1), (3, 0), (4, 0), (5, 1), (6, 0), (7, 1),
        ], seen
        assert PLAN_ACK in seen[1]["last_user"], seen
        assert f"Now executing task 1: {ONE}." in seen[2]["last_user"], seen
        assert f"Now executing task 2: {TWO}." in seen[3]["last_user"], seen
        assert gate.tail in seen[4]["last_user"], seen
        assert f"Now executing task 3: {THREE}." in seen[5]["last_user"], seen
        assert seen[6]["last_user"] == "KEEP-THIRD-62B\n", seen
        assert not any("cancel" in r["last_user"].lower() for r in seen), seen
        _assert_wire(seen, persona)

        counts, tasks, card_status = _inspect_plan(tui, keep_title, 3)
        assert counts == "3/3 tasks completed", counts
        assert tasks == {1: (ONE, "✓"), 2: (TWO, "✓"), 3: (THREE, "✓")}, tasks
        assert card_status == "completed", card_status

        payloads = _read_sessions(tui)
        found = [p for payload in payloads for p in (
            payload.get("plans", {}).values() if isinstance(payload.get("plans"), dict)
            else payload.get("plans") or []) if p["title"] == keep_title]
        assert len(found) == 1, found
        assert found[0]["status"].lower() == "completed", found[0]["status"]
        assert _persisted(found[0]) == [(ONE, "completed"), (TWO, "completed"), (THREE, "completed")]
        assert "cancelled" not in json.dumps(payloads, ensure_ascii=False).lower()
