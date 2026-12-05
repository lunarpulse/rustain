"""Story 6-3: Task Panel & Progress Monitoring (Story 21.7: Mission Control Tasks tab).

``Ctrl+X, t`` opens Mission Control on its Tasks tab (frame title ``Mission Control · Tasks``),
``Enter`` on a row opens the task window (``Mission Control · Tasks › Task <n> · <title>``) and
``Esc`` goes back one frame at a time. Nothing opens by itself when a plan starts or fails.

``test_chord_opens_panel`` is the protected structural witness (zero state, Esc, chord over
History). The ``test_scene_*`` tests below drive the real default binary at 80x24 against a
loopback SceneStub (no provider, no credentials, scratch HOME and clipboard sink): the scripted
``propose_plan`` turn is the only fixture data; the plan card, ``y`` approval, scheduler
dispatch (``Now executing task <n>: <title>.`` requests), task outcomes, Mission Control rows,
task windows and clipboard output are produced by the product. Task bodies and the failed
task's error are scripted reply text, not provider evidence. The fixture and helpers here also
serve ``test_story_6_4_task_control.py``.
"""

from __future__ import annotations

import json
import os
import re
import shlex
import time
from contextlib import contextmanager
from typing import NamedTuple

from pathlib import Path

import harness
from decision_frame_helpers import open_decision
from fixtures.scene_provider import SceneStub
from harness import RustainTUI
from keys import ESC, ENTER, CTRL_X

HUB_TASKS = "Mission Control \u00b7 Tasks"


def _leader_menu_open(screen: str) -> bool:
    """The Ctrl+X leader menu: a box whose top border names the chord."""
    return any(line.strip().startswith("┌") and "Ctrl+X" in line for line in screen.split("\n"))


def _send_chord_ctrl_x_t(tui: RustainTUI) -> None:
    """Ctrl+X, wait for the leader menu, then 't': Mission Control opens on its Tasks tab
    (the call returns once the frame title is on screen)."""
    tui.send(CTRL_X)
    tui.wait_until(_leader_menu_open, "the Ctrl+X leader menu")
    tui.send("t")
    assert tui.wait_for_screen(HUB_TASKS, timeout=5.0), tui.get_screen_text()


# ── Scenario 1, 2, 8, 10: the chord, Esc and the chord over History ─────────


def test_chord_opens_panel(tui_monitor: RustainTUI):
    """Ctrl+X, t opens Mission Control on its Tasks tab (zero state: no plan) at the default
    130x30 terminal (no narrow guard); Esc closes it; the chord opens it again over History.

    The row/rail behaviour at narrow widths is exercised by the Rust conformance tests.
    """
    tui = tui_monitor
    assert "Mission Control ·" not in tui.get_screen_text(), "the hub must be closed at spawn"
    _send_chord_ctrl_x_t(tui)
    tui.wait_until(lambda s: HUB_TASKS in s and "No active plan" in s,
                   "the Tasks tab zero state")

    tui.send(ESC)
    assert tui.wait_for_screen_not_contains("Mission Control ·", timeout=5.0), tui.get_screen_text()

    tui.open_history()
    _send_chord_ctrl_x_t(tui)


# ═════════════════════════════════════════════════════════════════════════════
# Native scene proofs: real binary, loopback SceneStub, isolated HOME, 80x24
# ═════════════════════════════════════════════════════════════════════════════
#
# One fixture serves this file and ``test_story_6_4_task_control.py``. The only scripted turn
# that matters to the plan is the model's ``propose_plan`` call. Everything after it is the
# product: the plan card decision, the scheduler's ``Now executing task <n>: <title>.``
# request per task, each outcome (a reply holding a failure word and no tool success is the
# product's own Failure classification), the Tasks rows, the task windows, the decisions and
# the clipboard output. Nothing here seeds plan or task state or sets a rail.

# The frame title of the hub, and of a task window stacked over it (``Mission Control · Tasks ›
# Task <n> · <title>``): the hub's tab is on top only while the second group is absent.
HUB_FRAME = re.compile(r"(?:│\s*|\s*)┌ ?Mission Control · Tasks(?: › Task (\d+) · (.+?))? ?─*┐\s*")
TASK_ROW = re.compile(r"│(▸ |  )(\d+)\. (\S+) (.*)")
DONE, FAILED, RUNNING, PENDING = "✓", "✗", "●", "⏳"

ALPHA_BODY = "ALPHA-BODY first deliverable text"
BETA_BODY = "BETA-BODY second deliverable text"
GAMMA_BODY = "GAMMA-BODY third deliverable text"

WIRE_KINDS = {"health_check", "models_dev", "discovery", "probe", "title"}


def _text(text):
    return [{"type": "text", "text": text}]


def _bash_call(gate):
    return [{"type": "tool_use", "name": "Bash", "input": {"command": gate.command}}]


def _alive(pid):
    """POSIX liveness probe: signal 0 sends nothing and fails once the PID is reaped."""
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


class _Gate:
    """Test-owned FIFO gate for one real Bash tool call, released only by the test.

    The fixture holds the FIFO O_RDWR until `close`. The command opens its own read
    descriptor, publishes its shell PID, then blocks on a valid `go` token; closing the
    fixture descriptor leaves a held shell at EOF so it exits. No process is ever signalled.
    """

    def __init__(self, root: Path, tail: str):
        root.mkdir()
        self.fifo, self.started, self.completed = root / "gate", root / "started", root / "completed"
        self.tail = tail
        self.pid = None
        self._fd = None
        os.mkfifo(self.fifo)
        self._fd = os.open(self.fifo, os.O_RDWR)

    @property
    def command(self):
        quote = shlex.quote
        return (
            f"exec 3< {quote(str(self.fifo))}; "
            f"printf '%s\\n' \"$$\" > {quote(str(self.started))}; "
            "IFS= read -r token <&3 && [ \"$token\" = go ] || exit 1; "
            f"printf 'completed\\n' > {quote(str(self.completed))}; "
            f"printf '%s\\n' {quote(self.tail)}"
        )

    def read_pid(self):
        """The recorded shell PID once fully written, else None."""
        try:
            text = self.started.read_text()
        except FileNotFoundError:
            return None
        if not text.endswith("\n"):
            return None
        try:
            self.pid = int(text)
        except ValueError:
            return None
        return self.pid

    def release(self):
        os.write(self._fd, b"go\n")

    def close(self):
        if self._fd is not None:
            os.close(self._fd)
            self._fd = None


class _Leg(NamedTuple):
    tui: RustainTUI
    stub: SceneStub
    gate: "_Gate | None"
    persona: str
    prompt: str
    workspace: Path
    total: int

    @property
    def clipboard(self) -> Path:
        """The product's own clipboard sink (`RUSTAIN_CLIPBOARD=file` writes `clipboard.txt` into
        the product data root, `tui.data_root`, which D-44 keeps outside the workspace); the
        system clipboard is never touched."""
        return self.tui.data_root / "clipboard.txt"


@contextmanager
def _plan_leg(tmp_path, monkeypatch, name, title, tasks, executors, gate_tail=None):
    """One isolated 80x24 leg: scripted `propose_plan`, then `executors(gate)` turns.

    `executors` returns `(expect, stop_reason, content)` turns served to the scheduler's
    per-task requests, in order. HOME, workspace, data dir and clipboard sink are scratch;
    the harness's .env is not read and no provider variable is forwarded.
    """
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
        gate = _Gate(workspace / "gate", gate_tail) if gate_tail else None
        persona = f"scene-{name}"
        prompt = f"propose the {name} plan"
        plan_call = [{"type": "tool_use", "name": "propose_plan",
                      "input": {"title": title, "tasks": [{"title": task} for task in tasks]}}]
        turns = [
            (prompt, "tool_use", plan_call),
            ("Plan proposed", "end_turn", _text("The plan card is up.")),
            *executors(gate),
        ]
        scene = root / "scene.json"
        scene.write_text(json.dumps({"scene": name, "personas": {persona: {"turns": [
            {"expect": expect, "stop_reason": stop, "content": content,
             "usage": {"input_tokens": 5, "output_tokens": 3}}
            for expect, stop, content in turns
        ]}}}), encoding="utf-8")
        with SceneStub(scene, root / "requests.jsonl") as stub:
            env = {**stub.env(persona, home), "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                   "RUSTAIN_CLIPBOARD": "file"}
            with RustainTUI(build=False, workspace=workspace, allowed_tools=["Bash", "propose_plan"],
                            env_overrides=env) as tui:
                assert tui._child.getwinsize() == (24, 80)
                yield _Leg(tui, stub, gate, persona, prompt, workspace, len(turns))
    finally:
        if gate is not None:
            gate.close()


def _turn_rows(stub):
    return [row for row in stub.rows() if "turn" in row]


def _wire_plan(leg, titles):
    """`(last user text, tool results)` per request of a plan whose tasks run text-only."""
    return [(leg.prompt, 0), ("Plan proposed", 1),
            *[(f"Now executing task {number}: {title}.", 0) for number, title in enumerate(titles, 1)]]


def _assert_wire(leg, expected):
    """Exact request count and order, no desync, only the allowed non-turn requests."""
    turns = _turn_rows(leg.stub)
    assert [row["turn"] for row in turns] == list(range(1, len(expected) + 1)), turns
    for row, (needle, results) in zip(turns, expected):
        assert row["tool_results"] == results, row
        assert (row["last_user"] == needle) if results == 0 else (needle in row["last_user"]), row
    assert all(row["path"] == "/v1/messages" and row["persona"] == leg.persona
               and row["stream"] is True and row["desync"] is False for row in turns), turns
    others = [row for row in leg.stub.rows() if "turn" not in row]
    assert all(row.get("kind") in WIRE_KINDS for row in others), others


def _settle(tui, quiet=0.4, timeout=10.0):
    """Wait until the painted screen has been unchanged for `quiet` seconds (bounded)."""
    deadline = time.monotonic() + timeout
    previous, since = None, time.monotonic()
    while True:
        screen = tui.get_screen_text()
        now = time.monotonic()
        if screen != previous:
            previous, since = screen, now
        elif now - since >= quiet:
            return screen
        assert now < deadline, f"screen never settled:\n{screen}"


def _propose_and_approve(leg):
    """Type the prompt, wait for the product's own plan card decision, approve it with `y`.

    """
    tui = leg.tui
    tui.send_message(leg.prompt)
    tui.wait_until(lambda screen: len(_turn_rows(leg.stub)) >= 2,
                   "the proposing turn's tool result on the wire", timeout=12)
    open_decision(tui, "Plan card", ("[y] Approve", "[n] Reject"), timeout=12)
    tui.wait_until(lambda screen: "Ready" in harness.status_row(screen),
                   "idle status behind the plan card", timeout=12)
    hidden = tui._screen.cursor.hidden
    tui.send("y")
    tui.wait_until(lambda screen: "Decision: Plan card" not in screen, "the plan card resolved", timeout=15)
    return hidden


def _plan_summary(leg, completed, total):
    """Block until the product has finished the plan: its own `<completed>/<total> tasks
    completed` summary and an idle status, with every scripted request served."""
    needle = f"{completed}/{total} tasks completed"
    leg.tui.wait_until(lambda screen: needle in screen and "Ready" in harness.status_row(screen),
                       f"the {needle!r} summary and an idle status", timeout=20)
    assert len(_turn_rows(leg.stub)) == leg.total, _turn_rows(leg.stub)


def _frame(screen):
    """`(rows of the Mission Control frame on top, title match)`, or None when none is painted."""
    rows = [row.rstrip() for row in screen.split("\n")]
    for top, row in enumerate(rows):
        match = HUB_FRAME.fullmatch(row)
        if match is None:
            continue
        bottom = next((i for i in range(top + 1, len(rows)) if re.fullmatch(r"\s*└─*┘\s*", rows[i])), None)
        if bottom is not None and bottom >= top + 3:
            return rows[top:bottom + 1], match
    return None


def _tab_rows(screen):
    """`{task number: (selected, glyph, rest of the row)}` of the Tasks tab; None unless
    the tab itself (not a window over it) is the painted frame."""
    found = _frame(screen)
    if found is None or found[1].group(1) is not None:
        return None
    parsed = {}
    for line in found[0][1:-1]:
        match = TASK_ROW.search(line)
        if match:
            parsed[int(match.group(2))] = (match.group(1) == "▸ ", match.group(3), match.group(4))
    return parsed


def _tab_shows(screen, expected, selected):
    """The tab paints exactly `expected` `{number: (glyph, title)}` rows, with `selected` the
    one marked row."""
    rows = _tab_rows(screen)
    return (rows is not None and set(rows) == set(expected)
            and all(rows[n][1] == glyph and rows[n][2].startswith(title)
                    for n, (glyph, title) in expected.items())
            and [n for n, row in rows.items() if row[0]] == [selected])


def _window(screen):
    """`(number, title, frame rows)` of the task window on top, else None."""
    found = _frame(screen)
    if found is None or found[1].group(1) is None:
        return None
    return int(found[1].group(1)), found[1].group(2).strip(), found[0]


def _plain(rows):
    return " ".join(" ".join(rows).replace("│", " ").split())


def _rail(rows):
    """The rail of a Mission Control frame: the last row inside its border."""
    return " ".join(rows[-2].replace("│", " ").split())


def _open_tasks(tui):
    """The real chord: Ctrl+X, the leader menu, then `t`; returns once a Tasks tab row is painted."""
    tui.send(CTRL_X)
    tui.wait_until(_leader_menu_open, "the Ctrl+X leader menu", timeout=10)
    tui.send("t")
    return tui.wait_until(lambda screen: bool(_tab_rows(screen)), "the populated Tasks tab", timeout=15)


def _open_window(tui, number, title):
    """`Enter` on the selected row; returns the window frame rows once its exact title is up."""
    tui.send(ENTER)
    screen = tui.wait_until(lambda s: (_window(s) or (None, None))[:2] == (number, title),
                            f"the 'Task {number} · {title}' window", timeout=10)
    return _window(screen)[2]


def _step(tui, key, rows, selected, moves):
    """One real j/k: a moving key waits for the painted marker; a clamped one must settle unchanged."""
    tui.send(key)
    if moves:
        return tui.wait_until(lambda screen: _tab_shows(screen, rows, selected),
                              f"the marker on row {selected} after {key!r}", timeout=10)
    screen = _settle(tui)
    assert _tab_shows(screen, rows, selected), screen
    return screen


# ── Scenario 3: plan start opens nothing; the chord then shows the same live plan ──


def test_scene_plan_start_keeps_focus_and_the_chord_opens_the_populated_tasks_tab(tmp_path, monkeypatch):
    """Replaces ``test_auto_open_on_execution_started``.

    A real approved plan starts its first task (a real Bash shell held on a test-owned FIFO), so
    the plan is observably mid-run: no Mission Control frame and no decision appears on any
    painted screen between approval and the running shell, the cursor focus is unchanged, and
    only then the real chord opens the Tasks tab listing that plan's two tasks with task 1
    Running. The chord does not disturb the running tool; releasing it lets the plan finish.
    """
    titles = ["Print alpha", "Print beta"]

    def executors(gate):
        return [
            ("Now executing task 1", "tool_use", _bash_call(gate)),
            (gate.tail, "end_turn", _text("alpha step finished")),
            ("Now executing task 2", "end_turn", _text("beta step finished")),
        ]

    with _plan_leg(tmp_path, monkeypatch, "start", "Panel Test", titles, executors, "ALPHA-TAIL") as leg:
        tui, gate = leg.tui, leg.gate
        _propose_and_approve(leg)

        def untouched_until_running(screen):
            assert _frame(screen) is None, screen  # the idle strip also says "Mission Control"
            assert "Decision:" not in screen, screen
            return gate.read_pid() is not None

        tui.wait_until(untouched_until_running, "task one's shell blocked on its gate with nothing opened",
                       timeout=12)
        pid = gate.pid
        assert _alive(pid) and not gate.completed.exists()
        assert [row["turn"] for row in _turn_rows(leg.stub)] == [1, 2, 3]
        screen = tui.get_screen_text()
        assert harness.composer_top(screen.split("\n")) is not None, screen  # the composer, not a panel, is on top

        _open_tasks(tui)
        rows = {1: (RUNNING, "Print alpha"), 2: (PENDING, "Print beta")}
        tui.wait_until(lambda screen: _tab_shows(screen, rows, 1),
                       "the live plan's two rows with task one running and selected", timeout=15)
        assert _alive(pid) and not gate.completed.exists()

        tui.send(ESC)
        tui.wait_until(lambda screen: _frame(screen) is None, "the Tasks tab closed", timeout=10)
        gate.release()
        _plan_summary(leg, 2, 2)
        assert gate.completed.exists() and not _alive(pid)
        _assert_wire(leg, [(leg.prompt, 0), ("Plan proposed", 1),
                           ("Now executing task 1: Print alpha.", 0), ("ALPHA-TAIL", 1),
                           ("Now executing task 2: Print beta.", 0)])


# ── Scenarios 4-6, 11: j/k, Enter, Esc and distinct task windows ──


def test_scene_completed_plan_tab_moves_with_j_k_and_each_task_opens_its_own_window(tmp_path, monkeypatch):
    """Replaces ``test_panel_navigation``, ``test_drill_down``, ``test_drill_down_back`` and
    ``test_task_detail_content_varies_per_task``.

    After a real three-task plan completes, the chord paints three Completed rows with row 1
    marked. Real `j`/`k` move the painted marker one row per key and clamp at both ends while
    the tab stays on top. `Enter` on each row opens the frame ``Task <n> · <title>`` whose
    exact body is that task's own result and none of the others'; `Esc` returns to the tab with
    the same row still marked; the three windows are pairwise different.
    """
    titles = ["Print alpha", "Print beta", "Print gamma"]
    bodies = [ALPHA_BODY, BETA_BODY, GAMMA_BODY]

    def executors(gate):
        return [(f"Now executing task {number}", "end_turn", _text(body))
                for number, body in enumerate(bodies, 1)]

    with _plan_leg(tmp_path, monkeypatch, "browse", "Panel Test", titles, executors) as leg:
        tui = leg.tui
        _propose_and_approve(leg)
        _plan_summary(leg, 3, 3)

        rows = {number: (DONE, title) for number, title in enumerate(titles, 1)}
        _open_tasks(tui)
        tui.wait_until(lambda screen: _tab_shows(screen, rows, 1), "three Completed rows with row 1 marked",
                       timeout=15)
        for key, selected, moves in (("j", 2, True), ("j", 3, True), ("j", 3, False),
                                     ("k", 2, True), ("k", 1, True), ("k", 1, False)):
            _step(tui, key, rows, selected, moves)

        texts = []
        for number, (title, body) in enumerate(zip(titles, bodies), 1):
            frame_rows = _open_window(tui, number, title)
            text = _plain(frame_rows)
            assert f"Task {number}. {title}" in text and "Completed" in text, text
            assert body in text, text
            assert not any(other in text for other in bodies if other != body), text
            texts.append(text)
            tui.send(ESC)
            tui.wait_until(lambda screen, n=number: _tab_shows(screen, rows, n),
                           f"the Tasks tab back with row {number} still marked", timeout=10)
            if number < len(titles):
                _step(tui, "j", rows, number + 1, True)
        assert len(set(texts)) == len(texts), texts
        _assert_wire(leg, _wire_plan(leg, titles))


# ── Scenario 12: the copy key emits each selected task's own result bytes ──


def test_scene_task_window_copy_emits_each_selected_tasks_exact_result_bytes(tmp_path, monkeypatch):
    """Replaces ``test_task_detail_copy_result_differs_per_task``.

    The product's own clipboard sink is redirected to a scratch file (`RUSTAIN_CLIPBOARD=file`
    under the harness data dir); the system clipboard is untouched. Nothing is copied by the
    plan run itself. Real `Enter`, `c` in task 1's window emits exactly its result; after `Esc`,
    `j`, `Enter`, `c` in task 2's window emits exactly its own, which differs.
    """
    titles = ["Print alpha", "Print beta"]
    bodies = [ALPHA_BODY, BETA_BODY]

    def executors(gate):
        return [(f"Now executing task {number}", "end_turn", _text(body))
                for number, body in enumerate(bodies, 1)]

    def copied(leg, expected):
        leg.tui.wait_until(lambda screen: leg.clipboard.exists() and leg.clipboard.read_bytes() == expected,
                           f"the clipboard sink holding exactly {expected!r}", timeout=10)

    with _plan_leg(tmp_path, monkeypatch, "copy", "Panel Test", titles, executors) as leg:
        tui = leg.tui
        _propose_and_approve(leg)
        _plan_summary(leg, 2, 2)
        assert not leg.clipboard.exists()

        rows = {number: (DONE, title) for number, title in enumerate(titles, 1)}
        _open_tasks(tui)
        tui.wait_until(lambda screen: _tab_shows(screen, rows, 1), "two Completed rows with row 1 marked",
                       timeout=15)
        payloads = []
        for number, (title, body) in enumerate(zip(titles, bodies), 1):
            _open_window(tui, number, title)
            assert not leg.clipboard.exists()
            tui.send("c")
            copied(leg, body.encode())
            payloads.append(leg.clipboard.read_bytes())
            leg.clipboard.unlink()
            tui.send(ESC)
            tui.wait_until(lambda screen, n=number: _tab_shows(screen, rows, n),
                           f"the Tasks tab back with row {number} marked", timeout=10)
            if number < len(titles):
                _step(tui, "j", rows, number + 1, True)
        assert payloads == [ALPHA_BODY.encode(), BETA_BODY.encode()] and payloads[0] != payloads[1]
        _assert_wire(leg, _wire_plan(leg, titles))


# ── Scenario 7: a real failed task's window offers exactly its failed-task keys ──


def test_scene_failed_task_window_offers_retry_skip_edit_and_gates_the_rest(tmp_path, monkeypatch):
    """Replaces ``test_failed_task_action_row`` without any skip path.

    The first task's scripted reply holds a failure word and no tool succeeds, so the
    product itself classifies it Failed; the second task completes. The Tasks tab paints the
    failed row with the ✗ glyph and offers Skip but neither Pause nor Cancel plan (the plan
    is finished). The failed task's window rail offers `[r] Retry`, `[s] Skip` and `[e] Edit`
    and not Pause, shows its error, and `p` (not offered) leaves the frame unchanged. The
    completed task's window offers none of the failed-task keys.
    """
    titles = ["Read missing file", "Echo after"]
    error = "I cannot read the missing file because it does not exist"

    def executors(gate):
        return [
            ("Now executing task 1", "end_turn", _text(error)),
            ("Now executing task 2", "end_turn", _text("echo step finished")),
        ]

    with _plan_leg(tmp_path, monkeypatch, "failed", "Fail Panel Test", titles, executors) as leg:
        tui = leg.tui
        _propose_and_approve(leg)
        _plan_summary(leg, 1, 2)

        rows = {1: (FAILED, "Read missing file"), 2: (DONE, "Echo after")}
        screen = _open_tasks(tui)
        screen = tui.wait_until(lambda s: _tab_shows(s, rows, 1), "the failed row marked above a Completed row",
                                timeout=15)
        rail = _rail(_frame(screen)[0])
        assert "Open" in rail and "Skip" in rail, rail
        assert "Pause" not in rail and "Cancel plan" not in rail, rail

        frame_rows = _open_window(tui, 1, "Read missing file")
        text, rail = _plain(frame_rows), _rail(frame_rows)
        assert "Failed" in text and "I cannot read the missing file" in text, text
        for offered in ("[r] Retry", "[s] Skip", "[e] Edit"):
            assert offered in rail, rail
        assert "[p]" not in rail and "Pause" not in rail, rail
        before = _frame(_settle(tui))[0]
        tui.send("p")
        after = _frame(_settle(tui))
        assert after is not None and after[0] == before, "an unoffered key changed the failed window"

        tui.send(ESC)
        tui.wait_until(lambda s: _tab_shows(s, rows, 1), "the Tasks tab back on the failed row", timeout=10)
        _step(tui, "j", rows, 2, True)
        frame_rows = _open_window(tui, 2, "Echo after")
        rail = _rail(frame_rows)
        assert "Copy" in rail and "Back" in rail, rail
        for absent in ("Retry", "Skip", "Edit", "Pause"):
            assert absent not in rail, rail
        _assert_wire(leg, _wire_plan(leg, titles))
