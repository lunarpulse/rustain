"""TUI-6: native witnesses for permission grants that outlive one decision.

The real pinned default `rustain` binary runs at 80x24 behind a loopback `SceneStub` with a
scratch HOME and workspace and no `.env`. Evidence is the painted sheet, the keys pressed, files
the tool wrote, the authoritative TOML, and the ordered requests the binary made (including each
tool result's id, error flag and exact content hash). Scene prose is not evidence.

Prompt-free claims hold on every drawn run of a stateful terminal decoder (`_WatchScreen`), so a
sheet painted and erased inside one PTY read still counts, while a Bash call is held mid-dispatch
on a FIFO. The same decoder, armed in observe-only mode, must see the sheet when a different tool
asks in the same process: a fallback-to-prompt cannot pass and the detector is shown to work.

Donors covered: 5_0b `test_session_allow_auto_approves_next_call`, `test_mode_switch_preserves_session_allow`;
6_0c `test_session_allow_auto_approves_subsequent_same_tool`, `test_session_allow_survives_mode_switch`,
`test_always_allow_persists_to_toml`, `test_always_allow_then_restart_fast_paths`,
`test_permission_rules_toml_seeds_session`.
"""

from __future__ import annotations

import hashlib
import json
import os
import time
from contextlib import ExitStack, contextmanager

import pytest

import harness
from decision_frame_helpers import decision_frame
from fixtures.scene_provider import SceneStub
from keys import CTRL_P, ENTER
from test_story_21_1_notification_lifecycle import _NativeTUI, _cue
from test_story_21_6_decision_queue import PERMISSION_RAIL, _b_send, _b_stable, _b_wait, permission_frame
from test_story_4_4_tabs import _on_input

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover - Python < 3.11
    import tomli as tomllib


PROMPT_TEXT = ("Decision: Permission", "[y] Allow", "Needs you (")
FEEDBACK = "use rg"
KNOWN_BOOT_KINDS = {"health_check", "models_dev", "discovery", "probe", "title"}
HOLD_SECONDS = 1.5
_BaseScreen = harness.TerminalScreen


class _WatchScreen(_BaseScreen):
    """Records prompt text on the row(s) touched by every draw, so paint + erase is not missed."""

    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.watch, self.strict, self.hits = False, False, []

    def draw(self, data):
        super().draw(data)
        if self.watch:
            for y in {max(self.cursor.y - 1, 0), self.cursor.y}:
                row = "".join(self.buffer[y][x].data for x in range(self.columns))
                self.hits.extend(text for text in PROMPT_TEXT if text in row)


# ── World, scene and process plumbing ───────────────────────────────────────────────


@pytest.fixture
def hermetic(tmp_path, monkeypatch):
    """80x24, no checkout `.env`, no ambient provider or credential environment."""
    monkeypatch.setattr(harness, "TERM_ROWS", 24)
    monkeypatch.setattr(harness, "TERM_COLS", 80)
    monkeypatch.setattr(harness, "ENV_FILE", tmp_path / "no-dotenv")
    monkeypatch.setattr(harness, "TerminalScreen", _WatchScreen)
    monkeypatch.setattr(harness, "_load_env", lambda: {
        "TERM": "xterm-256color", "PATH": "/usr/local/bin:/usr/bin:/bin"})
    return tmp_path


def _turn(expect, stop, content, out=5):
    return {"expect": expect, "stop_reason": stop, "content": content,
            "usage": {"input_tokens": 10, "output_tokens": out}}


def _bash(expect, command, tid):
    return _turn(expect, "tool_use", [{"type": "tool_use", "id": tid, "name": "Bash",
                                       "input": {"command": command}}], 10)


def _write_tool(expect, path, content, tid):
    return _turn(expect, "tool_use", [{"type": "tool_use", "id": tid, "name": "Write",
                                       "input": {"file_path": path, "content": content}}], 10)


def _text(expect, reply):
    return _turn(expect, "end_turn", [{"type": "text", "text": reply}])


def _scene(path, name, personas):
    path.write_text(json.dumps({
        "scene": name, "request_observations": {"needles": {}, "tool_results": True},
        "personas": {key: {"turns": turns} for key, turns in personas.items()}}), encoding="utf-8")
    return path


def _world(root, name, config="[permissions]\nalways_tools = []\n", rules=""):
    """A scratch HOME and workspace with a gate FIFO; no checkout state is reachable."""
    home, ws = root / name / "home", root / name / "ws"
    home.mkdir(parents=True)
    (ws / ".rustain").mkdir(parents=True)
    (ws / ".rustain" / "config.toml").write_text(config)
    (ws / ".rustain" / "permissions.toml").write_text(rules)
    os.mkfifo(ws / "g")
    return home, ws


def _env(stub, persona, home):
    return {**stub.env(persona, home),
            "XDG_CONFIG_HOME": str(home / "config"), "XDG_DATA_HOME": str(home / "data")}


def _launch(stack, ws, env, evidence, name):
    tui = _NativeTUI(fresh=True, build=False, workspace=ws, allowed_tools=[], env_overrides=env)
    tui.screens = stack.enter_context((evidence / f"{name}.frames.jsonl").open("w"))
    stack.callback(tui.stop)  # registered before start(): a failed boot is still reaped
    tui.start()
    assert tui.child.getwinsize() == (24, 80)
    return tui


@contextmanager
def _watch(tui, strict):
    """Arm the decoder. Strict: any prompt text fails the waits inside and the exit."""
    screen = tui._screen
    screen.hits, screen.watch, screen.strict = [], True, strict
    try:
        yield screen
    finally:
        screen.watch, screen.strict = False, False
    if strict:
        assert not screen.hits, f"prompt text was drawn inside a prompt-free window: {screen.hits}"


def _wait(tui, predicate, label):
    def check(screen):
        assert not (tui._screen.strict and tui._screen.hits), \
            f"{label}: prompt drawn in a prompt-free window {tui._screen.hits}:\n{screen}"
        return predicate(screen)
    return _b_wait(tui, check, label)


def _quiet(screen):
    return ("Decision:" not in screen and "[y] Allow" not in screen and _cue(screen) is None
            and "┌ Needs you " not in screen)


def _hold(tui, label):
    """A bounded observation window over live frames, paced by the PTY read itself."""
    end = time.monotonic() + HOLD_SECONDS
    while time.monotonic() < end:
        _wait(tui, _quiet, label)


def _idle_with(tui, reply, label):
    return _wait(tui, lambda s: "Ready" in harness.status_row(s) and _quiet(s)
                 and any(reply in row for row in s.splitlines()), label)


def _settled_after_decision(tui, reply, label):
    """The approved first call: no strict window while its own sheet closes; wait for the reply,
    Ready and a quiet frame that then stays unchanged, so later strict windows start clean."""
    _idle_with(tui, reply, label)
    return _b_stable(tui, lambda s: "Ready" in harness.status_row(s) and _quiet(s), f"{label}: stable")


def _send_user(tui, text):
    _on_input(tui)
    _b_send(tui, f"\x1b[200~{text}\x1b[201~\r")


def _turns(stub, persona):
    return [row for row in stub.rows() if "turn" in row and row.get("persona") == persona]


def _sha(text):
    return hashlib.sha256(text.encode()).hexdigest()


def _ok(tid, output):
    """A successful Bash result: the binary sends each stdout line with its newline."""
    return (tid, False, _sha(output + "\n"))


def _assert_wire(stub, persona, expected):
    """Ordered requests: needle in the last user text, plus each tool result's id/flag/content."""
    rows = _turns(stub, persona)
    assert [row["turn"] for row in rows] == list(range(1, len(expected) + 1)), rows
    for row, (needle, results) in zip(rows, expected):
        assert needle in row["last_user"] and row["tool_results"] == len(results), (needle, row)
        assert row["desync"] is False and row["stream"] is True and row["path"] == "/v1/messages", row
        seen = [(r["tool_use_id"], r["is_error"], r["content_sha256"])
                for r in row["request_observations"]["tool_results"]]
        assert len(seen) == len(results), row
        for (tid, flag, digest), (want_id, want_flag, want_digest) in zip(seen, results):
            assert (tid, flag) == (want_id, want_flag), (row, results)
            assert want_digest is None or digest == want_digest, (row, results)
    assert not any(row.get("desync") for row in stub.rows()), stub.rows()
    assert all(row.get("kind") in KNOWN_BOOT_KINDS for row in stub.rows() if "turn" not in row), stub.rows()


def _assert_held(stub, persona, ws, target, user):
    """The sheet is real and the effect is held: no file yet, only the initial request."""
    rows = _turns(stub, persona)
    assert not (ws / target).exists(), f"{target} exists before the decision"
    assert len(rows) == 1 and rows[0]["tool_results"] == 0 and user in rows[0]["last_user"], rows


def _gated_call(tui, stub, persona, ws, gate, user, marker, command, output, reply):
    """A Bash call held mid-dispatch: running on disk, unfinished on the wire, never prompted."""
    base = len(_turns(stub, persona))
    with _watch(tui, strict=True):
        _send_user(tui, user)
        _wait(tui, lambda s: (ws / marker).exists(), f"{marker}: the gated Bash is executing")
        _hold(tui, f"{command!r} held mid-dispatch")
        held = _turns(stub, persona)
        assert len(held) == base + 1 and held[-1]["tool_results"] == 0 and user in held[-1]["last_user"], held
        os.write(gate, b"go\n")
        screen = _idle_with(tui, reply, f"{command!r} completed and the turn is Ready")
    assert any(("✓ Bash " + command) in row for row in screen.splitlines()), screen
    done = _turns(stub, persona)
    assert len(done) == base + 2 and done[-1]["tool_results"] == 1 and output in done[-1]["last_user"], done


def _prompted(tui, command):
    """The actual Bash sheet: exact command row, whole rail, stable past its inert window."""
    _b_wait(tui, lambda s: permission_frame(s, command), f"Bash permission sheet for {command!r}")
    _b_stable(tui, lambda s: permission_frame(s, command), f"Bash sheet for {command!r} beyond inert window")


def _write_sheet(screen):
    rows = decision_frame(screen, "Permission", PERMISSION_RAIL, crumb_title="Permission Write")
    return rows is not None and rows[0] == "Needs you › Permission Write | 1 pending"


def _ask_control(tui, stub, persona, ws, user, target, reply):
    """A tool with no grant still asks in this very process; the decoder must see its sheet."""
    base = len(_turns(stub, persona))
    with _watch(tui, strict=False) as screen:
        _send_user(tui, user)
        _b_wait(tui, _write_sheet, "the Write permission sheet (the prompt detector is live)")
        _b_stable(tui, _write_sheet, "the Write sheet beyond its inert window")
        assert "Decision: Permission" in screen.hits, "the decoder missed a sheet it was shown"
    assert not (ws / target).exists()
    _b_send(tui, "f")
    _b_wait(tui, lambda s: "Feedback:" in s and "[Enter] Send" in s and "[Esc] Back" in s, "feedback field")
    _b_send(tui, FEEDBACK)
    _b_wait(tui, lambda s: f"Feedback: {FEEDBACK}" in s, "feedback typed")
    _b_send(tui, "\r")
    _b_wait(tui, lambda s: any(f'Tool denied. User feedback: "{FEEDBACK}"' in row
                               for row in s.splitlines()), "denial in the transcript")
    _idle_with(tui, reply, "the denied control turn is Ready")
    assert not (ws / target).exists(), "a denied Write must not touch the disk"
    done = _turns(stub, persona)
    assert len(done) == base + 2 and done[-1]["tool_results"] == 1 and FEEDBACK in done[-1]["last_user"], done


def _switch_mode(tui, mode, segment):
    _on_input(tui)
    tui.send(CTRL_P)
    tui.wait_until(lambda s: "Command Palette" in s, "the command palette", timeout=10)
    for char in f"mode: {mode}":
        tui.send(char)
    tui.wait_until(lambda s: f"mode: {mode}" in s, f"the 'mode: {mode}' query", timeout=10)
    tui.send(ENTER)
    tui.wait_until(lambda s: "Command Palette" not in s and harness.mode_segment(s) == segment,
                   f"the {segment} status segment", timeout=15)


def _toml(path):
    # A grant is persisted in the operator config directory a spawned child was given (a
    # private copy of `<ws>/.rustain`), so read the file there once a child has started.
    if path.name in ("config.toml", "permissions.toml"):
        path = harness.operator_config_current(path.parent) / path.name
    return tomllib.loads(path.read_text())


# ── Session grant survives a real Plan -> Normal round trip ────────────────────────

SESSION_ONE = "echo session-one-output > one.out; cat one.out"
SESSION_TWO = "echo session-two-output; touch two.run; read x < g"
SESSION_THREE = "echo session-three-output; touch three.run; read x < g"


def test_scene_session_allow_survives_plan_round_trip(hermetic):
    persona = "session-grants"
    evidence = hermetic / "evidence"
    evidence.mkdir()
    home, ws = _world(hermetic, "session")
    config, rules = ws / ".rustain" / "config.toml", ws / ".rustain" / "permissions.toml"
    config_before, rules_before = config.read_text(), rules.read_text()
    scene = _scene(hermetic / "session-scene.json", "tui6-session-grants", {persona: [
        _bash("run session grant one", SESSION_ONE, "toolu_sess_1"),
        _text("session-one-output", "Session grant one done."),
        _bash("run session grant two", SESSION_TWO, "toolu_sess_2"),
        _text("session-two-output", "Session grant two done."),
        _bash("run session grant three", SESSION_THREE, "toolu_sess_3"),
        _text("session-three-output", "Session grant three done."),
        _write_tool("run session write control", "session-control.txt", "never\n", "toolu_sess_w"),
        _text(FEEDBACK, "Session control denied."),
    ]})

    with ExitStack() as stack:
        gate = os.open(ws / "g", os.O_RDWR | os.O_NONBLOCK)
        stack.callback(os.close, gate)
        stub = stack.enter_context(SceneStub(scene, evidence / "requests.jsonl"))
        tui = _launch(stack, ws, _env(stub, persona, home), evidence, "session")

        # The one real prompt: the effect is held until the real `s` key, then the call runs.
        _send_user(tui, "run session grant one")
        _prompted(tui, SESSION_ONE)
        _assert_held(stub, persona, ws, "one.out", "run session grant one")
        _b_send(tui, "s")
        _b_wait(tui, lambda s: "Decision:" not in s, "the sheet closes after `s`")
        _settled_after_decision(tui, "Session grant one done.", "first call completed and Ready")
        assert (ws / "one.out").read_text() == "session-one-output\n"

        # A second, distinct call: held mid-dispatch with no prompt on any drawn run.
        _gated_call(tui, stub, persona, ws, gate, "run session grant two",
                    "two.run", SESSION_TWO, "session-two-output", "Session grant two done.")

        # A real Normal -> Plan -> Normal round trip, then the same held leg again.
        with _watch(tui, strict=True):
            _switch_mode(tui, "plan", "PLAN")
            _switch_mode(tui, "normal", "Normal")
        _gated_call(tui, stub, persona, ws, gate, "run session grant three",
                    "three.run", SESSION_THREE, "session-three-output", "Session grant three done.")

        # The grant is the Bash tool only: Write still asks and nothing is stored on disk.
        _ask_control(tui, stub, persona, ws, "run session write control",
                     "session-control.txt", "Session control denied.")
        assert (harness.operator_config_current(ws / ".rustain") / "config.toml").read_text() == config_before and (harness.operator_config_current(ws / ".rustain") / "permissions.toml").read_text() == rules_before, \
            "a session grant must not touch the durable config or rules"

    _assert_wire(stub, persona, [
        ("run session grant one", []), ("session-one-output", [_ok("toolu_sess_1", "session-one-output")]),
        ("run session grant two", []), ("session-two-output", [_ok("toolu_sess_2", "session-two-output")]),
        ("run session grant three", []),
        ("session-three-output", [_ok("toolu_sess_3", "session-three-output")]),
        ("run session write control", []), (FEEDBACK, [("toolu_sess_w", True, None)]),
    ])


# ── `a` persists exactly Bash; a new process honors it; seeded rules change startup ──

DURABLE_ONE = "echo durable-one-output > d1.out; cat d1.out"
DURABLE_TWO = "echo durable-two-output; touch d2.run; read x < g"
DURABLE_THREE = "echo durable-three-output; touch d3.run; read x < g"
SEEDED_ONE = "echo seeded-one-output; touch s1.run; read x < g"
SEEDED_TWO = "echo seeded-two-output; touch s2.run; read x < g"
SEEDED_RULES = (
    '[[rules]]\npattern = "Bash:*"\naction = "allow"\nscope = "tool"\n\n'
    '[[rules]]\npattern = "Write:*"\naction = "ask"\nscope = "tool"\n\n'
    '[[rules]]\npattern = "*"\naction = "ask"\nscope = "tool"\n'
)
WRITE_ALLOW_RULES = '[[rules]]\npattern = "Write:*"\naction = "allow"\nscope = "tool"\n'
ALLOWED_BYTES = "seeded allow bytes\n"


def test_scene_durable_permission_grants_restart_and_seed(hermetic):
    durable, seeded, paired = "durable-grants", "seeded-rules", "seeded-write-allow"
    evidence = hermetic / "evidence"
    evidence.mkdir()
    scene = _scene(hermetic / "durable-scene.json", "tui6-durable-grants", {
        durable: [
            _bash("run durable grant one", DURABLE_ONE, "toolu_dur_1"),
            _text("durable-one-output", "Durable grant one done."),
            _bash("run durable grant two", DURABLE_TWO, "toolu_dur_2"),
            _text("durable-two-output", "Durable grant two done."),
            _bash("run durable grant three", DURABLE_THREE, "toolu_dur_3"),
            _text("durable-three-output", "Durable grant three done."),
            _write_tool("run durable write control", "durable-control.txt", "never\n", "toolu_dur_w"),
            _text(FEEDBACK, "Durable control denied."),
        ],
        seeded: [
            _bash("run seeded rule one", SEEDED_ONE, "toolu_seed_1"),
            _text("seeded-one-output", "Seeded rule one done."),
            _bash("run seeded rule two", SEEDED_TWO, "toolu_seed_2"),
            _text("seeded-two-output", "Seeded rule two done."),
            _write_tool("run seeded ask control", "seeded-control.txt", "never\n", "toolu_seed_w"),
            _text(FEEDBACK, "Seeded control denied."),
        ],
        paired: [
            _write_tool("run seeded write allow", "seeded-allowed.txt", ALLOWED_BYTES, "toolu_pair_w"),
            _text("Successfully wrote", "Seeded write allowed."),
        ],
    })

    home, ws = _world(hermetic, "durable")
    seed_home, seed_ws = _world(hermetic, "seeded", rules=SEEDED_RULES)
    pair_home, pair_ws = _world(hermetic, "paired", rules=WRITE_ALLOW_RULES)
    config = ws / ".rustain" / "config.toml"

    with ExitStack() as stack:
        gate = os.open(ws / "g", os.O_RDWR | os.O_NONBLOCK)
        stack.callback(os.close, gate)
        seed_gate = os.open(seed_ws / "g", os.O_RDWR | os.O_NONBLOCK)
        stack.callback(os.close, seed_gate)
        stub = stack.enter_context(SceneStub(scene, evidence / "requests.jsonl"))

        # Process 1: the effect is held until the real `a`, which persists exactly the Bash tool.
        with ExitStack() as first:
            tui = _launch(first, ws, _env(stub, durable, home), evidence, "durable-first")
            first_pid = tui.child.pid
            assert _toml(config)["permissions"] == {"always_tools": []}
            _send_user(tui, "run durable grant one")
            _prompted(tui, DURABLE_ONE)
            _assert_held(stub, durable, ws, "d1.out", "run durable grant one")
            assert _toml(config)["permissions"] == {"always_tools": []}
            _b_send(tui, "a")
            _b_wait(tui, lambda s: "Decision:" not in s, "the sheet closes after `a`")
            _settled_after_decision(tui, "Durable grant one done.", "first call completed and Ready")
            assert (ws / "d1.out").read_text() == "durable-one-output\n"
            _b_wait(tui, lambda s: _toml(config).get("permissions") == {"always_tools": ["Bash"]},
                    "config.toml holds exactly permissions.always_tools == ['Bash']")
            assert (harness.operator_config_current(ws / ".rustain") / "permissions.toml").read_text() == "", \
                "the tool scope must not write a path rule"
        assert not tui.child.isalive(), "process 1 must be gone before the restart"
        assert len(_turns(stub, durable)) == 2

        # Process 2: a brand-new process on the same workspace and HOME; Write was never granted.
        with ExitStack() as second:
            tui = _launch(second, ws, _env(stub, durable, home), evidence, "durable-restart")
            assert tui.child.pid != first_pid
            _gated_call(tui, stub, durable, ws, gate, "run durable grant two",
                        "d2.run", DURABLE_TWO, "durable-two-output", "Durable grant two done.")
            _gated_call(tui, stub, durable, ws, gate, "run durable grant three",
                        "d3.run", DURABLE_THREE, "durable-three-output", "Durable grant three done.")
            _ask_control(tui, stub, durable, ws, "run durable write control",
                         "durable-control.txt", "Durable control denied.")
        assert _toml(config)["permissions"] == {"always_tools": ["Bash"]}
        assert (harness.operator_config_current(ws / ".rustain") / "permissions.toml").read_text() == ""

        # Process 3: seeded Bash allow runs unprompted; the config stores no grant; Write has none.
        with ExitStack() as third:
            assert _toml(seed_ws / ".rustain/config.toml")["permissions"] == {"always_tools": []}
            tui = _launch(third, seed_ws, _env(stub, seeded, seed_home), evidence, "seeded")
            _gated_call(tui, stub, seeded, seed_ws, seed_gate, "run seeded rule one",
                        "s1.run", SEEDED_ONE, "seeded-one-output", "Seeded rule one done.")
            _gated_call(tui, stub, seeded, seed_ws, seed_gate, "run seeded rule two",
                        "s2.run", SEEDED_TWO, "seeded-two-output", "Seeded rule two done.")
            _ask_control(tui, stub, seeded, seed_ws, "run seeded ask control",
                         "seeded-control.txt", "Seeded control denied.")
        assert _toml(seed_ws / ".rustain/config.toml")["permissions"] == {"always_tools": []}, \
            "a seeded rule must not be copied into the durable config"
        assert (harness.operator_config_current(seed_ws / ".rustain") / "permissions.toml").read_text() == SEEDED_RULES

        # Pair: the identical Write call under a seeded Write allow rule runs with no prompt, so
        # the startup rules (not the harness) decide Write behavior.
        with ExitStack() as fourth:
            tui = _launch(fourth, pair_ws, _env(stub, paired, pair_home), evidence, "paired")
            with _watch(tui, strict=True):
                _send_user(tui, "run seeded write allow")
                _idle_with(tui, "Seeded write allowed.", "the seeded Write ran unprompted and the turn is Ready")
            assert (pair_ws / "seeded-allowed.txt").read_text() == ALLOWED_BYTES

    _assert_wire(stub, durable, [
        ("run durable grant one", []), ("durable-one-output", [_ok("toolu_dur_1", "durable-one-output")]),
        ("run durable grant two", []), ("durable-two-output", [_ok("toolu_dur_2", "durable-two-output")]),
        ("run durable grant three", []),
        ("durable-three-output", [_ok("toolu_dur_3", "durable-three-output")]),
        ("run durable write control", []), (FEEDBACK, [("toolu_dur_w", True, None)]),
    ])
    _assert_wire(stub, seeded, [
        ("run seeded rule one", []), ("seeded-one-output", [_ok("toolu_seed_1", "seeded-one-output")]),
        ("run seeded rule two", []), ("seeded-two-output", [_ok("toolu_seed_2", "seeded-two-output")]),
        ("run seeded ask control", []), (FEEDBACK, [("toolu_seed_w", True, None)]),
    ])
    _assert_wire(stub, paired, [
        ("run seeded write allow", []), ("Successfully wrote", [("toolu_pair_w", False, None)]),
    ])
