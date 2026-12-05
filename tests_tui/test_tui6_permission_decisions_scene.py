"""TUI-6: deterministic native permission-decision scenes.

Real 80x24 TUI, pinned binary, loopback `SceneStub` provider, isolated HOME / workspace /
dotenv, and a workspace with no pre-allowed tool, so a real `Bash` call raises the real
decision frame. Every wait is a bounded structural predicate on the painted frame or on the
stub's request log; there is no sleep, no live provider, and no seeded approval state.
Bash commands only echo and create marker files relative to the scratch workspace.

* `test_scene_permission_decision_deferral_denial_and_feedback`: the full rail and exact command
  preview, `y`, `n`, `f` with operator text, and Esc deferral reopening the same item.
* `test_scene_permission_queue_drains_distinct_requests`: two real in-flight requests from two tabs.
* `test_scene_permission_batch_of_bash_calls_prompts_one_at_a_time`: `Bash` is not `parallel_safe`,
  so one response with several Bash calls never stacks requests.
"""

import hashlib
import json
import os
import re
import time
from contextlib import contextmanager

import harness
from decision_frame_helpers import decision_frame, has_row
from fixtures.scene_provider import SceneStub
from harness import RustainTUI
from keys import CTRL_T, DOWN, ENTER, ESC, UP
from test_story_4_4_tabs import _stage_rows, _tab_labels

RAIL = ("[y] Allow  [s] Session  [a] Always",
        "[n] Deny  [f] Deny + feedback  [r] Review")
CONTROLS = ("[y] Allow", "[s] Session", "[a] Always",
            "[n] Deny", "[f] Deny + feedback", "[r] Review")
DENIED = "Permission denied by user"  # tool_scheduler: Reject { feedback: None }
FEEDBACK = "use archive instead"
FEEDBACK_RESULT = f'Tool denied. User feedback: "{FEEDBACK}"'  # permission_chain::format_feedback_message
NON_TURN_KINDS = {"health_check", "models_dev", "discovery", "probe", "title"}

_PENDING = re.compile(r"\| (\d+) pending")
_CHIP = re.compile(r"Needs you \((\d+)\) \^X q")


# ── Scene and world ───────────────────────────────────────────────────────────

def _text(text):
    return [{"type": "text", "text": text}]


def _bash(tool_id, command):
    """One scripted Bash call with a deterministic, unique tool_use id."""
    return [{"type": "tool_use", "id": tool_id, "name": "Bash", "input": {"command": command}}]


@contextmanager
def _world(tmp_path, monkeypatch, name, turns):
    """One isolated native 80x24 leg: no checkout dotenv, scratch HOME, loopback provider."""
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    monkeypatch.setattr(harness, "ENV_FILE", tmp_path / "no-dotenv")
    monkeypatch.setattr(harness, "_load_env", lambda: {"TERM": "xterm-256color"})
    root = tmp_path / name
    home, workspace = root / "home", root / "workspace"
    home.mkdir(parents=True)
    workspace.mkdir()
    persona = f"scene-{name}"
    scene = root / "scene.json"
    scene.write_text(json.dumps({"scene": name, "personas": {persona: {"turns": [
        {"expect": expect, "stop_reason": stop, "content": content,
         "usage": {"input_tokens": 5, "output_tokens": 3}}
        for expect, stop, content in turns
    ]}}, "request_observations": {"needles": {}, "tool_results": True}}), encoding="utf-8")
    with SceneStub(scene, root / "requests.jsonl") as stub:
        env = {**stub.env(persona, home), "PATH": os.environ.get("PATH", "/usr/bin:/bin")}
        # No pre-allowed tool: Bash must raise a real permission request.
        with RustainTUI(build=False, workspace=workspace, allowed_tools=[], env_overrides=env) as tui:
            assert tui._child.getwinsize() == (24, 80)
            yield tui, stub, workspace, persona


def _turn_rows(stub):
    return [row for row in stub.rows() if "turn" in row]


def _assert_wire(stub, persona, expected):
    """Exact request count, order, tool-result count; no desync, no stray HTTP kind."""
    turns = _turn_rows(stub)
    assert [(r["turn"], r["tool_results"]) for r in turns] == expected, turns
    assert all(r["path"] == "/v1/messages" and r["persona"] == persona and r["stream"] is True
               and r["desync"] is False for r in turns), turns
    others = [r for r in stub.rows() if "turn" not in r]
    assert all(r.get("kind") in NON_TURN_KINDS for r in others), others
    return turns


def _result(tool_id, content, is_error):
    """The expected wire tool_result: exact id, error flag, SHA-256 of the exact UTF-8 content."""
    return {"tool_use_id": tool_id, "is_error": is_error,
            "content_sha256": hashlib.sha256(content.encode("utf-8")).hexdigest()}


def _assert_results(row, *expected):
    """The request's own (last user message's) tool results, in order, against the stub's observation."""
    assert row["tool_results"] == len(expected), row
    observed = [{**item, "is_error": bool(item.get("is_error", False))}
                for item in row["request_observations"]["tool_results"]]
    assert observed[-len(expected):] == list(expected), row


# ── Painted predicates ────────────────────────────────────────────────────────

def _permission_frame(screen, command, pending=1):
    """The complete Permission sheet for exactly `command`: breadcrumb with its pending
    count, the full two-row rail, and the one-row `command:` preview. None while torn."""
    content = decision_frame(screen, "Permission", RAIL, crumb_title="Permission Bash")
    if not content or content[0] != f"Needs you › Permission Bash | {pending} pending":
        return None
    if not all(rail in content for rail in RAIL) or f"│ command: {command}" not in content:
        return None
    return content


def _any_frame(screen):
    return "Decision: Permission" in screen


def _chip(screen):
    match = _CHIP.search(harness.status_row(screen))
    return int(match.group(1)) if match else None


def _ready(screen):
    return "Ready" in harness.status_row(screen) and not _any_frame(screen) and _chip(screen) is None


def _composer(screen):
    lines = screen.split("\n")
    bottom = max((i for i, line in enumerate(lines) if line.strip().startswith("└")), default=None)
    top = harness.composer_top(lines)
    if bottom is None or top is None:
        return ""
    return "\n".join(line.strip().strip("│").strip() for line in lines[top + 1:bottom]).strip()


def _list_rows(screen):
    """Per Permission row of the open Needs-you list, oldest first: (selected, deferred). None when
    the list is not painted. Ages in the rows tick and are never compared."""
    lines = screen.split("\n")
    if not any(line.startswith("┌ Needs you ") for line in lines) or "[Enter] Open" not in screen:
        return None
    rows_ = [(("▸" in line), ("deferred" in line)) for line in lines if "Permission · Bash" in line]
    return rows_ or None


def _stable(tui, predicate, label, quiet=0.6, timeout=30.0):
    """The predicate's value holds, unchanged, beyond the 500 ms inert window. The value (a frame
    payload) is compared, not the whole screen."""
    deadline = time.monotonic() + timeout
    value = since = None
    while True:
        screen = tui.get_screen_text()
        now = time.monotonic()
        current = predicate(screen)
        if not current:
            value = since = None
        elif current != value:
            value, since = current, now
        elif now - since >= quiet:
            return screen
        assert now < deadline, f"{label} did not stabilize:\n{screen}"


def _hold(tui, predicate, label, duration=0.8):
    """The predicate must stay true on every poll for `duration` (nothing moves by itself)."""
    end = time.monotonic() + duration
    while True:
        screen = tui.get_screen_text()
        assert predicate(screen), f"{label}:\n{screen}"
        if time.monotonic() >= end:
            return screen


def _submit(tui, text):
    """Bracketed paste then Enter: a typed key within 1 s of arrival would park the frame as a chip."""
    tui.send(f"\x1b[200~{text}\x1b[201~\r")


def _to_chat(tui):
    tui.send(ESC)
    tui.wait_until(lambda s: tui._screen.cursor.hidden, "Chat focus (cursor hidden)", timeout=10)


def _to_input(tui):
    tui.send("i")
    tui.wait_until(lambda s: not tui._screen.cursor.hidden, "Input focus (cursor visible)", timeout=10)


def _open_permission(tui, command, pending=1, queue=None, want=0, timeout=12.0, observe=None):
    """Reach the exact Permission frame for `command`, past its inert window, whichever way the
    request arrived: an active frame, or parked behind the `Needs you (N) ^X q` chip. A parked
    request is opened with Ctrl+X q, the list row order is read (oldest first; `queue` pins each
    row's `deferred` flag), the selection is moved explicitly to row `want`, and Enter opens it.
    Stability compares only the structural state (frame payload, selection flags), never the
    ticking list ages or stage."""
    deadline = time.monotonic() + timeout
    state = since = None
    sent = {}
    while True:
        screen = tui.get_screen_text()
        if observe:
            observe(screen)
        now = time.monotonic()
        frame = _permission_frame(screen, command, pending)
        listed = _list_rows(screen)
        if frame:
            current = ("frame", frame)
        elif listed:
            current = ("list", tuple(listed))
        elif _chip(screen) is not None and not _any_frame(screen):
            current = ("chip", _chip(screen))
        else:
            current = None  # torn, a stale frame still closing, or the leader menu: keep waiting
        if current != state:
            state, since = current, now
        elif current is not None and now - since >= 0.6:
            if current[0] == "frame":
                return screen
            if current[0] == "chip":
                if now - sent.get("q", -9.0) >= 2.0:
                    tui.send("\x18q")
                    sent["q"] = now
            else:
                rows_ = current[1]
                if queue is not None:
                    assert [deferred for _, deferred in rows_] == queue, screen
                selected = [i for i, (mark, _) in enumerate(rows_) if mark]
                assert len(selected) == 1, screen
                at = selected[0]
                key = ENTER if at == want else (UP if at > want else DOWN)
                if now - sent.get((key, at), -9.0) >= 2.0:
                    tui.send(key)
                    sent[(key, at)] = now
        assert now < deadline, f"permission frame for {command!r} ({pending} pending):\n{screen}"


def _park(tui, count, timeout=12.0):
    """Esc parks the active frame (a second Esc only if it returned to the list) as `count` chips."""
    deadline = time.monotonic() + timeout
    tui.send(ESC)
    sent = time.monotonic()
    while True:
        screen = tui.get_screen_text()
        now = time.monotonic()
        if not _any_frame(screen) and _list_rows(screen) is None and _chip(screen) == count:
            return screen
        if (_any_frame(screen) or _list_rows(screen)) and now - sent >= 1.5:
            tui.send(ESC)
            sent = now
        assert now < deadline, f"Esc did not park the request as {count} chip(s):\n{screen}"


def _answer(tui, key, command, pending=1):
    """Press one rail key on the stable frame and wait until that frame is gone."""
    tui.send(key)
    tui.wait_until(lambda s: _permission_frame(s, command, pending) is None, f"frame for {command!r} to close",
                   timeout=30)


def _failed_row(screen, command, error):
    """A failed Bash header for exactly `command` in the Stage rows, directly followed by the
    actual error text row. Stage rows exclude the toast and status rows."""
    stage = _stage_rows(screen)
    header = re.compile(rf"┃ ✗ Bash {re.escape(command)}(?: · \d+\.\ds)?")
    return any(header.fullmatch(row) and stage[i + 1:i + 2] == (f"┃ {error}",)
               for i, row in enumerate(stage))


def _full_rail(frame):
    joined = " ".join(frame)
    assert all(control in joined for control in CONTROLS), frame
    assert all(rail in frame for rail in RAIL), frame


# ── 1. Decision frame, effect gating, n, f and Esc deferral ───────────────────

ALLOW = "echo allow-out; : > allow-marker"
DENY = "echo deny-out; : > deny-marker"
FEEDBACK_CMD = "echo feedback-out; : > feedback-marker"
DEFER = "echo defer-out; : > defer-marker"


def test_scene_permission_decision_deferral_denial_and_feedback(tmp_path, monkeypatch):
    turns = [
        ("decision allow prompt", "tool_use", _bash("toolu_allow", ALLOW)),
        ("allow-out", "end_turn", _text("Allow acknowledged.")),
        ("decision deny prompt", "tool_use", _bash("toolu_deny", DENY)),
        (DENIED, "end_turn", _text("Deny acknowledged.")),
        ("decision feedback prompt", "tool_use", _bash("toolu_feedback", FEEDBACK_CMD)),
        (FEEDBACK_RESULT, "end_turn", _text("Feedback acknowledged.")),
        ("decision defer prompt", "tool_use", _bash("toolu_defer", DEFER)),
        (DENIED, "end_turn", _text("Deferral acknowledged.")),
    ]
    with _world(tmp_path, monkeypatch, "decisions", turns) as (tui, stub, ws, persona):
        # Leg 1 — the exact real frame: full rail, exact command preview, effect held until `y`.
        _submit(tui, "decision allow prompt")
        screen = _open_permission(tui, ALLOW)
        _full_rail(_permission_frame(screen, ALLOW))
        assert not (ws / "allow-marker").exists(), "the tool must not run before a decision"
        assert [r["turn"] for r in _turn_rows(stub)] == [1]
        tui.send("y")
        tui.wait_until(lambda s: (ws / "allow-marker").exists(), "the allowed Bash to run", timeout=30)
        tui.wait_until(lambda s: has_row(s, "Allow acknowledged.") and _ready(s),
                       "the allowed turn's reply and Ready", timeout=30)
        turns_seen = _assert_wire(stub, persona, [(1, 0), (2, 1)])
        assert "allow-out" in turns_seen[1]["last_user"], turns_seen
        _assert_results(turns_seen[1], _result("toolu_allow", "allow-out\n", False))

        # Leg 2 — `n`: no execution, a plain error result on the wire, no feedback text.
        _submit(tui, "decision deny prompt")
        screen = _open_permission(tui, DENY)
        _full_rail(_permission_frame(screen, DENY))
        _answer(tui, "n", DENY)
        tui.wait_until(lambda s: has_row(s, "Deny acknowledged.") and _ready(s),
                       "the denied turn's reply and Ready", timeout=30)
        turns_seen = _assert_wire(stub, persona, [(1, 0), (2, 1), (3, 0), (4, 1)])
        assert turns_seen[3]["last_user"] == DENIED, turns_seen
        _assert_results(turns_seen[3], _result("toolu_deny", DENIED, True))
        tui.wait_until(lambda s: _failed_row(s, DENY, DENIED), "the denied row in the Stage", timeout=15)
        assert not (ws / "deny-marker").exists()

        # Leg 3 — `f`: the operator-editor text, in the frame field and not the composer, is the
        # tool error result on the wire and is painted as the visible rejection.
        _submit(tui, "decision feedback prompt")
        screen = _open_permission(tui, FEEDBACK_CMD)
        _full_rail(_permission_frame(screen, FEEDBACK_CMD))
        composer = _composer(screen)
        tui.send("f")
        tui.wait_until(lambda s: "Feedback:" in s and "[Enter] Send" in s and "[Esc] Back" in s,
                       "the feedback field", timeout=10)
        tui.send(FEEDBACK)
        screen = tui.wait_until(lambda s: has_row(s, f"Feedback: {FEEDBACK}"),
                                "the typed feedback in the frame field", timeout=10)
        assert _composer(screen) == composer, screen
        tui.send(ENTER)
        tui.wait_until(lambda s: _failed_row(s, FEEDBACK_CMD, FEEDBACK_RESULT),
                       "the failed Bash row with the exact feedback text in the Stage", timeout=30)
        tui.wait_until(lambda s: has_row(s, "Feedback acknowledged.") and _ready(s),
                       "the feedback turn's reply and Ready", timeout=30)
        turns_seen = _assert_wire(stub, persona, [(1, 0), (2, 1), (3, 0), (4, 1), (5, 0), (6, 1)])
        assert turns_seen[5]["last_user"] == FEEDBACK_RESULT != turns_seen[3]["last_user"], turns_seen
        _assert_results(turns_seen[5], _result("toolu_feedback", FEEDBACK_RESULT, True))
        assert not (ws / "feedback-marker").exists()

        # Leg 4 — Esc parks the same undecided item; Ctrl+X q reopens exactly it; `n` decides once.
        # (Last: a deferral keeps later arrivals as chips for a minute.)
        _submit(tui, "decision defer prompt")
        screen = _open_permission(tui, DEFER)
        before = _permission_frame(screen, DEFER)
        _full_rail(before)
        _park(tui, 1)
        _hold(tui, lambda s: not _any_frame(s) and _chip(s) == 1 and not (ws / "defer-marker").exists()
              and len(_turn_rows(stub)) == 7, "Esc decided nothing: one chip, no run, no request")
        screen = _open_permission(tui, DEFER, queue=[True])
        reopened = screen
        assert _permission_frame(reopened, DEFER) == before, (before, reopened)
        assert not (ws / "defer-marker").exists() and len(_turn_rows(stub)) == 7
        _answer(tui, "n", DEFER)
        tui.wait_until(lambda s: has_row(s, "Deferral acknowledged.") and _ready(s),
                       "the deferred turn's reply and Ready", timeout=30)
        turns_seen = _assert_wire(stub, persona, [(1, 0), (2, 1), (3, 0), (4, 1), (5, 0), (6, 1), (7, 0), (8, 1)])
        assert turns_seen[7]["last_user"] == DENIED, turns_seen
        _assert_results(turns_seen[7], _result("toolu_defer", DENIED, True))
        tui.wait_until(lambda s: _failed_row(s, DEFER, DENIED), "the denied row in the Stage", timeout=15)
        assert not (ws / "defer-marker").exists()
        assert [r["last_user"] for r in turns_seen[::2]] == [
            "decision allow prompt", "decision deny prompt", "decision feedback prompt", "decision defer prompt",
        ], turns_seen


# ── 2. Two real in-flight requests from two tabs: count evolution and FIFO ────

FIRST = "echo first-out; : > first-marker"
SECOND = "echo second-out; : > second-marker"


def test_scene_permission_queue_drains_distinct_requests(tmp_path, monkeypatch):
    turns = [
        ("queue first prompt", "tool_use", _bash("toolu_queue_first", FIRST)),
        ("queue second prompt", "tool_use", _bash("toolu_queue_second", SECOND)),
        ("first-out", "end_turn", _text("First acknowledged.")),
        (DENIED, "end_turn", _text("Second acknowledged.")),
    ]
    with _world(tmp_path, monkeypatch, "queue", turns) as (tui, stub, ws, persona):
        # Tab 2 raises request one (a real Bash call from its own live turn); Esc parks it.
        tui.send(CTRL_T)
        tui.wait_until(lambda s: len(_tab_labels(s)) == 2 and _tab_labels(s)[1] == "[Tab 2]"
                       and has_row(s, "Welcome to Rustain"), "two tabs with an empty tab two", timeout=15)
        if tui._screen.cursor.hidden:
            _to_input(tui)
        _submit(tui, "queue first prompt")
        screen = _open_permission(tui, FIRST)
        assert _PENDING.findall(screen) == ["1"], screen
        _park(tui, 1)

        # Tab 1 raises request two while the first turn is still live and waiting for its decision.
        _to_chat(tui)
        tui.send("1")
        tui.wait_until(lambda s: len(_tab_labels(s)) == 2 and has_row(s, "Welcome to Rustain")
                       and "queue first prompt" not in "\n".join(_stage_rows(s)),
                       "tab one selected, without tab two's prompt", timeout=10)
        _to_input(tui)
        _submit(tui, "queue second prompt")
        screen = tui.wait_until(lambda s: _chip(s) == 2 and not _any_frame(s),
                                "two distinct requests counted by the chip", timeout=30)
        # Two real in-flight requests: both provider turns issued, neither tool run, neither answered.
        screen = _hold(tui, lambda s: _chip(s) == 2 and not _any_frame(s)
                       and not (ws / "first-marker").exists() and not (ws / "second-marker").exists(),
                       "both requests stay pending: two chips, no run")
        _assert_wire(stub, persona, [(1, 0), (2, 0)])
        assert [r["last_user"] for r in _turn_rows(stub)] == ["queue first prompt", "queue second prompt"]

        # FIFO: the list shows both requests oldest first (the parked one deferred). The default
        # selection is read, not assumed; an explicit move selects the oldest, and Enter opens it.
        screen = _open_permission(tui, FIRST, pending=2, queue=[True, False], want=0)
        _full_rail(_permission_frame(screen, FIRST, pending=2))
        assert f"│ command: {SECOND}" not in _permission_frame(screen, FIRST, pending=2)

        # Allow the oldest: only it runs; its own continuation reaches the model; the count drops.
        _answer(tui, "y", FIRST, pending=2)
        tui.wait_until(lambda s: (ws / "first-marker").exists(), "request one to run", timeout=30)
        tui.wait_until(lambda s: len(_turn_rows(stub)) == 3, "request one's continuation", timeout=30)
        assert not (ws / "second-marker").exists()
        screen = _open_permission(tui, SECOND, queue=[False])
        assert _permission_frame(screen, SECOND, pending=1), screen
        assert len(_turn_rows(stub)) == 3
        _full_rail(_permission_frame(screen, SECOND, pending=1))

        # Deny the second: a distinct decision for a distinct request, its own error result.
        _answer(tui, "n", SECOND, pending=1)
        tui.wait_until(lambda s: len(_turn_rows(stub)) == 4, "request two's continuation", timeout=30)
        tui.wait_until(lambda s: _chip(s) is None and not _any_frame(s) and "Needs you" not in s,
                       "the queue drained", timeout=30)
        turns_seen = _assert_wire(stub, persona, [(1, 0), (2, 0), (3, 1), (4, 1)])
        assert "first-out" in turns_seen[2]["last_user"] and "second-out" not in turns_seen[2]["last_user"]
        assert turns_seen[3]["last_user"] == DENIED, turns_seen
        _assert_results(turns_seen[2], _result("toolu_queue_first", "first-out\n", False))
        _assert_results(turns_seen[3], _result("toolu_queue_second", DENIED, True))
        # Tab one is active and Ready: its failed row and the actual error text, outside toast/status.
        screen = tui.wait_until(lambda s: _failed_row(s, SECOND, DENIED), "the denied row in tab one's Stage",
                                timeout=15)
        assert (ws / "first-marker").exists() and not (ws / "second-marker").exists()

        # Each answer returned to its own tab's turn (tab 2 = request one, tab 1 = request two).
        tui.wait_until(lambda s: _ready(s), "Ready after the drain", timeout=30)
        _to_chat(tui)
        tui.send("2")
        tui.wait_until(lambda s: "First acknowledged." in _stage_rows(s) and "Second acknowledged." not in _stage_rows(s)
                       and "queue first prompt" in _stage_rows(s), "tab two's own reply", timeout=15)
        tui.send("1")
        tui.wait_until(lambda s: "Second acknowledged." in _stage_rows(s) and "First acknowledged." not in _stage_rows(s)
                       and "queue second prompt" in _stage_rows(s), "tab one's own reply", timeout=15)


# ── 3. One response with several Bash calls: the real scheduler prompts one at a time ──

BATCH_A = "echo batch-a-out; : > batch-a-marker"
BATCH_B = "echo batch-b-out; : > batch-b-marker"
BATCH_C = "echo batch-c-out; : > batch-c-marker"


def test_scene_permission_batch_of_bash_calls_prompts_one_at_a_time(tmp_path, monkeypatch):
    turns = [
        ("batch prompt", "tool_use", _bash("toolu_batch_a", BATCH_A) + _bash("toolu_batch_b", BATCH_B)
         + _bash("toolu_batch_c", BATCH_C)),
        ("batch-c-out", "end_turn", _text("Batch acknowledged.")),
    ]
    pending_seen, chips_seen = set(), set()

    def watch(predicate):
        def watched(screen):
            pending_seen.update(int(n) for n in _PENDING.findall(screen))
            if _chip(screen) is not None:
                chips_seen.add(_chip(screen))
            return predicate(screen)
        return watched

    with _world(tmp_path, monkeypatch, "batch", turns) as (tui, stub, ws, persona):
        _submit(tui, "batch prompt")
        screen = _open_permission(tui, BATCH_A, observe=watch(bool))
        _full_rail(_permission_frame(screen, BATCH_A))
        # One provider response carried three Bash calls; only the first is asked about.
        assert [r["turn"] for r in _turn_rows(stub)] == [1]
        assert not any((ws / f"batch-{x}-marker").exists() for x in "abc")

        _answer(tui, "y", BATCH_A)
        tui.wait_until(watch(lambda s: (ws / "batch-a-marker").exists()), "the first call to run", timeout=30)
        screen = _open_permission(tui, BATCH_B, observe=watch(bool))
        assert _permission_frame(screen, BATCH_B, pending=1), screen
        assert not (ws / "batch-b-marker").exists() and not (ws / "batch-c-marker").exists()
        assert len(_turn_rows(stub)) == 1

        _answer(tui, "n", BATCH_B)
        screen = _open_permission(tui, BATCH_C, observe=watch(bool))
        assert _permission_frame(screen, BATCH_C, pending=1), screen
        assert not (ws / "batch-b-marker").exists() and not (ws / "batch-c-marker").exists()
        assert len(_turn_rows(stub)) == 1

        _answer(tui, "y", BATCH_C)
        tui.wait_until(watch(lambda s: has_row(s, "Batch acknowledged.") and _ready(s)),
                       "the batch's reply and Ready", timeout=30)
        turns_seen = _assert_wire(stub, persona, [(1, 0), (2, 3)])
        joined = turns_seen[1]["last_user"]
        assert "batch-a-out" in joined and DENIED in joined and "batch-c-out" in joined, turns_seen
        assert joined.index("batch-a-out") < joined.index(DENIED) < joined.index("batch-c-out"), joined
        _assert_results(turns_seen[1],
                        _result("toolu_batch_a", "batch-a-out\n", False),
                        _result("toolu_batch_b", DENIED, True),
                        _result("toolu_batch_c", "batch-c-out\n", False))
        screen = tui.get_screen_text()
        assert _failed_row(screen, BATCH_B, DENIED), screen
        assert (ws / "batch-a-marker").exists() and (ws / "batch-c-marker").exists()
        assert not (ws / "batch-b-marker").exists()
        # The scheduler never held two requests at once: every painted count was exactly one.
        assert pending_seen == {1} and chips_seen <= {1}, (pending_seen, chips_seen)
