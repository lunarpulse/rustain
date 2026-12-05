"""Exercise tab cancellation and independent sibling turns in the native TUI."""

import json
import os
import re
import shlex
from contextlib import contextmanager
from pathlib import Path

import harness
from fixtures.scene_provider import SceneStub
from harness import RustainTUI
from keys import BACKSPACE, CTRL_P, CTRL_T, ENTER, ESC


class TestTabCancellationLifecycleNoApi:
    """Tab lifecycle stability with CancellationToken integration.
    These tests do NOT send messages to the AI, so they run without an API key.
    """

    def test_create_and_close_multiple_tabs_stays_responsive(self, tui: RustainTUI):
        """AC4: Create four tabs, close them down to one, refuse the last close, stay responsive.

        Each tab carries a turn_cancel child token. Closing a tab cancels it.
        Closing the active tab removes exactly that tab and keeps its siblings;
        closing the last tab is refused with an Info notice; a unique token typed
        into the composer at the end proves the event loop still takes input.
        """
        for n in (2, 3, 4):
            tui.new_tab()
            assert tui.wait_for_screen(f"Tab {n}", timeout=3.0), tui.get_screen_text()
        assert "Tab 1" in tui.get_screen_text()

        # Close the active (highest) tab each time: it goes, its siblings stay.
        tui.chat_mode()
        tui.close_tab()
        tui.wait_until(lambda s: "Tab 4" not in s and "Tab 3" in s and "Tab 2" in s,
                       "Tab 4 closed with Tab 3 and Tab 2 kept")
        tui.chat_mode()
        tui.close_tab()
        tui.wait_until(lambda s: "Tab 3" not in s and "Tab 2" in s and "Tab 1" in s,
                       "Tab 3 closed with Tab 2 and Tab 1 kept")
        tui.chat_mode()
        tui.close_tab()
        # One tab left: the tab bar is gone with its labels and the welcome screen shows.
        tui.wait_until(lambda s: "Tab 2" not in s and "Welcome to Rustain" in s,
                       "Tab 2 closed, one tab and the welcome screen left")

        # The last tab cannot be closed: an Info notice says so.
        tui.chat_mode()
        mark = tui.notification_mark()
        tui.close_tab()
        tui.wait_for_notification("Only one tab open", mark, "Info")

        # The event loop is alive and takes input.
        tui.input_mode()
        tui.send("zq9")
        assert tui.wait_for_screen("zq9", timeout=3.0), tui.get_screen_text()
        tui.send_keys(BACKSPACE, BACKSPACE, BACKSPACE, delay=0.05)
        assert tui.child.isalive(), "TUI process is dead"


# ── Native proof: tab cancellation versus tab switching, real Bash ───────────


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
    """Test-owned FIFO gate and markers for one leg's real Bash tool call.

    The fixture holds the FIFO O_RDWR until the context ends. The Bash command
    opens its own read descriptor, publishes its shell PID (`$$`, emitted by the
    real Bash built-in), then blocks on a valid `go` token. Closing the fixture
    descriptor leaves a held child at EOF, so it exits instead of lingering; no
    signal is ever sent to any process.
    """

    def __init__(self, root: Path, tail: str):
        root.mkdir()
        self.fifo, self.started, self.completed = root / "gate", root / "started", root / "completed"
        self.tail = tail
        self.pid = None
        self._fd = None
        os.mkfifo(self.fifo)
        # O_RDWR on a FIFO does not block and keeps the write side ours for release.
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


@contextmanager
def _native_leg(tmp_path, monkeypatch, name, tail, turns, needles=None):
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
        gate = _Gate(workspace / "gate", tail)
        persona = f"scene-{name}"
        scene = root / "scene.json"
        doc = {"scene": name, "personas": {persona: {"turns": [
            {"expect": expect, "stop_reason": stop, "content": content,
             "usage": {"input_tokens": 5, "output_tokens": 3}}
            for expect, stop, content in turns(gate)
        ]}}}
        if needles:
            doc["request_observations"] = {"needles": needles}
        scene.write_text(json.dumps(doc), encoding="utf-8")
        with SceneStub(scene, root / "requests.jsonl") as stub:
            env = {**stub.env(persona, home), "PATH": os.environ.get("PATH", "/usr/bin:/bin")}
            with RustainTUI(
                build=False, workspace=workspace, allowed_tools=["Bash"], env_overrides=env,
            ) as tui:
                assert tui._child.getwinsize() == (24, 80)
                yield tui, stub, gate, persona
    finally:
        if gate is not None:
            gate.close()


def _text(text):
    return [{"type": "text", "text": text}]


def _bash_call(gate):
    return [{"type": "tool_use", "name": "Bash", "input": {"command": gate.command}}]


def _turn_rows(stub):
    return [row for row in stub.rows() if "turn" in row]


def _ready(screen):
    return "Ready" in harness.status_row(screen)


def _tab_bar(screen):
    """Bracketed tab entries on the first screen row (the bar paints only with 2+ tabs)."""
    return re.findall(r"\[[^\]]+\]", screen.split("\n")[0])


def _chat_focus(tui):
    tui.send(ESC)
    tui.wait_until(lambda screen: tui._screen.cursor.hidden, "Chat focus (cursor hidden)", timeout=10)


def _close_tab_via_palette(tui):
    """Product palette `close tab` action, every key gated on the echoed screen state."""
    tui.send(CTRL_P)
    tui.wait_until(lambda s: "Command Palette" in s, "the command palette", timeout=10)
    query = "close tab"
    for end in range(1, len(query) + 1):
        tui.send(query[end - 1])
        tui.wait_until(
            lambda s, prefix="> " + query[:end]: any(prefix in row for row in s.split("\n")),
            f"palette query {query[:end]!r}", timeout=10,
        )
    tui.send(ENTER)


def _send_and_wait_started(tui, gate, message):
    """Submit the Bash prompt and wait, structurally, for the real shell to be blocked."""
    tui.send_message(message)
    tui.wait_until(lambda screen: gate.read_pid() is not None, "the Bash shell's started marker", timeout=30)
    pid = gate.pid
    assert _alive(pid), pid
    assert not gate.completed.exists()
    screen = tui.get_screen_text()
    assert not _ready(screen), screen
    return pid


def _assert_cancelled_before_release(tui, gate, pid):
    """The tool process is reaped on the product trigger while the gate is still closed."""
    tui.wait_until(lambda screen: not _alive(pid), "the cancelled Bash shell to be reaped", timeout=30)
    assert not gate.completed.exists()
    gate.release()
    assert not gate.completed.exists()


def _assert_wire(turns, persona):
    assert all(r["path"] == "/v1/messages" and r["persona"] == persona and r["stream"] is True
               and r["desync"] is False for r in turns), turns


def test_scene_tab_cancellation_stops_live_tool_and_preserves_siblings(tmp_path, monkeypatch):
    # ── Leg 1: Close Tab cancels the live tool of tab 2; sibling tab 1 survives ──
    def close_turns(gate):
        return [
            ("tab1 hello", "end_turn", _text("tab1 reply")),
            ("tab2 run gate", "tool_use", _bash_call(gate)),
            ("tab1 again", "end_turn", _text("tab1 sibling done")),
        ]

    with _native_leg(tmp_path, monkeypatch, "close", "CLOSE-TAIL", close_turns) as (tui, stub, gate, persona):
        tui.send_message("tab1 hello")
        tui.wait_until(lambda s: "tab1 reply" in s and _ready(s), "tab 1's scripted reply", timeout=30)
        tui.send(CTRL_T)
        tui.wait_until(lambda s: len(_tab_bar(s)) == 2, "a two-tab bar", timeout=10)

        pid = _send_and_wait_started(tui, gate, "tab2 run gate")
        assert [r["turn"] for r in _turn_rows(stub)] == [1, 2]

        _chat_focus(tui)
        _close_tab_via_palette(tui)
        # Before any next key: single tab (no bar) and tab 1's exact transcript selected.
        tui.wait_until(
            lambda s: not _tab_bar(s) and "tab1 hello" in s and "tab1 reply" in s
            and "tab2 run gate" not in s and "Welcome to Rustain" not in s and _ready(s),
            "tab 2 closed with sibling tab 1 selected alone", timeout=30,
        )
        _assert_cancelled_before_release(tui, gate, pid)

        tui.send_message("tab1 again")
        tui.wait_until(lambda s: "tab1 sibling done" in s and _ready(s), "sibling tab 1's loopback turn", timeout=30)

        assert not gate.completed.exists()
        assert not _alive(pid)
        turns = _turn_rows(stub)
        assert [(r["turn"], r["last_user"], r["tool_results"]) for r in turns] == [
            (1, "tab1 hello", 0), (2, "tab2 run gate", 0), (3, "tab1 again", 0),
        ], turns
        _assert_wire(turns, persona)

    # ── Leg 2: Ctrl+T (NewTab) cancels the running origin tab by design ──
    def new_turns(gate):
        return [
            ("origin run gate", "tool_use", _bash_call(gate)),
            ("new tab hello", "end_turn", _text("new tab reply")),
        ]

    with _native_leg(tmp_path, monkeypatch, "newtab", "NEWTAB-TAIL", new_turns,
                     needles={"origin": "origin run gate"}) as (tui, stub, gate, persona):
        pid = _send_and_wait_started(tui, gate, "origin run gate")
        assert [r["turn"] for r in _turn_rows(stub)] == [1]

        tui.send(CTRL_T)  # the donor path: new tab while Bash runs on tab 1
        tui.wait_until(
            lambda s: len(_tab_bar(s)) == 2 and "Welcome to Rustain" in s and "origin run gate" not in s,
            "a fresh empty tab 2 with the Welcome screen", timeout=10,
        )
        _assert_cancelled_before_release(tui, gate, pid)

        tui.send_message("new tab hello")
        tui.wait_until(lambda s: "new tab reply" in s and _ready(s), "the new tab's loopback turn", timeout=30)

        assert not gate.completed.exists()
        assert not _alive(pid)
        turns = _turn_rows(stub)
        assert [(r["turn"], r["last_user"], r["tool_results"]) for r in turns] == [
            (1, "origin run gate", 0), (2, "new tab hello", 0),
        ], turns
        _assert_wire(turns, persona)
        # The wire request of the new tab never carries the cancelled origin prompt.
        assert turns[0]["request_observations"]["needle_present"] == {"origin": True}, turns
        assert turns[1]["request_observations"]["needle_present"] == {"origin": False}, turns

    # ── Leg 3: switching tabs (not Close/New) preserves the in-flight Bash ──
    def switch_turns(gate):
        return [
            ("tab1 hello", "end_turn", _text("tab1 reply")),
            ("origin run gate", "tool_use", _bash_call(gate)),
            ("tab2 sibling hello", "end_turn", _text("tab2 sibling reply")),
            ("ORIGIN-TAIL", "end_turn", _text("origin continuation done")),
        ]

    with _native_leg(tmp_path, monkeypatch, "switch", "ORIGIN-TAIL", switch_turns) as (tui, stub, gate, persona):
        tui.send_message("tab1 hello")
        tui.wait_until(lambda s: "tab1 reply" in s and _ready(s), "tab 1's seed reply", timeout=30)
        tui.send(CTRL_T)
        tui.wait_until(lambda s: len(_tab_bar(s)) == 2 and "Welcome to Rustain" in s, "fresh tab 2", timeout=10)
        _chat_focus(tui)
        tui.send("1")
        tui.wait_until(lambda s: "tab1 reply" in s and "Welcome to Rustain" not in s, "tab 1 selected", timeout=10)
        tui.send("i")

        pid = _send_and_wait_started(tui, gate, "origin run gate")
        assert [r["turn"] for r in _turn_rows(stub)] == [1, 2]

        # Switch away (not cancel) to tab 2 and complete a distinct sibling turn there
        # while the origin Bash is still blocked.
        _chat_focus(tui)
        tui.send("2")
        tui.wait_until(lambda s: "Welcome to Rustain" in s, "fresh tab 2 selected", timeout=10)
        tui.send("i")
        tui.send_message("tab2 sibling hello")
        tui.wait_until(lambda s: "tab2 sibling reply" in s and _ready(s), "tab 2's sibling turn", timeout=30)
        assert _alive(pid)
        assert not gate.completed.exists()
        turns = _turn_rows(stub)
        assert [(r["turn"], r["last_user"], r["tool_results"]) for r in turns] == [
            (1, "tab1 hello", 0), (2, "origin run gate", 0), (3, "tab2 sibling hello", 0),
        ], turns

        # Switch back: tab 1 is still mid-tool; only the gate release lets it finish.
        _chat_focus(tui)
        tui.send("1")
        tui.wait_until(lambda s: "origin run gate" in s and "tab2 sibling reply" not in s,
                       "tab 1 re-selected", timeout=10)
        assert _alive(pid)
        assert not gate.completed.exists()
        assert len(_turn_rows(stub)) == 3

        gate.release()
        tui.wait_until(lambda s: gate.completed.exists(), "the released Bash to complete", timeout=30)
        tui.wait_until(lambda s: "origin continuation done" in s and _ready(s),
                       "the provider continuation of the surviving tool", timeout=30)
        tui.wait_until(lambda s: not _alive(pid), "the completed shell to be reaped", timeout=30)

        turns = _turn_rows(stub)
        assert [(r["turn"], r["tool_results"]) for r in turns] == [(1, 0), (2, 0), (3, 0), (4, 1)], turns
        assert [r["last_user"] for r in turns[:3]] == ["tab1 hello", "origin run gate", "tab2 sibling hello"], turns
        assert "ORIGIN-TAIL" in turns[3]["last_user"], turns
        _assert_wire(turns, persona)
