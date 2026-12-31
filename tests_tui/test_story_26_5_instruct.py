"""Story 26.5 (protocol 30), the local half of AC5/AC6: instruct a child of the daemon from an
attached terminal, through the real front doors at 80x24.

A real ``rustain daemon start --foreground`` whose registry holds one running child (the
test-instrumentation seam ``RUSTAIN_TEST_ARM_ROSTER_CHILD``: a real owned node whose mailbox the
daemon serves, appending every instruction it receives to a file: the child seeing it), and real
``rustain daemon attach`` terminals in PTYs. Nothing is injected into any TuiState.

What is witnessed:

* ``Enter`` on the child's row of the attached Agents tab opens the same agent page the
  standalone terminal has, with the same ``e`` Engage editor; typing an instruction and
  ``Ctrl+X Enter`` delivers it to that child in the daemon (the file), twice in a row (the
  first send does not block the second);
* an instruction that ends the child leaves the page terminal: the editor offers no send;
* a read-only mirror attached beside the writer is sent no rows, so it has nothing to open;
* a running node that is a paired peer's (not this daemon's own) is listed, and its page's
  instruction is refused by the daemon in words the operator sees, with nothing delivered.

Run by hand (the ``native_nightly`` lane): ``RUSTAIN_TUI_BINARY=<debug
p2p,p2p-test-utils,relay-server,local-engage,test-instrumentation binary> python -m pytest
test_story_26_5_instruct.py -q``.
"""
from __future__ import annotations

import os
import signal
import subprocess
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

import pytest

import harness
import test_story_23_8_trace_capture as base
from test_story_23_9_attached_steering_native import _Stub
from test_story_6_0a_cancellation import _ready

pytestmark = [pytest.mark.p2p_binary]

CTRL_X = "\x18"
CTRL_X_S = "\x18s"
CTRL_X_ENTER = "\x18\r"
ESC = "\x1b"


class _Daemon:
    """One real daemon with the armed test children, and attached terminals on it."""

    def __init__(self, monkeypatch, stack, root, armed):
        monkeypatch.setattr(harness, "TERM_COLS", 80)
        monkeypatch.setattr(harness, "TERM_ROWS", 24)
        self.stack = stack
        self.workspace, home = root / "workspace", root / "home"
        self.workspace.mkdir()
        home.mkdir()
        (self.workspace / ".rustain").mkdir()
        (self.workspace / ".env").write_text("")
        self.data = Path(tempfile.mkdtemp(prefix=".r265-tui-", dir=harness.PROTECTED_DATA_PARENT))
        stack.callback(lambda: __import__("shutil").rmtree(self.data, ignore_errors=True))
        self.binary = harness._resolve_binary()[0].resolve()
        assert self.binary.is_file(), f"RUSTAIN_TUI_BINARY does not name a file: {self.binary}"
        assert "release" not in self.binary.parts, "this witness needs a debug binary"
        self.stub = _Stub(stack, [])
        safe = {name: os.environ[name] for name in ("PATH", "LANG", "LC_ALL") if name in os.environ}
        monkeypatch.setattr(harness, "_load_env", lambda: dict(safe))
        monkeypatch.setattr(harness, "ENV_FILE", root / "no-dotenv-file")
        self.log_dir = root / "logs"
        self.log_dir.mkdir()
        self.inbox = root / "child-inbox.txt"
        self.env = {
            **safe,
            "HOME": str(home), "XDG_CONFIG_HOME": str(home / "xdg-config"),
            "XDG_DATA_HOME": str(home / "xdg-data"), "XDG_CACHE_HOME": str(home / "xdg-cache"),
            "RUSTAIN_CONFIG_DIR": harness.operator_config_copy(self.workspace / ".rustain"),
            "RUSTAIN_DATA_DIR": str(self.data), "RUSTAIN_LOG_PATH": str(self.log_dir / "runtime.log"),
            "ANTHROPIC_API_KEY": "sk-ant-26-5-loopback-key-canary",
            "ANTHROPIC_AUTH_TOKEN": "", "ANTHROPIC_BASE_URL": self.stub.origin,
            "RUSTAIN_MODELS_DEV_URL": self.stub.origin, "NO_PROXY": "*", "no_proxy": "*",
            "TERM": "xterm-256color",
        }
        self.armed = dict(armed)
        daemon_env = dict(self.env)
        if "child" in armed:
            daemon_env["RUSTAIN_TEST_ARM_ROSTER_CHILD"] = str(self.inbox)
        if "peer" in armed:
            daemon_env["RUSTAIN_TEST_ARM_ROSTER_CHILD_PEER"] = armed["peer"]
        self.daemon_out = self.log_dir / "daemon.out"
        out = stack.enter_context(self.daemon_out.open("w"))
        self.daemon = subprocess.Popen(
            [str(self.binary), "daemon", "start", "--foreground"],
            cwd=self.workspace, env=daemon_env, stdout=out, stderr=subprocess.STDOUT,
            start_new_session=True)
        stack.callback(self.stop_daemon)
        deadline = time.monotonic() + 60
        while True:
            assert self.daemon.poll() is None, self.daemon_out.read_text()
            status = subprocess.run([str(self.binary), "daemon", "status"], cwd=self.workspace,
                                    env=self.env, capture_output=True, text=True, timeout=10)
            if status.returncode == 0 and "running" in (status.stdout + status.stderr).lower():
                break
            assert time.monotonic() < deadline, self.daemon_out.read_text() + status.stdout
            time.sleep(0.2)

    def attach(self, tag):
        tui = base._Tui(binary=self.binary, build=False, fresh=False, workspace=self.workspace,
                        allowed_tools=["Glob"], env_overrides=dict(self.env),
                        extra_args=["daemon", "attach"])
        tui.check_server = self.stub.check
        self.stack.callback(tui.stop)
        tui.start()
        tui.child.delaybeforesend = 0
        base._wait(tui, lambda s: _ready(s) or "read-only" in s.lower(), f"{tag} attached")
        return tui

    def stop_daemon(self):
        if self.daemon.poll() is None:
            try:
                os.killpg(self.daemon.pid, signal.SIGTERM)
                self.daemon.wait(timeout=30)
            except Exception:
                try:
                    os.killpg(self.daemon.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass

    def inbox_lines(self):
        return self.inbox.read_text().splitlines() if self.inbox.exists() else []


def _keep(name, screen):
    """Keep a screen as evidence when the run names a directory for it."""
    where = os.environ.get("RUSTAIN_WITNESS_DIR")
    if where:
        Path(where).mkdir(parents=True, exist_ok=True)
        (Path(where) / f"26-5-instruct.{name}.screen.txt").write_text(screen)


def _flat(screen):
    return " ".join(screen.split())


def _agents_tab(tui, needle):
    tui.send(CTRL_X_S)
    return base._wait(tui, lambda s: "Mission Control" in s and needle in _flat(s),
                      f"the Agents tab showing {needle!r}")


def _selected(screen):
    """The label of the selected row of the Agents list (the `▸` row under the tab bar)."""
    for row in screen.splitlines()[2:]:
        body = row.strip("│ ")
        if body.startswith("▸ "):
            return body[2:].split(" ")[0]
    return None


def _open_row(tui, label):
    """Move the selection to the row naming `label` and press Enter."""
    for _ in range(6):
        screen = tui.get_screen_text()
        if _selected(screen) == label:
            break
        tui.send("\x1b[B")
        time.sleep(0.2)
    base._wait(tui, lambda s: _selected(s) == label, f"the {label} row selected")
    tui.send("\r")


def _engage(tui, text):
    """`e`, type `text`, and send it with the editor's two-key send."""
    base._wait(tui, lambda s: "Engage" in s, "the Engage hint on the agent page")
    time.sleep(0.6)  # a frame ignores keys for its first 500 ms, as every frame does
    tui.send("e")
    base._wait(tui, lambda s: "Receipt: Not sent" in s, "the instruction editor")
    for char in text:
        tui.send(char)
        time.sleep(0.01)
    base._wait(tui, lambda s: text in _flat(s), "the typed instruction")
    base._wait(tui, lambda s: "Send" in s and "Ctrl+X" in s or "^X" in s, "the Send hint")
    tui.send(CTRL_X_ENTER)


def test_enter_on_a_local_child_opens_the_page_with_the_editor_and_the_instruction_reaches_it(
        monkeypatch):
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r265-tui-")))
        world = _Daemon(monkeypatch, stack, root, {"child": True})
        writer = world.attach("writer")
        screen = _agents_tab(writer, "test-worker")
        _keep("agents-tab", screen)
        flat = _flat(screen)
        assert "local" in flat and "working" in flat, screen
        _open_row(writer, "test-worker")
        page = base._wait(writer, lambda s: "Agent · test-worker" in s, "the agent page")
        _keep("page", page)
        assert "Engage" in page, page
        _engage(writer, "check the cache first")
        handed = base._wait(writer, lambda s: "Receipt: Handed" in s, "the receipt that the daemon handed it over")
        _keep("handed", handed)
        base._wait_files(writer, lambda: world.inbox_lines(), "the instruction in the child")
        assert world.inbox_lines() == ["instruction: check the cache first"]
        # The first send does not block the second: park, reopen, write the next.
        writer.send(ESC)
        base._wait(writer, lambda s: "Engage" in s or "Receipt" in s, "the page again")
        time.sleep(0.6)
        writer.send("e")
        base._wait(writer, lambda s: "Receipt: Handed" in s, "the receipt kept on reopening")
        for char in "then the logs":
            writer.send(char)
            time.sleep(0.01)
        base._wait(writer, lambda s: "then the logs" in _flat(s), "the next instruction typed")
        writer.send(CTRL_X_ENTER)
        base._wait_files(writer, lambda: len(world.inbox_lines()) == 2, "the second instruction")
        assert world.inbox_lines()[1] == "instruction: then the logs"


def test_a_child_that_ends_is_a_terminal_page_and_nothing_more_can_be_sent(monkeypatch):
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r265-tui-")))
        world = _Daemon(monkeypatch, stack, root, {"child": True})
        writer = world.attach("writer")
        _agents_tab(writer, "test-worker")
        _open_row(writer, "test-worker")
        base._wait(writer, lambda s: "Agent · test-worker" in s, "the agent page")
        _engage(writer, "finish")
        base._wait_files(writer, lambda: world.inbox_lines() == ["instruction: finish"],
                         "the instruction that ends the child")
        base._wait(writer, lambda s: "Receipt: Handed" in s, "the receipt")
        writer.send(ESC)
        time.sleep(0.8)
        # The roster says it finished, and the page that follows it offers no send.
        writer.send("e")
        gone = base._wait(writer, lambda s: "Send unavailable: Attempt is terminal" in _flat(s),
                          "the editor saying the attempt is terminal")
        _keep("terminal", gone)
        assert "Ctrl+X Enter] Send" not in _flat(gone), gone
        assert world.inbox_lines() == ["instruction: finish"]


def test_a_read_only_mirror_is_sent_no_rows_and_so_has_nothing_to_open(monkeypatch):
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r265-tui-")))
        world = _Daemon(monkeypatch, stack, root, {"child": True})
        writer = world.attach("writer")
        mirror = world.attach("mirror")
        assert "read-only" in mirror.get_screen_text().lower(), mirror.get_screen_text()
        _agents_tab(writer, "test-worker")
        mirror.send(CTRL_X_S)
        time.sleep(1.5)
        seen = mirror.get_screen_text()
        _keep("mirror", seen)
        assert "test-worker" not in seen, seen
        mirror.send("\r")
        time.sleep(1.0)
        after = mirror.get_screen_text()
        assert "Agent · " not in after and "Engage" not in after, after
        assert world.inbox_lines() == []


def test_the_daemon_refuses_a_node_it_does_not_own_in_words_and_delivers_nothing(monkeypatch):
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r265-tui-")))
        world = _Daemon(monkeypatch, stack, root, {"child": True, "peer": "srv-agent"})
        writer = world.attach("writer")
        _agents_tab(writer, "srv-agent")
        _open_row(writer, "srv-agent")
        base._wait(writer, lambda s: "Agent · srv-agent" in s, "the page of the peer's node")
        _engage(writer, "do the thing")
        refused = base._wait(writer, lambda s: "not one of this daemon's own" in _flat(s),
                             "the daemon's refusal in words")
        _keep("refused", refused)
        base._wait(writer, lambda s: "Receipt: Refused" in s, "the refused receipt")
        assert world.inbox_lines() == [], "an instruction reached a child"
