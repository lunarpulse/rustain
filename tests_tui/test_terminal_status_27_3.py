"""27.3: rustain reports its state to the terminal (OSC 7501), exact bytes on a real PTY.

Every witness runs the real debug binary (`RUSTAIN_TUI_BINARY`) in a PTY at 80x24 against a
loopback Anthropic-wire stub whose responses the test paces (a held step sends the response
head and writes nothing more until the test releases it), isolated HOME/config/data, no paid
API. The master side of the PTY is tapped BEFORE any text decoding or pyte: the bytes asserted
here are the bytes the child wrote.

Wire (Task 0b, `osc-7501-27-3-capture-2026-12-17`): a frame is exactly
`ESC ] 7501 ; state=<value> ESC \\` (the string terminator, never BEL), with no id, text or
other field. The three captured frames are pinned below as hex from that capture.

  * AC1 `test_turn_bytes`: idle, working, blocked:kind=permission, working, done, then idle on
    the next composer edit; no frame on a tick, a resize or a streaming delta.
  * AC2 `test_waits_outcomes_and_child`: a question and a sign-in wait, a provider failure and
    an interruption; distinct sentinels never reach a frame. The running-child case has no
    shipped background-task launch yet, so its witness is the typed projection test
    `terminal_status_bridge::tests::a_running_child_alone_does_not_move_an_idle_parent`.
  * AC3 `test_attached_turn_and_detach`: a real daemon, a writer and a read-only mirror.
  * AC4 `test_opt_in_and_output_modes`: the gate matrix on a rich TTY, plus non-TTY stdout,
    `daemon attach --plain`, `ask` and ACP stdio.
  * AC5 `test_restore_clears_once`: normal exit, SIGTERM and the installed panic hook.
  * AC6 is the operator recipe in `docs/terminal-status.md` (`hc` is not installed here).
"""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import queue
import re
import signal
import subprocess
import tempfile
import threading
import time
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit

import harness
import pexpect
import pytest

import test_story_23_8_trace_capture as base
from test_story_6_0a_cancellation import _ready

ESC = b"\x1b"
FRAME = re.compile(rb"\x1b\]7501;([^\x07\x1b]*)\x1b\\")
ALT_SCREEN_LEAVE = b"\x1b[?1049l"
# Hex captured from a running hc 0.1.23 reader (capture README, "Captured on a running reader").
CAPTURED_IDLE = bytes.fromhex("1b5d373530313b73746174653d69646c651b5c")
CAPTURED_WORKING = bytes.fromhex("1b5d373530313b73746174653d776f726b696e671b5c")
CAPTURED_BLOCKED_PERMISSION = bytes.fromhex(
    "1b5d373530313b73746174653d626c6f636b65643a6b696e643d7065726d697373696f6e1b5c")

IDLE, WORKING, DONE, ERROR, CLEAR = "state=idle", "state=working", "state=done", "state=error", "state=clear"
PERMISSION = "state=blocked:kind=permission"
QUESTION = "state=blocked:kind=question"
AUTH = "state=blocked:kind=auth"

PROMPT = "t273 go"
DONE_TEXT = "T273-DONE-REPLY"
QUESTION_SENTINEL = "T273-QUESTION-SENTINEL-5b1e"
ANSWER_SENTINEL = "T273-ANSWER-SENTINEL-77c2"
KEY_SENTINEL = "sk-ant-T273-KEY-SENTINEL-93af"
ERROR_SENTINEL = "T273-PROVIDER-ERROR-SENTINEL-c41d"
COMMAND_SENTINEL = "T273-COMMAND-SENTINEL-0e9a"
HOLD_SECONDS = 90
SENTINELS = (QUESTION_SENTINEL, ANSWER_SENTINEL, KEY_SENTINEL, ERROR_SENTINEL, COMMAND_SENTINEL, PROMPT)


@pytest.fixture(scope="session", autouse=True)
def build_binary():
    """These witnesses never build: they run the binary `RUSTAIN_TUI_BINARY` names."""
    yield


# ── raw tap, frame parsing ────────────────────────────────────────────────────

class _Tap:
    """Stands in for pexpect's decoder: records the raw bytes, then decodes as before."""

    def __init__(self, inner):
        self.inner = inner
        self.raw = bytearray()

    def decode(self, data, final=False):
        self.raw.extend(data)
        return self.inner.decode(data, final)


class _TappedSpawn(pexpect.spawn):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self._decoder = _Tap(self._decoder)


def raw_of(tui):
    return bytes(tui.child._decoder.raw)


def frames(raw):
    return [match.group(1).decode("ascii") for match in FRAME.finditer(raw)]


def wire_frames(raw):
    """Every OSC 7501 byte is inside a complete ESC ] 7501 ; ... ESC \\ frame, nothing else."""
    left = FRAME.sub(b"", raw)
    assert b"7501" not in left, "an OSC 7501 byte outside a complete ST-terminated frame"
    return [match.group(0) for match in FRAME.finditer(raw)]


_COMPLETE = re.compile(
    rb"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[PX^_][^\x1b]*\x1b\\"
    rb"|[ -/]*[0-?@-OQ-WYZ\\\x60-~])")


def torn_tail(prefix):
    """The last escape sequence of `prefix` is unfinished (a frame would land inside it)."""
    last = prefix.rfind(b"\x1b")
    return last != -1 and _COMPLETE.match(prefix, last) is None


def assert_frames_between_sequences(raw):
    """No frame lands inside another escape sequence: the frame is written between draws."""
    for match in FRAME.finditer(raw):
        assert not torn_tail(raw[:match.start()][-256:]), raw[max(0, match.start() - 40):match.end()]


def test_the_boundary_check_rejects_a_frame_inside_a_sequence():
    """Positive control for `assert_frames_between_sequences`: a torn CSI/OSC/charset is caught."""
    for torn in (b"text\x1b[1;", b"text\x1b[", b"text\x1b]0;title", b"x\x1b(", b"x\x1b"):
        assert torn_tail(torn), torn
    for whole in (b"text\x1b[1;2H", b"text\x1b]0;t\x07", b"x\x1b(B", b"x\x1b]7501;state=idle\x1b\\", b"plain", b""):
        assert not torn_tail(whole), whole
    with pytest.raises(AssertionError):
        assert_frames_between_sequences(b"\x1b[1;" + b"\x1b]7501;state=idle\x1b\\")
    assert_frames_between_sequences(b"\x1b[1;2H\x1b]7501;state=idle\x1b\\\x1b[3;4H")


def _terminal_view(data):
    screen = harness.TerminalScreen(80, 24)
    harness.pyte.Stream(screen).feed(data.decode("utf-8"))
    return screen.display, (screen.cursor.x, screen.cursor.y)


def test_the_plain_terminal_comparison_sees_a_displaced_or_printed_frame():
    """Positive control: the view compare turns red when a frame prints text or displaces a cell."""
    frame = b"\x1b]7501;state=idle\x1b\\"
    assert _terminal_view(b"ab" + frame + b"cd") == _terminal_view(b"abcd")
    assert _terminal_view(b"ab7501;state=idlecd") != _terminal_view(b"abcd")
    assert _terminal_view(b"ab\x1b[1Ccd") != _terminal_view(b"abcd")  # a displacing sequence is seen


def test_the_pinned_frames_are_the_captured_bytes():
    assert wire_frames(CAPTURED_IDLE + CAPTURED_WORKING + CAPTURED_BLOCKED_PERMISSION) == [
        b"\x1b]7501;state=idle\x1b\\", b"\x1b]7501;state=working\x1b\\",
        b"\x1b]7501;state=blocked:kind=permission\x1b\\"]
    with pytest.raises(AssertionError):
        wire_frames(b"\x1b]7501;state=idle\x07")  # BEL-terminated is not a frame we emit


# ── paced loopback provider ───────────────────────────────────────────────────

def _tool_stream(tool_id, name, payload):
    return b"".join(map(base._event, [
        {"type": "message_start", "message": {"usage": {"input_tokens": 7}}},
        {"type": "content_block_start", "index": 0,
         "content_block": {"type": "tool_use", "id": tool_id, "name": name}},
        {"type": "content_block_delta", "index": 0,
         "delta": {"type": "input_json_delta", "partial_json": json.dumps(payload)}},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 7}},
        {"type": "message_stop"},
    ]))


def tool(tool_id, name, payload, held=False):
    return {"kind": "tool", "id": tool_id, "name": name, "input": payload, "held": held}


def text(reply, held=False):
    return {"kind": "text", "text": reply, "held": held}


def failure(message, held=False):
    return {"kind": "error", "text": message, "held": held}


class _Stub:
    """Loopback Anthropic server answering tool-carrying requests from an ordered script.

    A held step sends the response head, sets `entered` and writes nothing more until `release`.
    """

    def __init__(self, stack, steps):
        self.errors = queue.Queue()
        self.lock = threading.Lock()
        self.steps = list(steps)
        self.requests = []
        self.entered = [threading.Event() for _ in steps]
        self.release = [threading.Event() for _ in steps]
        self.closing = False
        owner = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_args):
                pass

            def respond(self, content, kind="application/json"):
                self.send_response(200)
                self.send_header("Content-Type", kind)
                self.send_header("Content-Length", str(len(content)))
                self.end_headers()
                self.wfile.write(content)

            def do_GET(self):
                try:
                    path = urlsplit(self.path).path
                    assert path in ("/api.json", "/v1/models", "/models"), path
                    self.respond(b"{}" if path == "/api.json" else b'{"data":[],"has_more":false}')
                except Exception:
                    owner.errors.put(traceback.format_exc())
                    self.close_connection = True

            def do_POST(self):
                try:
                    assert urlsplit(self.path).path == "/v1/messages", self.path
                    raw = self.rfile.read(int(self.headers["Content-Length"]))
                    body = json.loads(raw)
                    if "stream" not in body and body.get("max_tokens") == 1:
                        self.respond(b'{"type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],'
                                     b'"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}')
                        return
                    step = None
                    if not body.get("tools"):
                        head, tail = base._start_text("T273 aux"), base._finish()
                    else:
                        with owner.lock:
                            step = len(owner.requests)
                            owner.requests.append(raw.decode("utf-8"))
                        assert step < len(owner.steps), f"unscripted model request #{step}"
                        spec = owner.steps[step]
                        if spec["kind"] == "tool":
                            head, tail = _tool_stream(spec["id"], spec["name"], spec["input"]), b""
                        elif spec["kind"] == "error":
                            head, tail = base._event({"type": "error", "error": {
                                "type": "invalid_request_error", "message": spec["text"]}}), b""
                        else:
                            head, tail = base._start_text(spec["text"] + "\n"), base._finish()
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Transfer-Encoding", "chunked")
                    self.end_headers()
                    if step is not None and owner.steps[step]["held"]:
                        self.wfile.flush()
                        owner.entered[step].set()
                        assert owner.release[step].wait(HOLD_SECONDS), f"step {step} was never released"
                    elif step is not None:
                        owner.entered[step].set()
                    self.wfile.write(f"{len(head):x}\r\n".encode() + head + b"\r\n")
                    if tail:
                        self.wfile.write(f"{len(tail):x}\r\n".encode() + tail + b"\r\n")
                    self.wfile.write(b"0\r\n\r\n")
                    self.wfile.flush()
                except (BrokenPipeError, ConnectionResetError):
                    if not owner.closing:
                        owner.errors.put(traceback.format_exc())
                except Exception:
                    owner.errors.put(traceback.format_exc())
                    self.close_connection = True

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.origin = f"http://127.0.0.1:{self.server.server_port}"

        def close():
            self.closing = True
            for event in self.release:
                event.set()
            self.server.shutdown()
            self.server.server_close()
            self.thread.join(timeout=5)
            assert not self.thread.is_alive(), "stub did not stop"
            self.check()

        stack.callback(close)

    def check(self):
        try:
            error = self.errors.get_nowait()
        except queue.Empty:
            return
        raise AssertionError(f"loopback handler failed:\n{error}")

    def everything(self):
        with self.lock:
            return "\n".join(self.requests)


# ── the world: workspace, isolated env, tapped native TUIs ───────────────────

class _World:
    def __init__(self, monkeypatch, stack, root, steps):
        monkeypatch.setattr(harness, "TERM_COLS", 80)
        monkeypatch.setattr(harness, "TERM_ROWS", 24)
        monkeypatch.setattr(harness.pexpect, "spawn", _TappedSpawn)
        self.stack = stack
        self.workspace, self.home = root / "workspace", root / "home"
        self.workspace.mkdir()
        self.home.mkdir()
        (self.workspace / ".rustain").mkdir()
        (self.workspace / ".env").write_text("")
        self.data = Path(tempfile.mkdtemp(prefix=".r273-tui-", dir=harness.PROTECTED_DATA_PARENT))
        stack.callback(lambda: __import__("shutil").rmtree(self.data, ignore_errors=True))
        self.binary = harness._resolve_binary()[0].resolve()
        assert self.binary.is_file(), f"RUSTAIN_TUI_BINARY does not name a file: {self.binary}"
        assert "debug" in self.binary.parts and "release" not in self.binary.parts, self.binary
        self.stub = _Stub(stack, steps)
        safe = {name: os.environ[name] for name in ("PATH", "LANG", "LC_ALL") if name in os.environ}
        monkeypatch.setattr(harness, "_load_env", lambda: dict(safe))
        monkeypatch.setattr(harness, "ENV_FILE", root / "no-dotenv-file")
        self.log_dir = root / "logs"
        self.log_dir.mkdir()
        self.env = {
            **safe,
            "HOME": str(self.home), "XDG_CONFIG_HOME": str(self.home / "xdg-config"),
            "XDG_DATA_HOME": str(self.home / "xdg-data"), "XDG_CACHE_HOME": str(self.home / "xdg-cache"),
            "RUSTAIN_CONFIG_DIR": harness.operator_config_copy(self.workspace / ".rustain"),
            "RUSTAIN_DATA_DIR": str(self.data), "RUSTAIN_LOG_PATH": str(self.log_dir / "runtime.log"),
            "RUST_LOG": "debug", "ANTHROPIC_API_KEY": "sk-ant-27-3-loopback-key-canary",
            "ANTHROPIC_AUTH_TOKEN": "", "ANTHROPIC_BASE_URL": self.stub.origin,
            "RUSTAIN_MODELS_DEV_URL": self.stub.origin, "NO_PROXY": "*", "no_proxy": "*",
            "TERM": "xterm-256color",
        }

    def tui(self, extra_env=None, args=None, fresh=True, start=True):
        env = dict(self.env)
        env.update(extra_env or {})
        tui = base._Tui(binary=self.binary, build=False, fresh=fresh, workspace=self.workspace,
                        allowed_tools=[], env_overrides=env, extra_args=args)
        tui.check_server = self.stub.check
        self.stack.callback(tui.stop)
        if start:
            tui.start()
            tui.child.delaybeforesend = 0
        return tui

    def start_daemon(self, extra_env=None):
        """Start the daemon and wait structurally for its socket to send the attach challenge."""
        from test_story_21_3_keymap_truth import _permission_daemon
        env = {**self.env, **(extra_env or {})}
        _permission_daemon(self.stack, self.workspace, env, self.log_dir)
        self.daemon_out = self.log_dir / "daemon.log"


def pump(tui, seconds):
    """Read the PTY for `seconds` (ticks, streaming and redraws all happen meanwhile)."""
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        tui.get_screen_text()


def wait_frames(tui, expected, label, timeout=60):
    """Pump until the tapped frames equal `expected`; a diverging sequence fails at once."""
    deadline = time.monotonic() + timeout
    while True:
        tui.get_screen_text()
        got = frames(raw_of(tui))
        assert got == expected[:len(got)], f"{label}: frames {got} diverge from {expected}"
        if got == expected:
            return
        assert time.monotonic() < deadline, f"{label}: frames {got}, wanted {expected}\n{tui.get_screen_text()}"


def hold_frames(tui, expected, label, seconds=1.5):
    """No frame appears for `seconds`, whatever ticks and redraws occur."""
    pump(tui, seconds)
    got = frames(raw_of(tui))
    assert got == expected, f"{label}: frames {got}, wanted {expected}"


def wait_released(tui, stub, index, label, timeout=60):
    deadline = time.monotonic() + timeout
    while not stub.entered[index].is_set():
        tui.get_screen_text()
        stub.check()
        assert time.monotonic() < deadline, f"stub never reached {label}"


def wait_screen(tui, predicate, label, timeout=60):
    return base._wait(tui, predicate, label, timeout)


def drain(child, seconds=5.0):
    """Read the master side to EOF (the child exited) or until `seconds` pass."""
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            child.read_nonblocking(size=65536, timeout=0.3)
        except pexpect.TIMEOUT:
            continue
        except pexpect.EOF:
            return True
    return False


def _open_decision(tui, title):
    """Show the decision frame: an arrival never steals focus, so open it from the Needs-you list."""
    if f"Decision: {title}" in tui.get_screen_text():
        return
    tui.send("\x18q")
    wait_screen(tui, lambda s: "[Enter] Open" in s, "the Needs-you list")
    pump(tui, 1.0)
    tui.send("\r")
    wait_screen(tui, lambda s: f"Decision: {title}" in s, f"the {title} frame")


def assert_no_sentinel_in_frames(raw):
    joined = b"".join(wire_frames(raw)).decode("ascii")
    for sentinel in SENTINELS:
        assert sentinel not in joined, sentinel


def bash_turn(held_first=True, held_second=True):
    return [tool("toolu_t273_a", "Bash", {"command": f"echo {COMMAND_SENTINEL}"}, held_first),
            text(DONE_TEXT, held_second)]


# ── AC1 ───────────────────────────────────────────────────────────────────────

def test_turn_bytes(monkeypatch):
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r273-tui-")))
        world = _World(monkeypatch, stack, root, bash_turn())
        tui = world.tui({"RUSTAIN_TERMINAL_STATUS": "1"})
        # Startup: the composer is the first known state.
        wait_frames(tui, [IDLE], "idle at startup")
        base._submit(tui, PROMPT)
        wait_released(tui, world.stub, 0, "the held tool-call response")
        wait_frames(tui, [IDLE, WORKING], "working while the provider answers")
        # Ticks and a resize repeat nothing.
        hold_frames(tui, [IDLE, WORKING], "ticks")
        tui.child.setwinsize(30, 80)
        pump(tui, 0.8)
        tui.child.setwinsize(24, 80)
        wait_screen(tui, lambda s: len(s.split("\n")) == 24, "repainted at 24 rows")
        hold_frames(tui, [IDLE, WORKING], "resize")
        world.stub.release[0].set()
        wait_screen(tui, lambda s: "Decision: Permission" in s, "the permission frame")
        wait_frames(tui, [IDLE, WORKING, PERMISSION], "blocked on the approval")
        hold_frames(tui, [IDLE, WORKING, PERMISSION], "waiting for the operator")
        # The command is operator-visible content, never part of a status frame.
        assert COMMAND_SENTINEL in tui.get_screen_text()
        tui.send("y")
        wait_released(tui, world.stub, 1, "the continuation request")
        wait_frames(tui, [IDLE, WORKING, PERMISSION, WORKING], "working again after the approval")
        hold_frames(tui, [IDLE, WORKING, PERMISSION, WORKING], "the tool continuation is not a completed turn")
        world.stub.release[1].set()
        wait_screen(tui, lambda s: DONE_TEXT in s and _ready(s), "the reply and Ready")
        wait_frames(tui, [IDLE, WORKING, PERMISSION, WORKING, DONE], "done")
        # Redraws (ticks) keep done without repeating it, until the composer is edited.
        hold_frames(tui, [IDLE, WORKING, PERMISSION, WORKING, DONE], "done through passive redraws")
        tui.send("x")
        wait_frames(tui, [IDLE, WORKING, PERMISSION, WORKING, DONE, IDLE], "idle on the next composer edit")
        hold_frames(tui, [IDLE, WORKING, PERMISSION, WORKING, DONE, IDLE], "idle stays idle")
        world.stub.check()
        raw = raw_of(tui)
        assert wire_frames(raw) == [
            CAPTURED_IDLE, CAPTURED_WORKING, CAPTURED_BLOCKED_PERMISSION, CAPTURED_WORKING,
            b"\x1b]7501;state=done\x1b\\", CAPTURED_IDLE]
        assert_frames_between_sequences(raw)
        assert_no_sentinel_in_frames(raw)
        assert b"\x1b]7501" not in FRAME.sub(b"", raw)
        # An OSC-ignoring terminal (pyte) shows the same cells and cursor with the frames and
        # without them: no extra characters, nothing displaced (the plain-terminal half of AC6).
        assert _terminal_view(raw) == _terminal_view(FRAME.sub(b"", raw))


# ── AC2 ───────────────────────────────────────────────────────────────────────

def _fresh_world(monkeypatch, stack, steps):
    root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r273-tui-")))
    return _World(monkeypatch, stack, root, steps)


def _question_leg(monkeypatch):
    steps = [tool("toolu_t273_q", "AskUserQuestion", {"question": QUESTION_SENTINEL}, held=True),
             text(DONE_TEXT, held=True)]
    with ExitStack() as stack:
        world = _fresh_world(monkeypatch, stack, steps)
        tui = world.tui({"RUSTAIN_TERMINAL_STATUS": "1"})
        wait_frames(tui, [IDLE], "idle at startup")
        base._submit(tui, PROMPT)
        wait_released(tui, world.stub, 0, "the held question tool call")
        wait_frames(tui, [IDLE, WORKING], "working")
        world.stub.release[0].set()
        wait_screen(tui, lambda s: "Decision: Question" in s or "Needs you (1)" in s, "the question waits")
        wait_frames(tui, [IDLE, WORKING, QUESTION], "blocked on the question")
        if "Decision: Question" not in tui.get_screen_text():
            # An arrival never steals focus; the operator opens it from the Needs-you list.
            tui.send("\x18q")
            wait_screen(tui, lambda s: "[Enter] Open" in s, "the Needs-you list")
            pump(tui, 1.0)
            tui.send("\r")
        wait_screen(tui, lambda s: "Decision: Question" in s and QUESTION_SENTINEL in s, "the question frame")
        pump(tui, 1.0)  # the frame's inert window
        tui.send(ANSWER_SENTINEL)
        wait_screen(tui, lambda s: ANSWER_SENTINEL in s, "the answer typed into the frame's field")
        tui.send("\x1b")
        pump(tui, 0.6)
        tui.send("\x1b")
        wait_screen(tui, lambda s: "Needs you (1)" in s and "Decision: Question" not in s, "the question set aside")
        # Setting the prompt aside does not resolve the wait.
        hold_frames(tui, [IDLE, WORKING, QUESTION], "a set-aside question still blocks")
        tui.send("\x18q")
        wait_screen(tui, lambda s: "Needs you" in s and "Question" in s and "[Enter] Open" in s, "the Needs-you list")
        pump(tui, 1.0)
        tui.send("\r")
        wait_screen(tui, lambda s: "Decision: Question" in s, "the reopened question")
        pump(tui, 1.0)
        deadline = time.monotonic() + 60
        while not world.stub.entered[1].is_set():
            tui.send("\r")  # a reopened question may take one more Enter to start editing before it sends
            pump(tui, 0.7)
            world.stub.check()
            assert time.monotonic() < deadline, tui.get_screen_text()
        wait_frames(tui, [IDLE, WORKING, QUESTION, WORKING], "resolving the wait restores working")
        world.stub.release[1].set()
        wait_screen(tui, lambda s: DONE_TEXT in s and _ready(s), "the reply")
        wait_frames(tui, [IDLE, WORKING, QUESTION, WORKING, DONE], "done after the answer")
        assert ANSWER_SENTINEL in world.stub.everything(), "the answer reached the provider, never a frame"
        raw = raw_of(tui)
        assert_frames_between_sequences(raw)
        assert_no_sentinel_in_frames(raw)


def _auth_leg(monkeypatch):
    with ExitStack() as stack:
        world = _fresh_world(monkeypatch, stack, [])
        tui = world.tui({"RUSTAIN_TERMINAL_STATUS": "1"})
        wait_frames(tui, [IDLE], "idle at startup")
        base._submit(tui, "/login anthropic")
        wait_screen(tui, lambda s: "API key" in s, "the method picker offers an API key")
        tui.send("\x1b[B")
        pump(tui, 0.3)
        tui.send("\r")
        wait_screen(tui, lambda s: "API key:" in s, "the masked key field")
        wait_frames(tui, [IDLE, AUTH], "blocked on the sign-in field")
        tui.send(f"\x1b[200~{KEY_SENTINEL}\x1b[201~")
        wait_screen(tui, lambda s: "•" in s, "the pasted key is masked")
        assert KEY_SENTINEL not in tui.get_screen_text()
        hold_frames(tui, [IDLE, AUTH], "the sign-in wait holds")
        tui.send("\x1b")
        wait_screen(tui, lambda s: "API key:" not in s, "sign-in cancelled")
        wait_frames(tui, [IDLE, AUTH, IDLE], "cancelling the sign-in restores idle")
        raw = raw_of(tui)
        assert_frames_between_sequences(raw)
        assert_no_sentinel_in_frames(raw)


def _browser_auth_leg(monkeypatch):
    """A browser (OAuth) sign-in waits for the operator once its link and code field are shown."""
    with ExitStack() as stack:
        world = _fresh_world(monkeypatch, stack, [])
        bin_dir = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="r273-bin-")))
        for opener in ("xdg-open", "open", "wslview", "sensible-browser", "gio", "firefox", "chromium"):
            (bin_dir / opener).write_text("#!/bin/sh\nexit 0\n")
            (bin_dir / opener).chmod(0o755)
        path = f"{bin_dir}{os.pathsep}{world.env['PATH']}"
        tui = world.tui({"RUSTAIN_TERMINAL_STATUS": "1", "PATH": path})
        wait_frames(tui, [IDLE], "idle at startup")
        base._submit(tui, "/login anthropic")
        wait_screen(tui, lambda s: "Claude Pro/Max subscription (browser)" in s, "the method picker")
        tui.send("\r")
        wait_screen(tui, lambda s: "Paste the authorization code" in s and "Sign-in link" in s,
                    "the browser waiting view")
        wait_frames(tui, [IDLE, AUTH], "a browser sign-in blocks on the operator")
        hold_frames(tui, [IDLE, AUTH], "the browser wait holds")
        tui.send("\x1b")
        wait_screen(tui, lambda s: "Sign-in link" not in s, "sign-in cancelled")
        wait_frames(tui, [IDLE, AUTH, IDLE], "cancelling restores idle")
        raw = raw_of(tui)
        assert_frames_between_sequences(raw)
        assert_no_sentinel_in_frames(raw)


def _error_leg(monkeypatch):
    steps = [failure(ERROR_SENTINEL, held=True)] * 4
    with ExitStack() as stack:
        world = _fresh_world(monkeypatch, stack, steps)
        tui = world.tui({"RUSTAIN_TERMINAL_STATUS": "1"})
        wait_frames(tui, [IDLE], "idle at startup")
        base._submit(tui, PROMPT)
        wait_released(tui, world.stub, 0, "the held failing response")
        wait_frames(tui, [IDLE, WORKING], "working")
        for event in world.stub.release:
            event.set()
        wait_frames(tui, [IDLE, WORKING, ERROR], "a stopped provider failure reports error")
        # The failure stays observable through passive redraws and a resize, with no timer.
        hold_frames(tui, [IDLE, WORKING, ERROR], "error through redraws", seconds=2.0)
        tui.child.setwinsize(30, 80)
        pump(tui, 0.8)
        tui.child.setwinsize(24, 80)
        hold_frames(tui, [IDLE, WORKING, ERROR], "error through a resize")
        tui.send("x")
        wait_frames(tui, [IDLE, WORKING, ERROR, IDLE], "the next composer edit acknowledges it")
        raw = raw_of(tui)
        assert_frames_between_sequences(raw)
        assert_no_sentinel_in_frames(raw)


def _interrupt_leg(monkeypatch):
    steps = [text(DONE_TEXT, held=True)]
    with ExitStack() as stack:
        world = _fresh_world(monkeypatch, stack, steps)
        tui = world.tui({"RUSTAIN_TERMINAL_STATUS": "1"})
        wait_frames(tui, [IDLE], "idle at startup")
        base._submit(tui, PROMPT)
        wait_released(tui, world.stub, 0, "the held response")
        wait_frames(tui, [IDLE, WORKING], "working")
        tui.send("\x03")  # Ctrl+C: stop active work
        wait_frames(tui, [IDLE, WORKING, IDLE], "an ordinary interruption returns to idle, never done")
        world.stub.closing = True  # the interrupted client has hung up: the late write may break
        world.stub.release[0].set()
        hold_frames(tui, [IDLE, WORKING, IDLE], "the cancelled turn's late answer reports nothing", seconds=2.0)
        assert DONE_TEXT not in tui.get_screen_text()


def test_waits_outcomes_and_child(monkeypatch):
    # The running-child case (a child alone leaves an idle parent idle) is the typed projection
    # witness `terminal_status_bridge::tests::a_running_child_alone_does_not_move_an_idle_parent`:
    # no background-task launch ships yet, so no PTY path creates a child without a parent turn.
    for leg in (_question_leg, _auth_leg, _browser_auth_leg, _error_leg, _interrupt_leg):
        leg(monkeypatch)


# ── AC4 ───────────────────────────────────────────────────────────────────────

HERDR = {"HC_TERMINAL_ID": "term-27-3"}
PLAIN_REPLY = "T273-PLAIN-REPLY"
ASK_REPLY = "T273-ASK-REPLY"


def _quit_and_drain(tui):
    """Ctrl+C at an idle composer quits; read the master to EOF so the exit bytes are tapped."""
    tui.send("\x03")
    assert drain(tui.child, 20), "the TUI did not exit on Ctrl+C at an idle composer"
    return raw_of(tui)


def _rich_tty_case(world, env, expect_on, label):
    tui = world.tui(env)
    wait_screen(tui, _ready, f"{label}: ready")
    pump(tui, 1.5)
    running = raw_of(tui)
    if expect_on:
        assert frames(running) == [IDLE], f"{label}: {frames(running)}"
    else:
        assert b"7501" not in running, f"{label}: a frame with the gate off"
    raw = _quit_and_drain(tui)
    if expect_on:
        assert frames(raw) == [IDLE, CLEAR], f"{label}: {frames(raw)}"
        assert_frames_between_sequences(raw)
    else:
        assert b"7501" not in raw, f"{label}: a frame (or a clear) with the gate off"
    # The rich terminal really ran in both cases: it entered and left the alternate screen.
    assert b"\x1b[?1049h" in raw and ALT_SCREEN_LEAVE in raw, label


def _non_tty_stdout_case(world):
    import pty
    master, slave = pty.openpty()
    env = {**world.env, **HERDR, "RUSTAIN_TERMINAL_STATUS": "1"}
    proc = subprocess.Popen([str(world.binary), "--new"], cwd=world.workspace, env=env, stdin=slave,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
    os.close(slave)
    try:
        out, err = proc.communicate(timeout=10)
    except subprocess.TimeoutExpired:
        os.write(master, b"\x03")
        out, err = proc.communicate(timeout=30)
    finally:
        os.close(master)
        if proc.poll() is None:
            proc.kill()
    assert b"7501" not in out and b"7501" not in err, (out[-300:], err[-300:])
    # Positive control: the rich terminal really ran, painting into the pipe, with the gate on.
    assert b"\x1b[?1049h" in out and ALT_SCREEN_LEAVE in out, (out[-300:], err[-300:])


def _plain_case(world):
    env = {**world.env, **HERDR, "RUSTAIN_TERMINAL_STATUS": "1"}
    child = _TappedSpawn(str(world.binary), args=["daemon", "attach", "--plain"], cwd=str(world.workspace),
                         env=env, encoding=None, dimensions=(24, 80), timeout=60)
    try:
        child.expect(b"attached \\(writer\\)")
        child.sendline(b"hello plain")
        child.expect(PLAIN_REPLY.encode())
        child.sendeof()
        child.expect(b"detached")
        child.expect(pexpect.EOF)
    finally:
        child.close(force=True)
    raw = bytes(child._decoder.raw)
    assert b"7501" not in raw, raw[-300:]
    assert PLAIN_REPLY.encode() in raw


def _ask_case(world):
    env = {**world.env, **HERDR, "RUSTAIN_TERMINAL_STATUS": "1"}
    child = _TappedSpawn(str(world.binary), args=["ask", "say hello"], cwd=str(world.workspace), env=env,
                         encoding=None, dimensions=(24, 80), timeout=90)
    try:
        child.expect(ASK_REPLY.encode())
        child.expect(pexpect.EOF)
    finally:
        child.close(force=True)
    raw = bytes(child._decoder.raw)
    assert b"7501" not in raw, raw[-300:]


def _acp_case(world):
    env = {**world.env, **HERDR, "RUSTAIN_TERMINAL_STATUS": "1"}
    proc = subprocess.Popen([str(world.binary), "acp"], cwd=world.workspace, env=env, stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
    try:
        request = {"jsonrpc": "2.0", "id": 1, "method": "initialize",
                   "params": {"protocolVersion": 1, "clientCapabilities": {}}}
        proc.stdin.write(json.dumps(request).encode() + b"\n")
        proc.stdin.flush()
        reply = proc.stdout.readline()
        assert b'"result"' in reply, reply
        proc.stdin.close()
        proc.stdin = None  # closed here: communicate() must not flush it
        out, err = proc.communicate(timeout=30)
    finally:
        if proc.poll() is None:
            proc.kill()
    assert b"7501" not in reply + out + err


def test_opt_in_and_output_modes(monkeypatch):
    steps = [text(ASK_REPLY), text(PLAIN_REPLY)]  # consumed in the order the cases run
    with ExitStack() as stack:
        world = _fresh_world(monkeypatch, stack, steps)
        # Rich TTY: the explicit and the herdr-detected gates are the positive controls.
        _rich_tty_case(world, {"RUSTAIN_TERMINAL_STATUS": "1"}, True, "explicit opt-in")
        _rich_tty_case(world, dict(HERDR), True, "herdr detected (HC_TERMINAL_ID only)")
        _rich_tty_case(world, {**HERDR, "NO_COLOR": "1"}, True, "NO_COLOR alone does not suppress")
        _rich_tty_case(world, {**HERDR, "RUSTAIN_TERMINAL_STATUS": "yes"}, True, "herdr with a non-0 override")
        _rich_tty_case(world, {}, False, "neither variable")
        _rich_tty_case(world, {**HERDR, "RUSTAIN_TERMINAL_STATUS": "0"}, False, "explicit 0 beats herdr")
        _rich_tty_case(world, {"RUSTAIN_TERMINAL_STATUS": "yes"}, False, "invalid override, no herdr")
        _rich_tty_case(world, {"HC_TERMINAL_ID": ""}, False, "empty HC_TERMINAL_ID")
        # An enabled gate on a non-TTY stdout, `ask`, ACP stdio and the plain attach client.
        _non_tty_stdout_case(world)
        _ask_case(world)
        _acp_case(world)
        world.start_daemon({**HERDR, "RUSTAIN_TERMINAL_STATUS": "1"})
        _plain_case(world)
        assert b"7501" not in world.daemon_out.read_bytes(), "the daemon wrote a status frame"
        world.stub.check()


# ── AC5 ───────────────────────────────────────────────────────────────────────

PANIC_SENTINEL = b"TERMINAL_PANIC_SENTINEL_27_3"


def _assert_cleared_once(raw, status_frames, label):
    """One `state=clear`, after the last status frame and before the alternate screen is left."""
    got = frames(raw)
    assert got == status_frames + [CLEAR], f"{label}: {got}"
    assert raw.count(b"\x1b]7501;state=clear\x1b\\") == 1, label
    clear_at = raw.index(b"\x1b]7501;state=clear\x1b\\")
    assert clear_at < raw.index(ALT_SCREEN_LEAVE), f"{label}: the clear must precede the first alternate-screen leave"
    assert max(match.end() for match in FRAME.finditer(raw)) == clear_at + len(b"\x1b]7501;state=clear\x1b\\"), \
        f"{label}: nothing is reported after the clear"
    assert_frames_between_sequences(raw)


def _panic_child(world, extra_env):
    harness_binary = world.binary.parent / "startup-panic-harness"
    assert harness_binary.is_file(), f"build it: cargo build --bin startup-panic-harness ({harness_binary})"
    data = Path(tempfile.mkdtemp(prefix=".r273-panic-", dir=harness.PROTECTED_DATA_PARENT))
    try:
        env = {**world.env, "STARTUP_PANIC_MODE": "terminal", "RUSTAIN_DATA_DIR": str(data),
               "RUST_BACKTRACE": "0", **extra_env}
        child = _TappedSpawn(str(harness_binary), cwd=str(world.workspace), env=env, encoding=None,
                             dimensions=(24, 80), timeout=60)
        try:
            child.expect(pexpect.EOF)
        finally:
            child.close(force=True)
        return bytes(child._decoder.raw)
    finally:
        __import__("shutil").rmtree(data, ignore_errors=True)


def test_restore_clears_once(monkeypatch):
    with ExitStack() as stack:
        world = _fresh_world(monkeypatch, stack, [])
        # Normal exit.
        tui = world.tui({"RUSTAIN_TERMINAL_STATUS": "1"})
        wait_frames(tui, [IDLE], "idle at startup")
        raw = _quit_and_drain(tui)
        _assert_cleared_once(raw, [IDLE], "normal exit")

        # Handled shutdown: the first SIGTERM requests an orderly shutdown.
        tui = world.tui(dict(HERDR))
        wait_frames(tui, [IDLE], "idle at startup")
        tui.child.kill(signal.SIGTERM)
        assert drain(tui.child, 30), "the TUI did not exit on SIGTERM"
        _assert_cleared_once(raw_of(tui), [IDLE], "SIGTERM")

        # An unarmed process emits no clear (the gate is off): nothing at all, exit included.
        tui = world.tui({})
        wait_screen(tui, _ready, "ready with the gate off")
        tui.child.kill(signal.SIGTERM)
        assert drain(tui.child, 30)
        assert b"7501" not in raw_of(tui)

        # The installed TUI panic hook (a child that sets the terminal up and then panics).
        armed = _panic_child(world, {"RUSTAIN_TERMINAL_STATUS": "1"})
        _assert_cleared_once(armed, [], "panic hook")
        assert armed.index(b"\x1b]7501;state=clear\x1b\\") < armed.index(PANIC_SENTINEL), \
            "the original panic is reported after the terminal is restored, and is not hidden"
        assert PANIC_SENTINEL not in b"".join(wire_frames(armed))
        unarmed = _panic_child(world, {})
        assert b"7501" not in unarmed and PANIC_SENTINEL in unarmed and ALT_SCREEN_LEAVE in unarmed


# ── AC3 ───────────────────────────────────────────────────────────────────────

SECOND_TEXT = "T273-SECOND-REPLY"


def test_attached_turn_and_detach(monkeypatch):
    steps = [tool("toolu_t273_att", "Bash", {"command": f"echo {COMMAND_SENTINEL}"}, held=True),
             text(DONE_TEXT, held=True), text(SECOND_TEXT, held=True)]
    gate = {"RUSTAIN_TERMINAL_STATUS": "1"}
    with ExitStack() as stack:
        world = _fresh_world(monkeypatch, stack, steps)
        # The daemon runs with the gate on too: it is not a terminal client and must never report.
        world.start_daemon({**HERDR, **gate})
        writer = world.tui(gate, args=["daemon", "attach"], fresh=False)
        assert "read-only" not in writer.get_screen_text().lower(), writer.get_screen_text()
        reader = world.tui(gate, args=["daemon", "attach"], fresh=False)
        wait_screen(reader, lambda s: "read-only" in s.lower(), "the second client is a read-only mirror")
        # Nothing is known about the daemon's session yet, so nothing is invented.
        pump(writer, 1.5)
        pump(reader, 0.5)
        assert frames(raw_of(writer)) == [] and frames(raw_of(reader)) == []

        base._submit(writer, PROMPT)
        wait_released(writer, world.stub, 0, "the held tool-call response")
        wait_frames(writer, [WORKING], "the writer's own turn is working")
        hold_frames(writer, [WORKING], "ticks")
        world.stub.release[0].set()
        wait_screen(writer, lambda s: "Decision: Permission" in s or "Needs you (1)" in s, "the approval reaches the writer")
        wait_frames(writer, [WORKING, PERMISSION], "blocked on the approval")
        _open_decision(writer, "Permission")
        pump(writer, 1.0)  # the frame's inert window
        assert COMMAND_SENTINEL in writer.get_screen_text()
        writer.send("y")
        wait_released(writer, world.stub, 1, "the continuation request")
        wait_frames(writer, [WORKING, PERMISSION, WORKING], "working again after the approval")
        world.stub.release[1].set()
        wait_screen(writer, lambda s: DONE_TEXT in s and _ready(s), "the reply")
        wait_frames(writer, [WORKING, PERMISSION, WORKING, DONE], "done")
        hold_frames(writer, [WORKING, PERMISSION, WORKING, DONE], "done through redraws")
        # The read-only mirror sees the same turn through its own projection only: it is told a
        # count of approvals owed, never their reason, so it reports no `blocked`.
        wait_frames(reader, [WORKING, DONE], "the mirror's view of the turn")

        # A second turn; the writer detaches in the middle of it.
        base._submit(writer, "t273 two")
        wait_released(writer, world.stub, 2, "the second held response")
        wait_frames(writer, [WORKING, PERMISSION, WORKING, DONE, IDLE, WORKING], "second turn working")
        writer.send("\x18d")
        assert drain(writer.child, 20), "the writer did not detach"
        raw = raw_of(writer)
        _assert_cleared_once(raw, [WORKING, PERMISSION, WORKING, DONE, IDLE, WORKING], "writer detach")
        assert_no_sentinel_in_frames(raw)

        # Detaching cleared only that terminal: the daemon's turn runs on, the mirror is untouched.
        pump(reader, 0.5)
        assert CLEAR not in frames(raw_of(reader)), frames(raw_of(reader))
        world.stub.release[2].set()
        wait_screen(reader, lambda s: SECOND_TEXT in s, "the daemon's turn finished for the other client")
        wait_frames(reader, [WORKING, DONE, WORKING, DONE], "the mirror reports the second turn's end")
        status = subprocess.run([str(world.binary), "daemon", "status"], cwd=world.workspace, env=world.env,
                                capture_output=True, text=True, timeout=10)
        assert "running" in (status.stdout + status.stderr).lower(), status
        assert b"7501" not in world.daemon_out.read_bytes(), "the daemon wrote a status frame"
        raw = _quit_and_drain(reader)
        assert frames(raw)[-1] == CLEAR and frames(raw).count(CLEAR) == 1, frames(raw)
        assert_frames_between_sequences(raw)
        assert_no_sentinel_in_frames(raw)
        world.stub.check()


def test_attached_failure_then_success_and_cancel(monkeypatch):
    """F2: a failed daemon turn neither poisons the next turns nor turns the next interrupt into an error."""
    # Requests, in order: the failing turn; a held turn interrupted before it emits any content
    # (the daemon then sends a terminal-only `Cancelled`); a healthy turn; a held turn cancelled again.
    steps = [failure(ERROR_SENTINEL, held=True), text("never delivered", held=True),
             text(DONE_TEXT, held=True), text(SECOND_TEXT, held=True)]
    gate = {"RUSTAIN_TERMINAL_STATUS": "1"}
    with ExitStack() as stack:
        world = _fresh_world(monkeypatch, stack, steps)
        world.start_daemon(dict(HERDR))
        writer = world.tui(gate, args=["daemon", "attach"], fresh=False)
        reader = world.tui(gate, args=["daemon", "attach"], fresh=False)
        wait_screen(reader, lambda s: "read-only" in s.lower(), "the second client is a read-only mirror")
        world.stub.closing = True  # interrupted turns' late writes may find the client gone
        base._submit(writer, PROMPT)
        wait_released(writer, world.stub, 0, "the held failing response")
        wait_frames(writer, [WORKING], "working")
        world.stub.release[0].set()
        wait_frames(writer, [WORKING, ERROR], "the failed turn reports error")
        wait_frames(reader, [WORKING, ERROR], "the mirror agrees")
        # Interrupt the very next turn before it emits any content.
        base._submit(writer, "t273 two")
        wait_released(writer, world.stub, 1, "the second request")
        wait_frames(writer, [WORKING, ERROR, IDLE, WORKING], "the second turn is working")
        writer.send("\x03")
        wait_frames(writer, [WORKING, ERROR, IDLE, WORKING, IDLE], "an interrupt right after a failure is idle")
        wait_frames(reader, [WORKING, ERROR, IDLE], "the mirror: idle, not a lingering or repeated error")
        world.stub.release[1].set()
        # A healthy turn is done, not error.
        base._submit(writer, "t273 three")
        wait_released(writer, world.stub, 2, "the third request")
        world.stub.release[2].set()
        wait_screen(writer, lambda s: DONE_TEXT in s and _ready(s), "the healthy reply")
        wait_frames(writer, [WORKING, ERROR, IDLE, WORKING, IDLE, WORKING, DONE],
                    "a healthy turn after a failed one is done")
        wait_frames(reader, [WORKING, ERROR, IDLE, WORKING, DONE], "the mirror: done, not error")
        # An ordinary cancel after a success is idle.
        base._submit(writer, "t273 four")
        wait_released(writer, world.stub, 3, "the fourth request")
        wait_frames(writer, [WORKING, ERROR, IDLE, WORKING, IDLE, WORKING, DONE, IDLE, WORKING],
                    "the fourth turn is working")
        writer.send("\x03")
        wait_frames(writer, [WORKING, ERROR, IDLE, WORKING, IDLE, WORKING, DONE, IDLE, WORKING, IDLE],
                    "an ordinary cancel is idle, not error")
        world.stub.release[3].set()
        # The held request streamed nothing, so the mirror hears of the fourth turn only through
        # its cancel, which settles the old `done` to idle.
        wait_frames(reader, [WORKING, ERROR, IDLE, WORKING, DONE, IDLE], "the mirror: a cancel is idle")
        assert_frames_between_sequences(raw_of(writer))
        assert_no_sentinel_in_frames(raw_of(writer) + raw_of(reader))


def test_sigterm_clears_a_rich_attachment(monkeypatch):
    """F3: SIGTERM on an armed rich attachment detaches that client only, through its teardown."""
    # SIGTERM on an armed rich attachment: a client-only detach through its own teardown.
    with ExitStack() as attached:
        held = _fresh_world(monkeypatch, attached, [text(DONE_TEXT, held=True)])
        held.start_daemon(dict(HERDR))
        client = held.tui(dict(HERDR), args=["daemon", "attach"], fresh=False)
        pump(client, 1.0)
        assert frames(raw_of(client)) == []
        base._submit(client, PROMPT)
        wait_released(client, held.stub, 0, "the held response")
        wait_frames(client, [WORKING], "the attached turn is working")
        client.child.kill(signal.SIGTERM)
        assert drain(client.child, 30), "the attached client did not exit on SIGTERM"
        _assert_cleared_once(raw_of(client), [WORKING], "SIGTERM on a rich attachment")
        status = subprocess.run([str(held.binary), "daemon", "status"], cwd=held.workspace, env=held.env,
                                capture_output=True, text=True, timeout=10)
        assert "running" in (status.stdout + status.stderr).lower(), status
        held.stub.release[0].set()
